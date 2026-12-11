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
  const FADE_DURATION_MS = 1800;
  const RESIZE_DEBOUNCE_MS = 120;

  const IDLE_PALETTE = Object.freeze([
    Object.freeze([127 / 255, 231 / 255, 255 / 255]),
    Object.freeze([255 / 255, 196 / 255, 107 / 255]),
    Object.freeze([183 / 255, 156 / 255, 255 / 255]),
    Object.freeze([232 / 255, 184 / 255, 154 / 255]),
  ]);

  const DAYLIGHT_IDLE_PALETTE = Object.freeze([
    Object.freeze([138 / 255, 154 / 255, 166 / 255]),
    Object.freeze([176 / 255, 168 / 255, 156 / 255]),
    Object.freeze([156 / 255, 168 / 255, 178 / 255]),
    Object.freeze([212 / 255, 214 / 255, 212 / 255]),
  ]);

  const THEME_CONFIG = Object.freeze({
    dark: Object.freeze({
      base: [9 / 255, 9 / 255, 11 / 255],
      peak: 0.29,
      chroma: 0.34,
      grain: 0.090,
      isLight: 0.0,
    }),
    oled: Object.freeze({
      base: [0, 0, 0],
      peak: 0.22,
      chroma: 0.28,
      grain: 0.078,
      isLight: 0.0,
    }),
    daylight: Object.freeze({
      base: [239 / 255, 238 / 255, 234 / 255],
      peak: 0.16,
      chroma: 0.24,
      grain: 0.048,
      isLight: 1.0,
    }),
  });

  const VERTEX_SHADER_SRC = [
    'attribute vec2 aPos;',
    'varying vec2 vUv;',
    'void main() {',
    '  vUv = aPos * 0.5 + 0.5;',
    '  gl_Position = vec4(aPos, 0.0, 1.0);',
    '}',
  ].join('\n');

  const FRAGMENT_SHADER_SRC = [
    '#ifdef GL_FRAGMENT_PRECISION_HIGH',
    'precision highp float;',
    '#else',
    'precision mediump float;',
    '#endif',
    'varying vec2 vUv;',
    'uniform vec2 uResolution;',
    'uniform float uTime;',
    'uniform float uFade;',
    'uniform float uCoverMixA;',
    'uniform float uCoverMixB;',
    'uniform float uPeak;',
    'uniform float uChroma;',
    'uniform float uGrain;',
    'uniform float uIsLight;',
    'uniform vec3 uBase;',
    'uniform vec3 uColorA0;',
    'uniform vec3 uColorA1;',
    'uniform vec3 uColorB0;',
    'uniform vec3 uColorB1;',
    'vec3 hash32(vec2 p) {',
    '  vec3 p3 = fract(vec3(p.xyx) * vec3(0.1031, 0.1030, 0.0973));',
    '  p3 += dot(p3, p3.yxz + 33.33);',
    '  return fract((p3.xxy + p3.yzz) * p3.zyx);',
    '}',
    'float safePow(float x, float p) {',
    '  return x > 0.00001 ? pow(x, p) : 0.0;',
    '}',
    'float smoothDust(vec2 p) {',
    '  vec2 i = floor(p);',
    '  vec2 f = fract(p);',
    '  vec2 w = f * f * (3.0 - 2.0 * f);',
    '  float a = hash32(i).x;',
    '  float b = hash32(i + vec2(1.0, 0.0)).x;',
    '  float c = hash32(i + vec2(0.0, 1.0)).x;',
    '  float d = hash32(i + vec2(1.0, 1.0)).x;',
    '  float v = mix(mix(a, b, w.x), mix(c, d, w.x), w.y);',
    '  return safePow(smoothstep(0.60, 0.95, v), 1.65);',
    '}',
    'float curveY(float x, float t) {',
    '  float cx = clamp(x, 0.0, 1.0);',
    '  float sweep = 0.14 + 0.78 * safePow(cx, 0.78);',
    '  float sCurve = 0.145 * sin(x * 3.15 - 1.35 + 0.22 * sin(t * 0.6));',
    '  float drift = 0.020 * sin(x * 4.5 + t * 0.45 + 0.6);',
    '  return sweep + sCurve + drift;',
    '}',
    'float curveSlope(float x, float t) {',
    '  float eps = 0.004;',
    '  return (curveY(x + eps, t) - curveY(x - eps, t)) / (2.0 * eps);',
    '}',
    'void main() {',
    '  vec2 res = max(uResolution, vec2(1.0));',
    '  vec2 uv = gl_FragCoord.xy / res;',
    '  float asp = clamp(res.x / res.y, 0.62, 2.15);',
    '  float t = uTime;',
    '  float x = uv.x;',
    '  float y = uv.y;',
    '  float yc = curveY(x, t);',
    '  float sl = curveSlope(x, t) / asp;',
    '  float invNorm = inversesqrt(1.0 + sl * sl);',
    '  float d = (y - yc) * invNorm;',
    '  float breath = 1.0 + 0.055 * sin(t * 0.42);',
    '  float taper = mix(0.056, 0.104, smoothstep(0.06, 0.72, x)) * (1.0 - 0.18 * smoothstep(0.84, 1.08, x));',
    '  float width = taper * breath;',
    '  float envX = smoothstep(-0.12, 0.28, x) * (1.0 - 0.14 * smoothstep(0.88, 1.08, x));',
    '  float sig = d >= 0.0 ? width * 0.42 : width * 1.48;',
    '  float rCore = d / max(sig, 0.001);',
    '  float primaryCore = exp(-rCore * rCore);',
    '  float rRidge = d / max(width * 0.22, 0.001);',
    '  float tightRidge = exp(-rRidge * rRidge);',
    '  float dWisp = d + width * (0.68 + 0.28 * sin(x * 3.8 - t * 0.35 + 0.4));',
    '  float rWisp = dWisp / max(width * 1.55, 0.001);',
    '  float wisp = exp(-rWisp * rWisp) * 0.24;',
    '  float lightField = clamp((primaryCore * 0.70 + tightRidge * 0.44 + wisp) * envX, 0.0, 1.0);',
    '  float dCool = d - width * 0.26;',
    '  float rCool = dCool / max(width * 0.25, 0.001);',
    '  float coolBand = exp(-rCool * rCool) * (1.0 - tightRidge * 0.78) * envX;',
    '  float dWarm = d + width * 0.42;',
    '  float rWarm = dWarm / max(width * 0.44, 0.001);',
    '  float warmBand = exp(-rWarm * rWarm) * (1.0 - tightRidge * 0.78) * envX;',
    '  vec3 iceHue = mix(vec3(0.498, 0.906, 1.0), vec3(0.718, 0.612, 1.0), smoothstep(0.18, 0.88, x));',
    '  vec3 warmHue = mix(vec3(1.0, 0.769, 0.420), vec3(0.910, 0.722, 0.604), smoothstep(0.15, 0.85, x));',
    '  vec3 pal0 = mix(uColorA0, uColorB0, uFade);',
    '  vec3 pal1 = mix(uColorA1, uColorB1, uFade);',
    '  float coverAmt = mix(uCoverMixA, uCoverMixB, uFade);',
    '  float coverMix = coverAmt * 0.56;',
    '  vec3 coolCol = mix(iceHue, pal0, coverMix);',
    '  vec3 warmCol = mix(warmHue, pal1, coverMix);',
    '  vec3 coreCol = mix(vec3(0.93, 0.945, 0.97), mix(vec3(0.95, 0.955, 0.97), mix(pal0, pal1, 0.5), 0.32), coverAmt * 0.55);',
    '  vec3 penumbra = (coolCol * coolBand * 1.05 + warmCol * warmBand * 0.82) * uChroma;',
    '  float lightMask = safePow(smoothstep(0.02, 0.72, lightField), 1.35);',
    '  vec3 h = hash32(floor(gl_FragCoord.xy));',
    '  float speckProb = 0.88 * safePow(lightMask, 0.48);',
    '  float speckHit = step(h.x, speckProb);',
    '  float polarity = h.y < 0.62 ? 1.0 : -0.78;',
    '  float speckStrength = (0.34 + 0.66 * h.z) * speckHit;',
    '  float flowCurrentA = 0.5 + 0.5 * sin(x * 5.8 - t * 3.0 + 1.1 * sin(d * 10.0 + x * 2.2 - t * 1.4));',
    '  float flowCurrentB = 0.5 + 0.5 * sin(x * 11.4 + d * 18.0 - t * 4.2 + h.z * 6.28318);',
    '  float grainFlow = mix(0.60, 1.38, flowCurrentA * 0.56 + flowCurrentB * 0.44);',
    '  float huePos = clamp(x * 0.72 + (h.z - 0.5) * 0.44 + 0.14 * sin(x * 4.0 - t * 1.5 + d * 9.0), 0.0, 1.0);',
    '  vec3 albumGrainHue = mix(pal0, pal1, huePos);',
    '  vec3 posGrainTint = mix(vec3(0.95, 0.96, 0.98), clamp(albumGrainHue * 1.24 + vec3(0.14), 0.0, 1.0), coverAmt * 0.88);',
    '  vec3 negGrainTint = mix(vec3(0.90, 0.91, 0.94), albumGrainHue * 0.65 + vec3(0.35), coverAmt * 0.25);',
    '  vec3 grainRgb = polarity > 0.0',
    '    ? posGrainTint * (speckStrength * lightMask * uGrain * grainFlow * 1.15)',
    '    : -negGrainTint * (0.72 * speckStrength * lightMask * uGrain);',
    '  vec2 tanDir = vec2(1.0, sl) * invNorm;',
    '  vec2 driftPos = gl_FragCoord.xy * 0.42 - tanDir * (t * 24.0);',
    '  float driftSpark = smoothDust(driftPos);',
    '  vec3 dustTint = mix(vec3(0.92, 0.94, 0.98), clamp(albumGrainHue * 1.32 + vec3(0.10), 0.0, 1.0), coverAmt * 0.92);',
    '  vec3 dustRgb = dustTint * (driftSpark * lightMask * uGrain * (0.45 + 0.75 * coverAmt));',
    '  vec3 col;',
    '  if (uIsLight > 0.5) {',
    '    vec3 slateVeil = vec3(0.68, 0.73, 0.77);',
    '    vec3 tintedVeil = mix(slateVeil, mix(coolCol, warmCol, 0.45), uChroma * 0.65);',
    '    col = mix(uBase, tintedVeil, lightField * uPeak);',
    '    col += vec3(tightRidge * envX * 0.045);',
    '    col += (penumbra - vec3(0.5) * (coolBand + warmBand) * uChroma * 0.35) * 0.14;',
    '    col += grainRgb * 0.52 + dustRgb * 0.35;',
    '  } else {',
    '    vec3 sheet = coreCol * (lightField * uPeak) + penumbra * (uPeak * 1.45);',
    '    col = uBase + sheet + grainRgb + dustRgb;',
    '  }',
    '  gl_FragColor = vec4(clamp(col, 0.0, 1.0), 1.0);',
    '}',
  ].join('\n');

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
      const needsNorm = str[0] > 1 || str[1] > 1 || str[2] > 1;
      const scale = needsNorm ? 1 / 255 : 1;
      return [clamp01(str[0] * scale), clamp01(str[1] * scale), clamp01(str[2] * scale)];
    }
    if (typeof str !== 'string') return null;
    const parts = str.trim().split(/[\s,]+/).map(Number);
    if (parts.length < 3 || parts.some(Number.isNaN)) return null;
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

  function computeTargetFps({ hidden = false, glowOff = false, reducedMotion = false, focused = true, playing = false } = {}) {
    if (hidden || glowOff || reducedMotion || !focused || !playing) return 0;
    return 15;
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

  function compileShader(gl, type, src) {
    const shader = gl.createShader(type);
    if (!shader) return null;
    gl.shaderSource(shader, src);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      gl.deleteShader(shader);
      return null;
    }
    return shader;
  }

  function createWashController({ canvas, doc, win, theme: initTheme, glow: initGlow, reducedMotion: initReducedMotion } = {}) {
    const gDoc = doc || (typeof document !== 'undefined' ? document : null);
    const gWin = win || (typeof window !== 'undefined' ? window : null);

    let gl = null;
    let program = null;
    let quadBuf = null;
    let uniforms = null;
    let destroyed = false;
    let rafId = null;
    let resizeTimer = null;
    let lastFrameMs = 0;

    const motion = createWashMotion();

    let theme = typeof initTheme === 'string' && THEME_CONFIG[initTheme] ? initTheme : 'dark';
    let glowOn = typeof initGlow === 'boolean' ? initGlow : true;
    let reducedMotion = typeof initReducedMotion === 'boolean' ? initReducedMotion : false;
    let playing = false;
    let focused = gDoc && typeof gDoc.hasFocus === 'function' ? gDoc.hasFocus() : true;
    let hasCover = false;
    let coverUrl = '';
    let fade = 1;
    let fadeStartMs = 0;

    const initialPalette = normalizePalette(null, theme);
    let colorsA = initialPalette.map(c => c.slice());
    let colorsB = initialPalette.map(c => c.slice());
    let coverMixA = 0;
    let coverMixB = 0;

    function nowStamp() {
      return typeof performance !== 'undefined' && typeof performance.now === 'function'
        ? performance.now()
        : Date.now();
    }

    function isHidden() {
      return Boolean(gDoc?.hidden);
    }

    function currentTargetFps() {
      return computeTargetFps({
        hidden: isHidden(),
        glowOff: !glowOn,
        reducedMotion,
        focused,
        playing,
      });
    }

    function isCrossfading() {
      return !reducedMotion && fade < 1 && glowOn && !isHidden() && focused;
    }

    function activeLoopFps() {
      const target = currentTargetFps();
      if (target > 0) return target;
      return isCrossfading() ? 15 : 0;
    }

    function setReadyFlag(ready) {
      if (canvas?.classList) canvas.classList.toggle('is-ready', Boolean(ready));
      if (gDoc?.body?.classList) gDoc.body.classList.toggle('has-wash', Boolean(ready));
    }

    function syncCanvasSize() {
      if (!canvas) return false;
      const next = computeCanvasSize(canvas, gWin);
      if (canvas.width === next.width && canvas.height === next.height) return false;
      canvas.width = next.width;
      canvas.height = next.height;
      return true;
    }

    function initGl() {
      if (destroyed || !canvas || typeof canvas.getContext !== 'function') return false;
      syncCanvasSize();
      const attrs = {
        alpha: false,
        antialias: false,
        depth: false,
        stencil: false,
        powerPreference: 'low-power',
        preserveDrawingBuffer: false,
      };
      gl = canvas.getContext('webgl', attrs) || canvas.getContext('experimental-webgl', attrs);
      if (!gl) {
        setReadyFlag(false);
        return false;
      }
      const vs = compileShader(gl, gl.VERTEX_SHADER, VERTEX_SHADER_SRC);
      const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SHADER_SRC);
      if (!vs || !fs) {
        if (vs) gl.deleteShader(vs);
        if (fs) gl.deleteShader(fs);
        gl = null;
        setReadyFlag(false);
        return false;
      }
      program = gl.createProgram();
      gl.attachShader(program, vs);
      gl.attachShader(program, fs);
      gl.linkProgram(program);
      gl.deleteShader(vs);
      gl.deleteShader(fs);
      if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
        gl.deleteProgram(program);
        program = null;
        gl = null;
        setReadyFlag(false);
        return false;
      }
      quadBuf = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, quadBuf);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);

      const u = name => gl.getUniformLocation(program, name);
      uniforms = {
        uResolution: u('uResolution'),
        uTime: u('uTime'),
        uFade: u('uFade'),
        uCoverMixA: u('uCoverMixA'),
        uCoverMixB: u('uCoverMixB'),
        uPeak: u('uPeak'),
        uChroma: u('uChroma'),
        uGrain: u('uGrain'),
        uIsLight: u('uIsLight'),
        uBase: u('uBase'),
        uColorA: [u('uColorA0'), u('uColorA1')],
        uColorB: [u('uColorB0'), u('uColorB1')],
        aPos: gl.getAttribLocation(program, 'aPos'),
      };

      setReadyFlag(true);
      return true;
    }

    function drawFrame(nowMs) {
      if (!gl || !program || !uniforms) return;
      if (fade < 1) {
        if (nowMs < fadeStartMs) fadeStartMs = nowMs;
        const elapsed = Math.max(0, nowMs - fadeStartMs);
        fade = Math.min(1, elapsed / FADE_DURATION_MS);
      }
      const cfg = THEME_CONFIG[theme] || THEME_CONFIG.dark;
      gl.viewport(0, 0, canvas.width, canvas.height);
      gl.useProgram(program);
      gl.bindBuffer(gl.ARRAY_BUFFER, quadBuf);
      gl.enableVertexAttribArray(uniforms.aPos);
      gl.vertexAttribPointer(uniforms.aPos, 2, gl.FLOAT, false, 0, 0);

      if (typeof gl.uniform2f === 'function') {
        gl.uniform2f(uniforms.uResolution, canvas.width, canvas.height);
      }
      gl.uniform1f(uniforms.uTime, motion.state.time);
      gl.uniform1f(uniforms.uFade, fade);
      gl.uniform1f(uniforms.uCoverMixA, coverMixA);
      gl.uniform1f(uniforms.uCoverMixB, coverMixB);
      gl.uniform1f(uniforms.uPeak, cfg.peak);
      gl.uniform1f(uniforms.uChroma, cfg.chroma);
      gl.uniform1f(uniforms.uGrain, cfg.grain);
      gl.uniform1f(uniforms.uIsLight, cfg.isLight);
      gl.uniform3f(uniforms.uBase, cfg.base[0], cfg.base[1], cfg.base[2]);

      const [a0, a1] = selectAccentPair(colorsA);
      const [b0, b1] = selectAccentPair(colorsB);
      gl.uniform3f(uniforms.uColorA[0], a0[0], a0[1], a0[2]);
      gl.uniform3f(uniforms.uColorA[1], a1[0], a1[1], a1[2]);
      gl.uniform3f(uniforms.uColorB[0], b0[0], b0[1], b0[2]);
      gl.uniform3f(uniforms.uColorB[1], b1[0], b1[1], b1[2]);

      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }

    function stopLoop() {
      if (rafId !== null && gWin && typeof gWin.cancelAnimationFrame === 'function') {
        gWin.cancelAnimationFrame(rafId);
      }
      rafId = null;
    }

    function renderStaticFrame() {
      if (!gl || !glowOn || isHidden()) return;
      fade = 1;
      drawFrame(nowStamp());
    }

    function tick(ts) {
      rafId = null;
      if (destroyed || !gl) return;
      const loopFps = activeLoopFps();
      if (loopFps <= 0) return;
      const minIntervalMs = (1000 / loopFps) * 0.85;
      if (!lastFrameMs || ts - lastFrameMs >= minIntervalMs) {
        const dtSec = lastFrameMs ? (ts - lastFrameMs) / 1000 : 1 / loopFps;
        lastFrameMs = ts;
        if (playing) motion.step(dtSec, 0.038);
        drawFrame(ts);
      }
      if (activeLoopFps() > 0 && gWin && typeof gWin.requestAnimationFrame === 'function') {
        rafId = gWin.requestAnimationFrame(tick);
      }
    }

    function syncLoop(forceStaticRedraw = false) {
      if (destroyed || !gl) return;
      const loopFps = activeLoopFps();
      if (loopFps <= 0) {
        stopLoop();
        if (forceStaticRedraw && glowOn && !isHidden()) renderStaticFrame();
        return;
      }
      if (rafId === null && gWin && typeof gWin.requestAnimationFrame === 'function') {
        lastFrameMs = 0;
        rafId = gWin.requestAnimationFrame(tick);
      }
    }

    function blendedColors() {
      const f = clamp01(fade);
      return colorsB.map((b, i) => {
        const a = colorsA[i] || b;
        return [
          a[0] + (b[0] - a[0]) * f,
          a[1] + (b[1] - a[1]) * f,
          a[2] + (b[2] - a[2]) * f,
        ];
      });
    }

    function blendedCoverMix() {
      const f = clamp01(fade);
      return coverMixA + (coverMixB - coverMixA) * f;
    }

    function setCover(url, palette) {
      if (destroyed) return;
      const nextUrl = String(url || '');
      const nextPalette = normalizePalette(palette, theme);
      colorsA = blendedColors();
      colorsB = nextPalette;
      coverMixA = blendedCoverMix();
      coverMixB = 1;
      hasCover = true;
      coverUrl = nextUrl;
      fade = reducedMotion ? 1 : 0;
      fadeStartMs = nowStamp();
      if (activeLoopFps() <= 0) renderStaticFrame();
      else syncLoop();
    }

    function clearCover() {
      if (destroyed) return;
      if (!hasCover && !coverUrl) return;
      hasCover = false;
      coverUrl = '';
      colorsA = blendedColors();
      colorsB = normalizePalette(null, theme);
      coverMixA = blendedCoverMix();
      coverMixB = 0;
      fade = reducedMotion ? 1 : 0;
      fadeStartMs = nowStamp();
      if (activeLoopFps() <= 0) renderStaticFrame();
      else syncLoop();
    }

    function setPlaying(isPlaying) {
      const next = Boolean(isPlaying);
      if (next === playing) return;
      playing = next;
      syncLoop();
    }

    function setAppearance(opts = {}) {
      let needsRedraw = false;
      if (typeof opts.theme === 'string' && THEME_CONFIG[opts.theme]) {
        const prevTheme = theme;
        theme = opts.theme;
        if (prevTheme !== theme) {
          needsRedraw = true;
          if (!hasCover) {
            colorsA = blendedColors();
            colorsB = normalizePalette(null, theme);
            fade = 1;
          }
        }
      }
      if (typeof opts.glow === 'boolean') {
        if (glowOn !== opts.glow) needsRedraw = true;
        glowOn = opts.glow;
      }
      if (typeof opts.reducedMotion === 'boolean') {
        if (reducedMotion !== opts.reducedMotion) needsRedraw = true;
        reducedMotion = opts.reducedMotion;
      }
      syncLoop(needsRedraw);
    }

    function onVisibilityChange() {
      syncLoop(!isHidden());
    }

    function onFocus() {
      focused = true;
      syncLoop();
    }

    function onBlur() {
      focused = false;
      syncLoop();
    }

    function applyResize() {
      resizeTimer = null;
      if (destroyed) return;
      const changed = syncCanvasSize();
      if (changed && gl && glowOn && !isHidden()) {
        drawFrame(nowStamp());
      }
    }

    function onResize() {
      if (destroyed) return;
      const setT = gWin?.setTimeout || setTimeout;
      const clearT = gWin?.clearTimeout || clearTimeout;
      if (resizeTimer !== null && typeof clearT === 'function') clearT(resizeTimer);
      if (typeof setT === 'function') {
        resizeTimer = setT(applyResize, RESIZE_DEBOUNCE_MS);
      } else {
        applyResize();
      }
    }

    function onContextLost(ev) {
      ev?.preventDefault?.();
      stopLoop();
      gl = null;
      program = null;
      quadBuf = null;
      uniforms = null;
      setReadyFlag(false);
    }

    function onContextRestored() {
      if (initGl()) {
        renderStaticFrame();
        syncLoop();
      }
    }

    function onPageHide(ev) {
      if (ev?.persisted) {
        stopLoop();
        return;
      }
      destroy();
    }

    function onPageShow(ev) {
      if (destroyed) return;
      if (ev?.persisted || !isHidden()) {
        if (!gl) initGl();
        if (gl && glowOn && !isHidden()) {
          drawFrame(nowStamp());
          syncLoop();
        }
      }
    }

    function destroy() {
      if (destroyed) return;
      destroyed = true;
      stopLoop();
      if (resizeTimer !== null) {
        const clearT = gWin?.clearTimeout || clearTimeout;
        if (typeof clearT === 'function') clearT(resizeTimer);
        resizeTimer = null;
      }
      gDoc?.removeEventListener?.('visibilitychange', onVisibilityChange);
      gWin?.removeEventListener?.('focus', onFocus);
      gWin?.removeEventListener?.('blur', onBlur);
      gWin?.removeEventListener?.('resize', onResize);
      gWin?.removeEventListener?.('pagehide', onPageHide);
      gWin?.removeEventListener?.('pageshow', onPageShow);
      canvas?.removeEventListener?.('webglcontextlost', onContextLost);
      canvas?.removeEventListener?.('webglcontextrestored', onContextRestored);
      if (gl) {
        try {
          if (quadBuf) gl.deleteBuffer(quadBuf);
          if (program) gl.deleteProgram(program);
          gl.getExtension?.('WEBGL_lose_context')?.loseContext?.();
        } catch {}
      }
      gl = null;
      program = null;
      quadBuf = null;
      uniforms = null;
      setReadyFlag(false);
    }

    gDoc?.addEventListener?.('visibilitychange', onVisibilityChange);
    gWin?.addEventListener?.('focus', onFocus);
    gWin?.addEventListener?.('blur', onBlur);
    gWin?.addEventListener?.('resize', onResize);
    gWin?.addEventListener?.('pagehide', onPageHide);
    gWin?.addEventListener?.('pageshow', onPageShow);
    canvas?.addEventListener?.('webglcontextlost', onContextLost);
    canvas?.addEventListener?.('webglcontextrestored', onContextRestored);

    const initialized = initGl();
    if (initialized) {
      if (glowOn && !isHidden()) drawFrame(nowStamp());
      if (activeLoopFps() > 0) syncLoop();
    }

    return {
      isWebGlActive: () => Boolean(gl),
      isRunning: () => rafId !== null,
      getTargetFps: () => currentTargetFps(),
      getState: () => ({
        theme,
        glowOn,
        reducedMotion,
        playing,
        focused,
        hasCover,
        coverUrl,
        destroyed,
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
    VERTEX_SHADER_SRC,
    FRAGMENT_SHADER_SRC,
    computeCanvasSize,
    parseRgbTriplet,
    paletteFromPixels,
    selectAccentPair,
    computeTargetFps,
    createWashMotion,
    createWashController,
  };
})(typeof window !== 'undefined' ? window : globalThis);
