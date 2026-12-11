// Layered per-device and per-user preferences store for Octo Afterglow Web Player.
// Keeps hardware/theme/network choices per-device and listening habits per-user.
(function (root) {
  'use strict';

  const DEVICE_KEY = 'octo.afterglow.device.v1';
  const USER_KEY_PREFIX = 'octo.afterglow.user.';
  const USER_KEY_SUFFIX = '.v1';

  const DEFAULT_DEVICE = Object.freeze({
    version: 1,
    theme: 'dark', // 'dark' | 'oled' | 'daylight' | 'system'
    dynamicGlow: true,
    density: 'comfortable', // 'comfortable' | 'compact'
    showFormatBadges: true,
    motionMode: 'system', // 'system' | 'reduced' | 'full'
    lyricsSize: 'm', // 's' | 'm' | 'l'
    showSignalPath: true,
    singleKeyShortcuts: true,
    mediaSessionEnabled: true,
    sinkId: 'default',
    visualizer: 'off', // 'off' | 'ambient' | 'spectrum'
  });

  const DEFAULT_USER = Object.freeze({
    version: 1,
    defaultTrackClick: 'playQueue', // 'playQueue' | 'playKeep' | 'playNext' | 'enqueue'
    autoRadio: true,
    radioDiscoveryPercent: 50,
    resumeOnReload: true,
    gapless: true,
    crossfadeSec: 0, // 0..12
    albumGapless: true,
    replayGainMode: 'off', // 'off' | 'smart' | 'track' | 'album'
    rgTaggedPreampDb: 0,
    rgUntaggedPreampDb: -4,
    rgPreventClipping: true,
    eqEnabled: false,
    eqPreset: 'Flat',
    eqBands: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    mono: false,
    balance: 0, // -1..1
    playbackRate: 1.0, // 0.75..2.0
    scrobbleEnabled: true,
    lyricsAutoScroll: true,
    lyricsClickToSeek: true,
  });

  function clamp(num, min, max, fallback) {
    if (num === null || num === undefined || typeof num === 'boolean') return fallback;
    if (typeof num === 'string' && num.trim() === '') return fallback;
    const n = Number(num);
    if (!Number.isFinite(n)) return fallback;
    return Math.max(min, Math.min(max, n));
  }

  function sanitizeDevice(raw) {
    const src = raw && typeof raw === 'object' ? raw : {};
    const theme = ['dark', 'oled', 'daylight', 'system'].includes(src.theme) ? src.theme : DEFAULT_DEVICE.theme;
    const density = ['comfortable', 'compact'].includes(src.density) ? src.density : DEFAULT_DEVICE.density;
    const motionMode = ['system', 'reduced', 'full'].includes(src.motionMode) ? src.motionMode : DEFAULT_DEVICE.motionMode;
    const lyricsSize = ['s', 'm', 'l'].includes(src.lyricsSize) ? src.lyricsSize : DEFAULT_DEVICE.lyricsSize;
    const visualizer = ['off', 'ambient', 'spectrum'].includes(src.visualizer) ? src.visualizer : DEFAULT_DEVICE.visualizer;
    return {
      version: 1,
      theme,
      dynamicGlow: src.dynamicGlow !== undefined ? Boolean(src.dynamicGlow) : DEFAULT_DEVICE.dynamicGlow,
      density,
      showFormatBadges: src.showFormatBadges !== undefined ? Boolean(src.showFormatBadges) : DEFAULT_DEVICE.showFormatBadges,
      motionMode,
      lyricsSize,
      showSignalPath: src.showSignalPath !== undefined ? Boolean(src.showSignalPath) : DEFAULT_DEVICE.showSignalPath,
      singleKeyShortcuts: src.singleKeyShortcuts !== undefined ? Boolean(src.singleKeyShortcuts) : DEFAULT_DEVICE.singleKeyShortcuts,
      mediaSessionEnabled: src.mediaSessionEnabled !== undefined ? Boolean(src.mediaSessionEnabled) : DEFAULT_DEVICE.mediaSessionEnabled,
      sinkId: typeof src.sinkId === 'string' && src.sinkId ? src.sinkId : 'default',
      visualizer,
    };
  }

  function sanitizeUser(raw) {
    const src = raw && typeof raw === 'object' ? raw : {};
    const defaultTrackClick = ['playQueue', 'playKeep', 'playNext', 'enqueue'].includes(src.defaultTrackClick)
      ? src.defaultTrackClick : DEFAULT_USER.defaultTrackClick;
    const replayGainMode = ['off', 'smart', 'track', 'album'].includes(src.replayGainMode)
      ? src.replayGainMode : DEFAULT_USER.replayGainMode;
    const rawBands = Array.isArray(src.eqBands) && src.eqBands.length === 10
      ? src.eqBands.map(v => clamp(v, -12, 12, 0))
      : DEFAULT_USER.eqBands.slice();
    return {
      version: 1,
      defaultTrackClick,
      autoRadio: src.autoRadio !== undefined ? Boolean(src.autoRadio) : DEFAULT_USER.autoRadio,
      radioDiscoveryPercent: Math.round(clamp(src.radioDiscoveryPercent, 0, 100, DEFAULT_USER.radioDiscoveryPercent)),
      resumeOnReload: src.resumeOnReload !== undefined ? Boolean(src.resumeOnReload) : DEFAULT_USER.resumeOnReload,
      gapless: src.gapless !== undefined ? Boolean(src.gapless) : DEFAULT_USER.gapless,
      crossfadeSec: Math.round(clamp(src.crossfadeSec, 0, 12, DEFAULT_USER.crossfadeSec)),
      albumGapless: src.albumGapless !== undefined ? Boolean(src.albumGapless) : DEFAULT_USER.albumGapless,
      replayGainMode,
      rgTaggedPreampDb: clamp(src.rgTaggedPreampDb, -6, 6, DEFAULT_USER.rgTaggedPreampDb),
      rgUntaggedPreampDb: clamp(src.rgUntaggedPreampDb, -12, 0, DEFAULT_USER.rgUntaggedPreampDb),
      rgPreventClipping: src.rgPreventClipping !== undefined ? Boolean(src.rgPreventClipping) : DEFAULT_USER.rgPreventClipping,
      eqEnabled: src.eqEnabled !== undefined ? Boolean(src.eqEnabled) : DEFAULT_USER.eqEnabled,
      eqPreset: typeof src.eqPreset === 'string' && src.eqPreset ? src.eqPreset : DEFAULT_USER.eqPreset,
      eqBands: rawBands,
      mono: src.mono !== undefined ? Boolean(src.mono) : DEFAULT_USER.mono,
      balance: clamp(src.balance, -1, 1, DEFAULT_USER.balance),
      playbackRate: clamp(src.playbackRate, 0.75, 2.0, DEFAULT_USER.playbackRate),
      scrobbleEnabled: src.scrobbleEnabled !== undefined ? Boolean(src.scrobbleEnabled) : DEFAULT_USER.scrobbleEnabled,
      lyricsAutoScroll: src.lyricsAutoScroll !== undefined ? Boolean(src.lyricsAutoScroll) : DEFAULT_USER.lyricsAutoScroll,
      lyricsClickToSeek: src.lyricsClickToSeek !== undefined ? Boolean(src.lyricsClickToSeek) : DEFAULT_USER.lyricsClickToSeek,
    };
  }

  function userStorageKey(username) {
    const clean = String(username || 'guest').trim().toLowerCase().replace(/[^a-z0-9._-]/g, '_') || 'guest';
    return `${USER_KEY_PREFIX}${clean}${USER_KEY_SUFFIX}`;
  }

  function createPrefsStore({ storage = null, username = 'guest' } = {}) {
    let activeUsername = username || 'guest';
    const listeners = new Set();

    function readJson(key) {
      if (!storage) return null;
      try {
        const raw = storage.getItem(key);
        return raw ? JSON.parse(raw) : null;
      } catch {
        return null;
      }
    }

    function writeJson(key, value) {
      if (!storage) return;
      try {
        storage.setItem(key, JSON.stringify(value));
      } catch { /* ignore quota errors */ }
    }

    let device = sanitizeDevice(readJson(DEVICE_KEY));
    let user = sanitizeUser(readJson(userStorageKey(activeUsername)));

    function emit(scope) {
      const snap = { device: { ...device }, user: { ...user, eqBands: user.eqBands.slice() }, scope };
      for (const fn of listeners) {
        try { fn(snap); } catch { /* ignore listener error */ }
      }
    }

    return {
      getDevice: () => ({ ...device }),
      getUser: () => ({ ...user, eqBands: user.eqBands.slice() }),
      getUsername: () => activeUsername,

      setDevice(patch) {
        device = sanitizeDevice({ ...device, ...(patch || {}) });
        writeJson(DEVICE_KEY, device);
        emit('device');
        return { ...device };
      },

      resetDevice() {
        const prev = { ...device };
        device = sanitizeDevice(DEFAULT_DEVICE);
        writeJson(DEVICE_KEY, device);
        emit('device');
        return prev;
      },

      restoreDevice(snapshot) {
        device = sanitizeDevice(snapshot);
        writeJson(DEVICE_KEY, device);
        emit('device');
        return { ...device };
      },

      setUser(patch) {
        user = sanitizeUser({ ...user, ...(patch || {}) });
        writeJson(userStorageKey(activeUsername), user);
        emit('user');
        return { ...user, eqBands: user.eqBands.slice() };
      },

      setActiveUser(nextUsername) {
        activeUsername = nextUsername || 'guest';
        user = sanitizeUser(readJson(userStorageKey(activeUsername)));
        emit('user');
        return { ...user, eqBands: user.eqBands.slice() };
      },

      subscribe(fn) {
        if (typeof fn !== 'function') return () => {};
        listeners.add(fn);
        return () => listeners.delete(fn);
      },
    };
  }

  root.OctoPlayerPrefs = {
    DEVICE_KEY,
    DEFAULT_DEVICE,
    DEFAULT_USER,
    sanitizeDevice,
    sanitizeUser,
    userStorageKey,
    createPrefsStore,
  };
})(typeof window !== 'undefined' ? window : globalThis);
