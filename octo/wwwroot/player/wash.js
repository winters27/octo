(function (root) {
  'use strict';

  const TWO_PI = Math.PI * 2;
  const TIME_WRAP = 40 * Math.PI;
  const CANVAS_SIZE = 192;
  const COVER_TEX_SIZE = 64;

  const IDLE_PALETTE = Object.freeze([
    Object.freeze([144 / 255, 97 / 255, 250 / 255]),
    Object.freeze([90 / 255, 63 / 255, 181 / 255]),
    Object.freeze([44 / 255, 68 / 255, 80 / 255]),
    Object.freeze([24 / 255, 20 / 255, 38 / 255]),
  ]);

  const DAYLIGHT_IDLE_PALETTE = Object.freeze([
    Object.freeze([156 / 255, 132 / 255, 224 / 255]),
    Object.freeze([122 / 255, 152 / 255, 168 / 255]),
    Object.freeze([186 / 255, 198 / 255, 206 / 255]),
    Object.freeze([226 / 255, 224 / 255, 220 / 255]),
  ]);

  const THEME_CONFIG = Object.freeze({
    dark: Object.freeze({ base: [12 / 255, 12 / 255, 13 / 255], mix: 0.72, grain: 0.022, gain: 1.05 }),
    oled: Object.freeze({ base: [0, 0, 0], mix: 0.56, grain: 0.018, gain: 0.92 }),
    daylight: Object.freeze({ base: [239 / 255, 238 / 255, 234 / 255], mix: 0.36, grain: 0.012, gain: 1.04 }),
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
    'uniform float uTime;',
    'uniform float uWarp;',
    'uniform float uRotation;',
    'uniform float uTurn;',
    'uniform float uBreath;',
    'uniform float uFade;',
    'uniform float uSeed;',
    'uniform float uMix;',
    'uniform float uGrain;',
    'uniform float uGain;',
    'uniform float uTexMixA;',
    'uniform float uTexMixB;',
    'uniform vec3 uBase;',
    'uniform vec3 uColorA0;',
    'uniform vec3 uColorA1;',
    'uniform vec3 uColorA2;',
    'uniform vec3 uColorA3;',
    'uniform vec3 uColorB0;',
    'uniform vec3 uColorB1;',
    'uniform vec3 uColorB2;',
    'uniform vec3 uColorB3;',
    'uniform sampler2D uTexA;',
    'uniform sampler2D uTexB;',
    'float divider(float rest, float lag, float scale, float y) {',
    '  return rest + 0.17578 * sin(uWarp + lag + y * 0.1 * uRotation * scale * 10.0);',
    '}',
    'float warpX(float x, float y) {',
    '  float d0 = divider(0.25, 0.0, 0.0175, y);',
    '  float d1 = divider(0.50, 2.09440, 0.0105, y);',
    '  float d2 = divider(0.75, 4.18879, 0.0210, y);',
    '  float band = 0.01;',
    '  d0 = clamp(d0, band, 1.0 - 3.0 * band);',
    '  d1 = max(d1, d0 + band);',
    '  d2 = min(max(d2, d1 + band), 1.0 - band);',
    '  d1 = min(d1, d2 - band);',
    '  d0 = min(d0, d1 - band);',
    '  if (x < d0) return (x / d0) * 0.25;',
    '  if (x < d1) return (1.0 + (x - d0) / (d1 - d0)) * 0.25;',
    '  if (x < d2) return (2.0 + (x - d1) / (d2 - d1)) * 0.25;',
    '  return (3.0 + (x - d2) / (1.0 - d2)) * 0.25;',
    '}',
    'vec2 foldUv(vec2 uv) {',
    '  vec2 m = mod(uv, 2.0);',
    '  return vec2(m.x > 1.0 ? 2.0 - m.x : m.x, m.y > 1.0 ? 2.0 - m.y : m.y);',
    '}',
    'vec3 paletteField(vec2 uv, vec3 c0, vec3 c1, vec3 c2, vec3 c3) {',
    '  vec2 p = foldUv(uv);',
    '  float s = smoothstep(0.0, 1.0, p.x);',
    '  float t = smoothstep(0.0, 1.0, p.y);',
    '  vec3 top = mix(c0, c1, s);',
    '  vec3 bot = mix(c2, c3, s);',
    '  float w0 = exp(-3.4 * dot(p - vec2(0.24, 0.28), p - vec2(0.24, 0.28)));',
    '  float w1 = exp(-3.1 * dot(p - vec2(0.78, 0.30), p - vec2(0.78, 0.30)));',
    '  float w2 = exp(-3.2 * dot(p - vec2(0.30, 0.76), p - vec2(0.30, 0.76)));',
    '  float w3 = exp(-2.9 * dot(p - vec2(0.74, 0.74), p - vec2(0.74, 0.74)));',
    '  vec3 lobes = (c0 * w0 + c1 * w1 + c2 * w2 + c3 * w3) / max(0.001, w0 + w1 + w2 + w3);',
    '  return mix(mix(top, bot, t), lobes, 0.52);',
    '}',
    'vec3 sampleLayer(vec2 uv) {',
    '  vec2 fuv = foldUv(uv);',
    '  vec3 palA = paletteField(fuv, uColorA0, uColorA1, uColorA2, uColorA3);',
    '  vec3 palB = paletteField(fuv, uColorB0, uColorB1, uColorB2, uColorB3);',
    '  vec3 srcA = mix(palA, texture2D(uTexA, fuv).rgb, uTexMixA);',
    '  vec3 srcB = mix(palB, texture2D(uTexB, fuv).rgb, uTexMixB);',
    '  return mix(srcA, srcB, uFade);',
    '}',
    'vec2 copyUv(vec2 uv, vec2 off, float zoom, float ang) {',
    '  float sc = 1.0 / zoom;',
    '  float c = cos(ang) * sc;',
    '  float s = sin(ang) * sc;',
    '  vec2 p = uv - 0.5 + off;',
    '  return vec2(c * p.x - s * p.y, s * p.x + c * p.y) + 0.5;',
    '}',
    'float grain(vec2 p) {',
    '  return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715))));',
    '}',
    'void main() {',
    '  vec2 centered = vUv - 0.5;',
    '  float ct = cos(uTurn);',
    '  float st = sin(uTurn);',
    '  vec2 uv = vec2(ct * centered.x - st * centered.y, st * centered.x + ct * centered.y) * 0.88 + 0.5;',
    '  uv.x = warpX(clamp(uv.x, 0.0, 1.0), uv.y * 512.0);',
    '  float b = uBreath;',
    '  float r = uRotation;',
    '  float t = uTime;',
    '  vec3 col = sampleLayer(copyUv(uv, vec2(0.0, 0.0), 2.6, 0.0));',
    '  vec2 o1 = vec2(0.10 + 0.08 * sin(0.25 * t), 0.10 + 0.06 * cos(0.25 * t));',
    '  col = mix(col, sampleLayer(copyUv(uv, o1, 2.8 * b, 0.5 * r)), 0.58);',
    '  vec2 o2 = vec2(0.25 + 0.08 * sin(0.25 * t + 2.39996), 0.25 + 0.06 * cos(0.25 * t + 2.39996));',
    '  col = mix(col, sampleLayer(copyUv(uv, o2, 3.4 * b, 0.5 * r + 0.15)), 0.34);',
    '  vec2 o3 = vec2(0.05 * sin(0.5 * t), 0.04 * cos(0.5 * t));',
    '  col = mix(col, sampleLayer(copyUv(uv, o3, 2.2 * b, r + 0.02 * sin(0.5 * t))), 0.62);',
    '  vec2 o4 = vec2(0.30 + 0.06 * sin(0.5 * t + 1.0), 0.30 + 0.05 * cos(0.5 * t + 1.0));',
    '  col = mix(col, sampleLayer(copyUv(uv, o4, 1.9 * b, -0.5 * r + 0.02 * sin(0.7 * t + 1.0))), 0.48);',
    '  vec2 o5 = vec2(-0.20 + 0.07 * sin(0.4 * t), 0.40 + 0.05 * cos(0.3 * t));',
    '  col = mix(col, sampleLayer(copyUv(uv, o5, 1.8 * b, 0.8 * r + 0.02 * sin(0.8 * t + 2.0))), 0.36);',
    '  col = mix(uBase, col * uGain, uMix);',
    '  float n = grain(gl_FragCoord.xy + uSeed) + grain(gl_FragCoord.yx + uSeed * 1.61803 + 17.0) - 1.0;',
    '  col += vec3(n * uGrain);',
    '  gl_FragColor = vec4(clamp(col, 0.0, 1.0), 1.0);',
    '}',
  ].join('\n');

  function clamp01(v) {
    return Math.min(1, Math.max(0, Number(v) || 0));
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

  function shapeSwatch(r, g, b, fallback) {
    const mx = Math.max(r, g, b);
    const mn = Math.min(r, g, b);
    const lum = 0.299 * r + 0.587 * g + 0.114 * b;
    if (mx - mn < 0.03 && lum < 0.06) return fallback.slice();
    const avg = (r + g + b) / 3;
    const satBoost = 1.24;
    let sr = avg + (r - avg) * satBoost;
    let sg = avg + (g - avg) * satBoost;
    let sb = avg + (b - avg) * satBoost;
    const curLum = Math.max(0.001, 0.299 * sr + 0.587 * sg + 0.114 * sb);
    const targetLum = Math.min(0.68, Math.max(0.18, curLum));
    const gain = targetLum / curLum;
    return [clamp01(sr * gain), clamp01(sg * gain), clamp01(sb * gain)];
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
    if (totalW <= 0) return IDLE_PALETTE.map(c => c.slice());
    return buckets.map((q, i) => {
      if (q.w <= 0) return IDLE_PALETTE[i].slice();
      return shapeSwatch(q.r / q.w, q.g / q.w, q.b / q.w, IDLE_PALETTE[i]);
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
    if (hidden || glowOff || reducedMotion) return 0;
    if (!focused) return 10;
    return playing ? 30 : 12;
  }

  function createWashMotion() {
    const state = {
      time: 0,
      warpPhase: 0,
      rotation: 0,
      direction: 1,
      turn: 0,
      breathPhase: 0,
      seed: 0,
    };

    function getBreathing() {
      return 1 + 0.1 * Math.sin(state.breathPhase);
    }

    function step(dtSec, speed = 0.24) {
      const clampedDt = Math.min(0.1, Math.max(0.004, Number(dtSec) || 0.016));
      const k = clampedDt * 60 * Math.max(0.05, Number(speed) || 0.14);
      state.time = (state.time + 0.016 * k) % TIME_WRAP;
      state.warpPhase = (state.warpPhase + 0.016 * k) % TWO_PI;
      state.rotation += 0.001 * k * getBreathing() * state.direction;
      if (state.rotation > TWO_PI) state.direction = -1;
      else if (state.rotation < -TWO_PI) state.direction = 1;
      state.turn = (state.turn + 0.0015 * k) % TWO_PI;
      state.breathPhase = (state.breathPhase + 0.016 * k / 120) % TWO_PI;
      state.seed = (state.seed + 0.713) % 97.0;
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

  function makeNeutralTexture(gl) {
    const tex = gl.createTexture();
    if (!tex) return null;
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array([24, 20, 38, 255]));
    return tex;
  }

  function createWashController({ canvas, doc, win, theme: initTheme, glow: initGlow, reducedMotion: initReducedMotion } = {}) {
    const gDoc = doc || (typeof document !== 'undefined' ? document : null);
    const gWin = win || (typeof window !== 'undefined' ? window : null);

    let gl = null;
    let program = null;
    let quadBuf = null;
    let texA = null;
    let texB = null;
    let uniforms = null;
    let scratchCanvas = null;
    let scratchCtx = null;
    let destroyed = false;
    let rafId = null;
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
    const FADE_DURATION_MS = 1400;

    const initialPalette = normalizePalette(null, theme);
    let colorsA = initialPalette.map(c => c.slice());
    let colorsB = initialPalette.map(c => c.slice());
    let texMixA = 0;
    let texMixB = 0;
    let texSourceA = null;
    let texSourceB = null;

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

    function setReadyFlag(ready) {
      if (canvas?.classList) canvas.classList.toggle('is-ready', Boolean(ready));
      if (gDoc?.body?.classList) gDoc.body.classList.toggle('has-wash', Boolean(ready));
    }

    function uploadTexture(tex, source) {
      if (!gl || !tex || !source) return false;
      try {
        let uploadSource = source;
        if (gDoc && typeof gDoc.createElement === 'function') {
          if (!scratchCanvas) {
            scratchCanvas = gDoc.createElement('canvas');
            scratchCanvas.width = COVER_TEX_SIZE;
            scratchCanvas.height = COVER_TEX_SIZE;
            scratchCtx = scratchCanvas.getContext?.('2d') || null;
          }
          if (scratchCtx) {
            scratchCtx.clearRect?.(0, 0, COVER_TEX_SIZE, COVER_TEX_SIZE);
            scratchCtx.drawImage(source, 0, 0, COVER_TEX_SIZE, COVER_TEX_SIZE);
            uploadSource = scratchCanvas;
          }
        }
        gl.bindTexture(gl.TEXTURE_2D, tex);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, uploadSource);
        return true;
      } catch {
        return false;
      }
    }

    function initGl() {
      if (destroyed || !canvas || typeof canvas.getContext !== 'function') return false;
      canvas.width = CANVAS_SIZE;
      canvas.height = CANVAS_SIZE;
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
      texA = makeNeutralTexture(gl);
      texB = makeNeutralTexture(gl);

      const u = name => gl.getUniformLocation(program, name);
      uniforms = {
        uTime: u('uTime'),
        uWarp: u('uWarp'),
        uRotation: u('uRotation'),
        uTurn: u('uTurn'),
        uBreath: u('uBreath'),
        uFade: u('uFade'),
        uSeed: u('uSeed'),
        uMix: u('uMix'),
        uGrain: u('uGrain'),
        uGain: u('uGain'),
        uTexMixA: u('uTexMixA'),
        uTexMixB: u('uTexMixB'),
        uBase: u('uBase'),
        uColorA: [u('uColorA0'), u('uColorA1'), u('uColorA2'), u('uColorA3')],
        uColorB: [u('uColorB0'), u('uColorB1'), u('uColorB2'), u('uColorB3')],
        uTexA: u('uTexA'),
        uTexB: u('uTexB'),
        aPos: gl.getAttribLocation(program, 'aPos'),
      };

      if (texSourceA && texMixA > 0) uploadTexture(texA, texSourceA);
      if (texSourceB && texMixB > 0) uploadTexture(texB, texSourceB);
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

      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, texA);
      gl.uniform1i(uniforms.uTexA, 0);
      gl.activeTexture(gl.TEXTURE1);
      gl.bindTexture(gl.TEXTURE_2D, texB);
      gl.uniform1i(uniforms.uTexB, 1);

      gl.uniform1f(uniforms.uTime, motion.state.time);
      gl.uniform1f(uniforms.uWarp, motion.state.warpPhase);
      gl.uniform1f(uniforms.uRotation, motion.state.rotation);
      gl.uniform1f(uniforms.uTurn, motion.state.turn);
      gl.uniform1f(uniforms.uBreath, motion.getBreathing());
      gl.uniform1f(uniforms.uFade, fade);
      gl.uniform1f(uniforms.uSeed, motion.state.seed);
      gl.uniform1f(uniforms.uMix, cfg.mix);
      gl.uniform1f(uniforms.uGrain, cfg.grain);
      gl.uniform1f(uniforms.uGain, cfg.gain);
      gl.uniform1f(uniforms.uTexMixA, texMixA);
      gl.uniform1f(uniforms.uTexMixB, texMixB);
      gl.uniform3f(uniforms.uBase, cfg.base[0], cfg.base[1], cfg.base[2]);

      for (let i = 0; i < 4; i += 1) {
        const a = colorsA[i] || IDLE_PALETTE[i];
        const b = colorsB[i] || IDLE_PALETTE[i];
        gl.uniform3f(uniforms.uColorA[i], a[0], a[1], a[2]);
        gl.uniform3f(uniforms.uColorB[i], b[0], b[1], b[2]);
      }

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
      const target = currentTargetFps();
      if (target <= 0) return;
      const minIntervalMs = (1000 / target) * 0.85;
      if (!lastFrameMs || ts - lastFrameMs >= minIntervalMs) {
        const dtSec = lastFrameMs ? (ts - lastFrameMs) / 1000 : 1 / target;
        lastFrameMs = ts;
        const speed = playing ? 0.36 : 0.14;
        motion.step(dtSec, speed);
        drawFrame(ts);
      }
      if (gWin && typeof gWin.requestAnimationFrame === 'function') {
        rafId = gWin.requestAnimationFrame(tick);
      }
    }

    function syncLoop() {
      if (destroyed || !gl) return;
      const target = currentTargetFps();
      if (target <= 0) {
        stopLoop();
        if (glowOn && !isHidden()) renderStaticFrame();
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

    function setCover(url, palette, imageSource = null) {
      if (destroyed) return;
      const nextUrl = String(url || '');
      const nextPalette = normalizePalette(palette, theme);
      colorsA = blendedColors();
      colorsB = nextPalette;
      [texA, texB] = [texB, texA];
      texSourceA = texSourceB;
      texMixA = texMixB;
      texSourceB = imageSource || null;
      texMixB = imageSource && gl && uploadTexture(texB, imageSource) ? 0.38 : 0;
      hasCover = true;
      coverUrl = nextUrl;
      fade = reducedMotion ? 1 : 0;
      fadeStartMs = nowStamp();
      if (currentTargetFps() <= 0) renderStaticFrame();
      else syncLoop();
    }

    function clearCover() {
      if (destroyed) return;
      if (!hasCover && !coverUrl) return;
      hasCover = false;
      coverUrl = '';
      colorsA = blendedColors();
      colorsB = normalizePalette(null, theme);
      [texA, texB] = [texB, texA];
      texSourceA = texSourceB;
      texMixA = texMixB;
      texSourceB = null;
      texMixB = 0;
      fade = reducedMotion ? 1 : 0;
      fadeStartMs = nowStamp();
      if (currentTargetFps() <= 0) renderStaticFrame();
      else syncLoop();
    }

    function setPlaying(isPlaying) {
      const next = Boolean(isPlaying);
      if (next === playing) return;
      playing = next;
      syncLoop();
    }

    function setAppearance(opts = {}) {
      if (typeof opts.theme === 'string' && THEME_CONFIG[opts.theme]) {
        const prevTheme = theme;
        theme = opts.theme;
        if (!hasCover && prevTheme !== theme) {
          colorsA = blendedColors();
          colorsB = normalizePalette(null, theme);
          fade = 1;
        }
      }
      if (typeof opts.glow === 'boolean') glowOn = opts.glow;
      if (typeof opts.reducedMotion === 'boolean') reducedMotion = opts.reducedMotion;
      syncLoop();
    }

    function onVisibilityChange() {
      syncLoop();
    }

    function onFocus() {
      focused = true;
      syncLoop();
    }

    function onBlur() {
      focused = false;
      syncLoop();
    }

    function onContextLost(ev) {
      ev?.preventDefault?.();
      stopLoop();
      gl = null;
      program = null;
      quadBuf = null;
      texA = null;
      texB = null;
      uniforms = null;
      setReadyFlag(false);
    }

    function onContextRestored() {
      if (initGl()) {
        renderStaticFrame();
        syncLoop();
      }
    }

    function destroy() {
      if (destroyed) return;
      destroyed = true;
      stopLoop();
      gDoc?.removeEventListener?.('visibilitychange', onVisibilityChange);
      gWin?.removeEventListener?.('focus', onFocus);
      gWin?.removeEventListener?.('blur', onBlur);
      gWin?.removeEventListener?.('pagehide', destroy);
      canvas?.removeEventListener?.('webglcontextlost', onContextLost);
      canvas?.removeEventListener?.('webglcontextrestored', onContextRestored);
      if (gl) {
        try {
          if (texA) gl.deleteTexture(texA);
          if (texB) gl.deleteTexture(texB);
          if (quadBuf) gl.deleteBuffer(quadBuf);
          if (program) gl.deleteProgram(program);
          gl.getExtension?.('WEBGL_lose_context')?.loseContext?.();
        } catch {}
      }
      gl = null;
      program = null;
      quadBuf = null;
      texA = null;
      texB = null;
      texSourceA = null;
      texSourceB = null;
      scratchCanvas = null;
      scratchCtx = null;
      uniforms = null;
      setReadyFlag(false);
    }

    gDoc?.addEventListener?.('visibilitychange', onVisibilityChange);
    gWin?.addEventListener?.('focus', onFocus);
    gWin?.addEventListener?.('blur', onBlur);
    gWin?.addEventListener?.('pagehide', destroy);
    canvas?.addEventListener?.('webglcontextlost', onContextLost);
    canvas?.addEventListener?.('webglcontextrestored', onContextRestored);

    const initialized = initGl();
    if (initialized) {
      if (glowOn && !isHidden()) drawFrame(nowStamp());
      syncLoop();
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
    IDLE_PALETTE,
    DAYLIGHT_IDLE_PALETTE,
    VERTEX_SHADER_SRC,
    FRAGMENT_SHADER_SRC,
    parseRgbTriplet,
    paletteFromPixels,
    computeTargetFps,
    createWashMotion,
    createWashController,
  };
})(typeof window !== 'undefined' ? window : globalThis);
