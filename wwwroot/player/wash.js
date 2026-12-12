(function (root) {
  'use strict';

  const TWO_PI = Math.PI * 2;
  const TIME_WRAP = 200 * Math.PI;
  const DEFAULT_WIDTH = 960;
  const DEFAULT_HEIGHT = 540;
  const MIN_WIDTH = 320;
  const MIN_HEIGHT = 240;
  const MAX_WIDTH = 1920;
  const MAX_HEIGHT = 1080;
  const CANVAS_SIZE = DEFAULT_WIDTH;
  const GRAIN_TILE_SIZE = 256;

  const IDLE_PALETTE = Object.freeze([
    Object.freeze([42 / 255, 62 / 255, 84 / 255]),
    Object.freeze([30 / 255, 44 / 255, 62 / 255]),
    Object.freeze([52 / 255, 44 / 255, 72 / 255]),
    Object.freeze([40 / 255, 56 / 255, 76 / 255]),
  ]);

  const DAYLIGHT_IDLE_PALETTE = Object.freeze([
    Object.freeze([186 / 255, 206 / 255, 218 / 255]),
    Object.freeze([206 / 255, 198 / 255, 224 / 255]),
    Object.freeze([216 / 255, 202 / 255, 188 / 255]),
    Object.freeze([212 / 255, 214 / 255, 212 / 255]),
  ]);

  const AFTERGLOW_IDLE = Object.freeze({
    dark: Object.freeze(['rgb(42, 62, 84)', 'rgb(30, 44, 62)', 'rgb(52, 44, 72)']),
    oled: Object.freeze(['rgb(34, 52, 72)', 'rgb(24, 36, 52)', 'rgb(42, 36, 60)']),
    daylight: Object.freeze(['rgb(186, 206, 218)', 'rgb(206, 198, 224)', 'rgb(216, 202, 188)']),
  });

  const THEME_CONFIG = Object.freeze({
    dark: Object.freeze({
      base: Object.freeze([10 / 255, 10 / 255, 15 / 255]),
      strength: 0.40,
      satMin: 0.34,
      satMax: 0.62,
      lightness: Object.freeze([0.34, 0.28, 0.30]),
      grainAlpha: 8,
      isLight: 0.0,
    }),
    oled: Object.freeze({
      base: Object.freeze([0, 0, 0]),
      strength: 0.24,
      satMin: 0.30,
      satMax: 0.56,
      lightness: Object.freeze([0.26, 0.21, 0.23]),
      grainAlpha: 6,
      isLight: 0.0,
    }),
    daylight: Object.freeze({
      base: Object.freeze([239 / 255, 238 / 255, 234 / 255]),
      strength: 0.44,
      satMin: 0.24,
      satMax: 0.42,
      lightness: Object.freeze([0.78, 0.81, 0.79]),
      grainAlpha: 5,
      isLight: 1.0,
    }),
  });

  function clamp01(v) {
    return Math.min(1, Math.max(0, Number(v) || 0));
  }

  function clampInt(v, min, max) {
    return Math.min(max, Math.max(min, Math.round(v)));
  }

  function computeCanvasSize(canvas, win) {
    const dpr = Math.min(Math.max(Number(win?.devicePixelRatio) || 1, 1), 1.5);
    const rect = typeof canvas?.getBoundingClientRect === 'function' ? canvas.getBoundingClientRect() : null;
    const rawW = (rect && rect.width > 0 ? rect.width : 0)
      || (canvas && canvas.clientWidth > 0 ? canvas.clientWidth : 0)
      || (win && win.innerWidth > 0 ? win.innerWidth : 0);
    const rawH = (rect && rect.height > 0 ? rect.height : 0)
      || (canvas && canvas.clientHeight > 0 ? canvas.clientHeight : 0)
      || (win && win.innerHeight > 0 ? win.innerHeight : 0);
    if (!rawW || !rawH) return { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT };
    return {
      width: clampInt(rawW * dpr, MIN_WIDTH, MAX_WIDTH),
      height: clampInt(rawH * dpr, MIN_HEIGHT, MAX_HEIGHT),
    };
  }

  function parseRgbTriplet(str) {
    if (Array.isArray(str) && str.length >= 3) {
      if (!Number.isFinite(str[0]) || !Number.isFinite(str[1]) || !Number.isFinite(str[2])) return null;
      const needsNorm = str[0] > 1 || str[1] > 1 || str[2] > 1;
      const scale = needsNorm ? 1 / 255 : 1;
      return [clamp01(str[0] * scale), clamp01(str[1] * scale), clamp01(str[2] * scale)];
    }
    if (typeof str !== 'string') return null;
    const cleaned = str.trim().replace(/^rgb\(/i, '').replace(/\)$/, '').trim();
    const parts = cleaned.split(/[\s,]+/).map(Number);
    if (parts.length < 3 || parts.some(v => !Number.isFinite(v))) return null;
    return [clamp01(parts[0] / 255), clamp01(parts[1] / 255), clamp01(parts[2] / 255)];
  }

  const NEUTRAL_SWATCH = Object.freeze([0.76, 0.78, 0.82]);

  function shapeSwatch(r, g, b) {
    const mx = Math.max(r, g, b);
    const mn = Math.min(r, g, b);
    if (mx - mn < 0.035) {
      return NEUTRAL_SWATCH.slice();
    }
    const avg = (r + g + b) / 3;
    const satBoost = 1.30;
    const sr = Math.max(0, avg + (r - avg) * satBoost);
    const sg = Math.max(0, avg + (g - avg) * satBoost);
    const sb = Math.max(0, avg + (b - avg) * satBoost);
    const curLum = Math.max(0.001, 0.299 * sr + 0.587 * sg + 0.114 * sb);
    const targetLum = Math.min(0.82, Math.max(0.44, curLum));
    const gain = targetLum / curLum;
    return [clamp01(sr * gain), clamp01(sg * gain), clamp01(sb * gain)];
  }

  function swatchChroma(c) {
    if (!Array.isArray(c) || c.length < 3) return 0;
    return Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]);
  }

  function selectAccentPair(palette) {
    const list = Array.isArray(palette) && palette.length
      ? palette.filter(c => Array.isArray(c) && c.length >= 3 && Number.isFinite(c[0]) && Number.isFinite(c[1]) && Number.isFinite(c[2]))
      : [];
    if (!list.length) return [IDLE_PALETTE[0], IDLE_PALETTE[1]];
    if (list.length === 1) return [list[0], list[0]];
    const chromas = list.map(swatchChroma);
    let firstIdx = 0;
    let firstChroma = -1;
    for (let i = 0; i < list.length; i += 1) {
      if (chromas[i] > firstChroma) {
        firstChroma = chromas[i];
        firstIdx = i;
      }
    }
    const first = list[firstIdx];
    let secondIdx = firstIdx === 0 ? 1 : 0;
    let bestScore = -1;
    for (let i = 0; i < list.length; i += 1) {
      if (i === firstIdx) continue;
      const c = list[i];
      const dist = Math.hypot(c[0] - first[0], c[1] - first[1], c[2] - first[2]);
      const score = chromas[i] * (0.45 + dist);
      if (score > bestScore) {
        bestScore = score;
        secondIdx = i;
      }
    }
    return [first, list[secondIdx]];
  }

  function rgbToHsl(r, g, b) {
    const max = Math.max(r, g, b);
    const min = Math.min(r, g, b);
    const l = (max + min) / 2;
    if (max === min) return [0, 0, l];
    const d = max - min;
    const s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
    let h;
    if (max === r) h = (g - b) / d + (g < b ? 6 : 0);
    else if (max === g) h = (b - r) / d + 2;
    else h = (r - g) / d + 4;
    return [h * 60, s, l];
  }

  function hslToRgbString(h, s, l) {
    const hue = ((h % 360) + 360) % 360;
    const sat = clamp01(s);
    const lum = clamp01(l);
    const c = (1 - Math.abs(2 * lum - 1)) * sat;
    const x = c * (1 - Math.abs(((hue / 60) % 2) - 1));
    const m = lum - c / 2;
    let r = 0;
    let g = 0;
    let b = 0;
    if (hue < 60) { r = c; g = x; }
    else if (hue < 120) { r = x; g = c; }
    else if (hue < 180) { g = c; b = x; }
    else if (hue < 240) { g = x; b = c; }
    else if (hue < 300) { r = x; b = c; }
    else { r = c; b = x; }
    return `rgb(${Math.round((r + m) * 255)}, ${Math.round((g + m) * 255)}, ${Math.round((b + m) * 255)})`;
  }

  function afterglowColorsFromPalette(palette, theme = 'dark') {
    const resolvedTheme = THEME_CONFIG[theme] ? theme : 'dark';
    const idle = AFTERGLOW_IDLE[resolvedTheme];
    const cfg = THEME_CONFIG[resolvedTheme];
    if (!Array.isArray(palette) || !palette.length) {
      return idle.slice();
    }
    const valid = [];
    for (let i = 0; i < palette.length; i += 1) {
      const parsed = parseRgbTriplet(palette[i]);
      if (parsed) valid.push(parsed);
    }
    if (!valid.length) return idle.slice();

    let maxChroma = 0;
    for (let i = 0; i < valid.length; i += 1) {
      const ch = swatchChroma(valid[i]);
      if (ch > maxChroma) maxChroma = ch;
    }
    if (maxChroma < 0.08) {
      return idle.slice();
    }

    const [c0, c1] = selectAccentPair(valid);
    let c2 = null;
    let bestThirdScore = -1;
    for (let i = 0; i < valid.length; i += 1) {
      const c = valid[i];
      if (c === c0 || c === c1) continue;
      const ch = swatchChroma(c);
      if (ch < 0.08) continue;
      const d0 = Math.hypot(c[0] - c0[0], c[1] - c0[1], c[2] - c0[2]);
      const d1 = Math.hypot(c[0] - c1[0], c[1] - c1[1], c[2] - c1[2]);
      const score = ch * (0.35 + Math.min(d0, d1));
      if (score > bestThirdScore) {
        bestThirdScore = score;
        c2 = c;
      }
    }

    const [h0, s0] = rgbToHsl(c0[0], c0[1], c0[2]);
    const pairDist = Math.hypot(c1[0] - c0[0], c1[1] - c0[1], c1[2] - c0[2]);
    let h1;
    let s1;
    if (pairDist < 0.14 || swatchChroma(c1) < 0.08) {
      h1 = h0 + 24;
      s1 = s0 * 0.92;
    } else {
      const hsl1 = rgbToHsl(c1[0], c1[1], c1[2]);
      h1 = hsl1[0];
      s1 = hsl1[1];
    }

    let h2;
    let s2;
    if (c2) {
      const hsl2 = rgbToHsl(c2[0], c2[1], c2[2]);
      h2 = hsl2[0];
      s2 = hsl2[1];
    } else {
      h2 = h0 - 28;
      s2 = s0 * 0.88;
    }

    const clampSat = sat => Math.min(cfg.satMax, Math.max(cfg.satMin, sat));
    return [
      hslToRgbString(h0, clampSat(s0), cfg.lightness[0]),
      hslToRgbString(h1, clampSat(s1), cfg.lightness[1]),
      hslToRgbString(h2, clampSat(s2), cfg.lightness[2]),
    ];
  }

  function paletteFromPixels(data, width = 24, height = 24) {
    if (!data || data.length < 16) return IDLE_PALETTE.map(c => c.slice());
    const halfX = Math.max(1, Math.floor(width / 2));
    const halfY = Math.max(1, Math.floor(height / 2));
    const buckets = [
      { r: 0, g: 0, b: 0, w: 0 },
      { r: 0, g: 0, b: 0, w: 0 },
      { r: 0, g: 0, b: 0, w: 0 },
      { r: 0, g: 0, b: 0, w: 0 },
    ];
    for (let y = 0; y < height; y += 1) {
      for (let x = 0; x < width; x += 1) {
        const idx = (y * width + x) * 4;
        if (idx + 3 >= data.length || data[idx + 3] < 128) continue;
        const r = data[idx] / 255;
        const g = data[idx + 1] / 255;
        const b = data[idx + 2] / 255;
        const mx = Math.max(r, g, b);
        const mn = Math.min(r, g, b);
        const chroma = mx - mn;
        const lum = 0.299 * r + 0.587 * g + 0.114 * b;
        if (lum < 0.04 || lum > 0.96) continue;
        const w = 0.08 + chroma * 2.2;
        const q = (y >= halfY ? 2 : 0) + (x >= halfX ? 1 : 0);
        buckets[q].r += r * w;
        buckets[q].g += g * w;
        buckets[q].b += b * w;
        buckets[q].w += w;
      }
    }
    let totalW = 0;
    for (const q of buckets) totalW += q.w;
    if (totalW <= 0) return buckets.map(() => NEUTRAL_SWATCH.slice());
    return buckets.map(q => {
      if (q.w <= 0) return NEUTRAL_SWATCH.slice();
      return shapeSwatch(q.r / q.w, q.g / q.w, q.b / q.w);
    });
  }

  function normalizePalette(input, theme) {
    const fallback = theme === 'daylight' ? DAYLIGHT_IDLE_PALETTE : IDLE_PALETTE;
    if (!Array.isArray(input) || !input.length) return fallback.map(c => c.slice());
    const out = [];
    for (let i = 0; i < 4; i += 1) {
      const parsed = parseRgbTriplet(input[i] || input[i % input.length]);
      out.push(parsed || fallback[i].slice());
    }
    return out;
  }

  function computeTargetFps() {
    return 0;
  }

  function createWashMotion() {
    const state = {
      time: 0,
      breathPhase: 0,
    };

    function getBreathing() {
      return 1 + 0.055 * Math.sin(state.breathPhase);
    }

    function step(dtSec, speed = 0.038) {
      const clampedDt = Math.min(0.12, Math.max(0.004, Number(dtSec) || 0.016));
      const rate = Math.max(0.005, Number(speed) || 0.038);
      state.time = (state.time + clampedDt * rate) % TIME_WRAP;
      state.breathPhase = (state.breathPhase + clampedDt * rate * 0.42) % TWO_PI;
      return state;
    }

    return {
      state,
      getBreathing,
      step,
    };
  }

  function paintStaticGrain(canvas, alphaMax) {
    if (!canvas || typeof canvas.getContext !== 'function') return false;
    const ctx = canvas.getContext('2d');
    if (!ctx || typeof ctx.createImageData !== 'function' || typeof ctx.putImageData !== 'function') return false;
    canvas.width = GRAIN_TILE_SIZE;
    canvas.height = GRAIN_TILE_SIZE;
    const img = ctx.createImageData(GRAIN_TILE_SIZE, GRAIN_TILE_SIZE);
    const data = img.data;
    let seed = 0x51a7c3d9;
    const maxA = Math.max(2, Math.min(18, Math.round(Number(alphaMax) || 8)));
    for (let i = 0; i < data.length; i += 4) {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      const v = (seed >>> 24) & 255;
      const tone = v > 127 ? 255 : 0;
      const a = Math.round(((seed >>> 16) & 255) / 255 * maxA);
      data[i] = tone;
      data[i + 1] = tone;
      data[i + 2] = tone;
      data[i + 3] = a;
    }
    ctx.putImageData(img, 0, 0);
    if (typeof canvas.toDataURL === 'function' && canvas.style) {
      let dataUrl = '';
      try {
        dataUrl = String(canvas.toDataURL('image/png') || '');
      } catch {
        dataUrl = '';
      }
      if (dataUrl.startsWith('data:image/')) {
        canvas.style.backgroundImage = `url("${dataUrl}")`;
        canvas.style.backgroundRepeat = 'repeat';
        canvas.style.backgroundSize = `${GRAIN_TILE_SIZE}px ${GRAIN_TILE_SIZE}px`;
        if (typeof ctx.clearRect === 'function') {
          ctx.clearRect(0, 0, GRAIN_TILE_SIZE, GRAIN_TILE_SIZE);
        }
      }
    }
    return true;
  }

  function createWashController({ canvas, doc, win, theme: initTheme, glow: initGlow, reducedMotion: initReducedMotion } = {}) {
    const gDoc = doc || (typeof document !== 'undefined' ? document : null);
    const gWin = win || (typeof window !== 'undefined' ? window : null);

    let destroyed = false;
    let grainPainted = false;
    let theme = typeof initTheme === 'string' && THEME_CONFIG[initTheme] ? initTheme : 'dark';
    let glowOn = typeof initGlow === 'boolean' ? initGlow : true;
    let reducedMotion = typeof initReducedMotion === 'boolean' ? initReducedMotion : false;
    let playing = false;
    let focused = gDoc && typeof gDoc.hasFocus === 'function' ? gDoc.hasFocus() : true;
    let hasCover = false;
    let coverUrl = '';
    let coverPalette = null;
    let activeColors = AFTERGLOW_IDLE[theme].slice();

    function isHidden() {
      return Boolean(gDoc?.hidden);
    }

    function isDrifting() {
      return !destroyed && playing && glowOn && !reducedMotion && focused && !isHidden();
    }

    function setRootAttr(name, value) {
      const rootEl = gDoc?.documentElement;
      if (!rootEl) return;
      if (typeof rootEl.setAttribute === 'function') {
        rootEl.setAttribute(name, value);
      } else if (rootEl.dataset && name === 'data-ambient-playing') {
        rootEl.dataset.ambientPlaying = value;
      }
    }

    function removeRootAttr(name) {
      const rootEl = gDoc?.documentElement;
      if (!rootEl) return;
      if (typeof rootEl.removeAttribute === 'function') {
        rootEl.removeAttribute(name);
      } else if (rootEl.dataset && name === 'data-ambient-playing') {
        delete rootEl.dataset.ambientPlaying;
      }
    }

    function setReadyFlag(ready) {
      if (canvas?.classList) canvas.classList.toggle('is-ready', Boolean(ready));
      if (gDoc?.body?.classList) gDoc.body.classList.toggle('has-wash', Boolean(ready));
    }

    function syncDriftState() {
      if (destroyed) {
        removeRootAttr('data-ambient-playing');
        return;
      }
      setRootAttr('data-ambient-playing', isDrifting() ? 'true' : 'false');
    }

    function applyColors() {
      const style = gDoc?.documentElement?.style;
      if (!hasCover) {
        activeColors = AFTERGLOW_IDLE[theme].slice();
        if (style && typeof style.removeProperty === 'function') {
          style.removeProperty('--amb-1');
          style.removeProperty('--amb-2');
          style.removeProperty('--amb-3');
        }
        return;
      }
      activeColors = afterglowColorsFromPalette(coverPalette, theme);
      if (style && typeof style.setProperty === 'function') {
        style.setProperty('--amb-1', activeColors[0]);
        style.setProperty('--amb-2', activeColors[1]);
        style.setProperty('--amb-3', activeColors[2]);
      }
    }

    function ensureGrain() {
      if (destroyed || !glowOn || isHidden() || grainPainted) return;
      const cfg = THEME_CONFIG[theme] || THEME_CONFIG.dark;
      if (paintStaticGrain(canvas, cfg.grainAlpha)) {
        grainPainted = true;
        if (canvas?.classList) canvas.classList.toggle('is-ready', true);
      }
    }

    function setCover(url, palette) {
      if (destroyed) return;
      coverUrl = String(url || '');
      coverPalette = Array.isArray(palette) && palette.length ? palette.slice() : null;
      hasCover = true;
      applyColors();
      syncDriftState();
    }

    function clearCover() {
      if (destroyed) return;
      if (!hasCover && !coverUrl) return;
      hasCover = false;
      coverUrl = '';
      coverPalette = null;
      applyColors();
      syncDriftState();
    }

    function setPlaying(isPlaying) {
      const next = Boolean(isPlaying);
      if (next === playing) return;
      playing = next;
      syncDriftState();
    }

    function setAppearance(opts = {}) {
      let themeChanged = false;
      if (typeof opts.theme === 'string' && THEME_CONFIG[opts.theme]) {
        if (theme !== opts.theme) {
          theme = opts.theme;
          themeChanged = true;
        }
      }
      if (typeof opts.glow === 'boolean') {
        glowOn = opts.glow;
      }
      if (typeof opts.reducedMotion === 'boolean') {
        reducedMotion = opts.reducedMotion;
      }
      if (themeChanged) {
        grainPainted = false;
        applyColors();
      }
      ensureGrain();
      syncDriftState();
    }

    function onVisibilityChange() {
      ensureGrain();
      syncDriftState();
    }

    function onFocus() {
      focused = true;
      syncDriftState();
    }

    function onBlur() {
      focused = false;
      syncDriftState();
    }

    function onPageHide(ev) {
      if (ev?.persisted) {
        setRootAttr('data-ambient-playing', 'false');
        return;
      }
      destroy();
    }

    function onPageShow() {
      if (destroyed) return;
      ensureGrain();
      syncDriftState();
    }

    function destroy() {
      if (destroyed) return;
      destroyed = true;
      gDoc?.removeEventListener?.('visibilitychange', onVisibilityChange);
      gWin?.removeEventListener?.('focus', onFocus);
      gWin?.removeEventListener?.('blur', onBlur);
      gWin?.removeEventListener?.('pagehide', onPageHide);
      gWin?.removeEventListener?.('pageshow', onPageShow);
      const style = gDoc?.documentElement?.style;
      if (style && typeof style.removeProperty === 'function') {
        style.removeProperty('--amb-1');
        style.removeProperty('--amb-2');
        style.removeProperty('--amb-3');
      }
      if (canvas?.style) {
        if (typeof canvas.style.removeProperty === 'function') {
          canvas.style.removeProperty('background-image');
          canvas.style.removeProperty('background-repeat');
          canvas.style.removeProperty('background-size');
        } else {
          canvas.style.backgroundImage = '';
          canvas.style.backgroundRepeat = '';
          canvas.style.backgroundSize = '';
        }
      }
      removeRootAttr('data-ambient-playing');
      setReadyFlag(false);
    }

    gDoc?.addEventListener?.('visibilitychange', onVisibilityChange);
    gWin?.addEventListener?.('focus', onFocus);
    gWin?.addEventListener?.('blur', onBlur);
    gWin?.addEventListener?.('pagehide', onPageHide);
    gWin?.addEventListener?.('pageshow', onPageShow);

    if (gDoc?.body?.classList) gDoc.body.classList.toggle('has-wash', true);
    applyColors();
    ensureGrain();
    syncDriftState();

    return {
      isWebGlActive: () => false,
      isRunning: () => false,
      isDrifting,
      getTargetFps: () => 0,
      getState: () => ({
        theme,
        glowOn,
        reducedMotion,
        playing,
        focused,
        hasCover,
        coverUrl,
        destroyed,
        drifting: isDrifting(),
        colors: activeColors.slice(),
        width: canvas?.width || 0,
        height: canvas?.height || 0,
      }),
      setCover,
      clearCover,
      setPlaying,
      setAppearance,
      destroy,
    };
  }

  root.OctoWash = {
    CANVAS_SIZE,
    DEFAULT_WIDTH,
    DEFAULT_HEIGHT,
    MAX_WIDTH,
    MAX_HEIGHT,
    IDLE_PALETTE,
    DAYLIGHT_IDLE_PALETTE,
    AFTERGLOW_IDLE,
    THEME_CONFIG,
    computeCanvasSize,
    parseRgbTriplet,
    paletteFromPixels,
    selectAccentPair,
    afterglowColorsFromPalette,
    computeTargetFps,
    createWashMotion,
    createWashController,
  };
})(typeof window !== 'undefined' ? window : globalThis);
