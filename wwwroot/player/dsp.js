// Lazy Web Audio DSP engine, ReplayGain calculator, 10-band ISO EQ, equal-power crossfade,
// bit-perfect native bypass, and Roon-style Signal Path builder for Octo Afterglow.
(function (root) {
  'use strict';

  const EQ_BANDS = [
    { freq: 32, label: '32', type: 'lowshelf' },
    { freq: 64, label: '64', type: 'peaking' },
    { freq: 125, label: '125', type: 'peaking' },
    { freq: 250, label: '250', type: 'peaking' },
    { freq: 500, label: '500', type: 'peaking' },
    { freq: 1000, label: '1k', type: 'peaking' },
    { freq: 2000, label: '2k', type: 'peaking' },
    { freq: 4000, label: '4k', type: 'peaking' },
    { freq: 8000, label: '8k', type: 'peaking' },
    { freq: 16000, label: '16k', type: 'highshelf' },
  ];

  const EQ_PRESETS = {
    Flat: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    'Bass Boost': [5, 4.5, 3, 1, 0, 0, 0, 0, 0.5, 1],
    Vocal: [-2, -1.5, -0.5, 1, 3, 4, 3.5, 2, 0, -1],
    Acoustic: [2, 1.5, 1, 0.5, 1, 1.5, 2, 2.5, 2, 1],
    Electronic: [4.5, 4, 2, 0, -1, 0.5, 1.5, 3, 4, 3.5],
    'Late Night': [2.5, 2, 1, 0, 0, 1, 1.5, 1, 1.5, 2],
  };

  const LOSSLESS_SUFFIXES = new Set(['flac', 'alac', 'wav', 'aiff', 'aif', 'ape', 'wv', 'dsf', 'dff', 'pcm']);

  function isDspNeeded(userPrefs, devicePrefs) {
    const u = userPrefs || {};
    const d = devicePrefs || {};
    return Boolean(
      u.eqEnabled
      || (u.replayGainMode && u.replayGainMode !== 'off')
      || u.mono
      || Math.abs(Number(u.balance) || 0) > 0.005
      || (Number(u.crossfadeSec) || 0) > 0
      || (d.visualizer && d.visualizer !== 'off')
    );
  }

  function computeReplayGain(track, mode, ctx = {}, cfg = {}) {
    if (!mode || mode === 'off') {
      return { linear: 1.0, appliedDb: 0, source: 'off', clipped: false };
    }
    const rg = track?.replayGain || {};
    const useAlbum = mode === 'album' || (mode === 'smart' && Boolean(ctx.isSequentialAlbum));
    let gainDb = useAlbum ? (rg.albumGain ?? rg.trackGain) : (rg.trackGain ?? rg.albumGain);
    let peak = useAlbum ? (rg.albumPeak ?? rg.trackPeak) : (rg.trackPeak ?? rg.albumPeak);
    let source = useAlbum
      ? (Number.isFinite(rg.albumGain) ? 'album' : (Number.isFinite(rg.trackGain) ? 'track' : 'untagged'))
      : (Number.isFinite(rg.trackGain) ? 'track' : (Number.isFinite(rg.albumGain) ? 'album' : 'untagged'));

    const taggedPreamp = Number.isFinite(cfg.rgTaggedPreampDb) ? cfg.rgTaggedPreampDb : 0;
    const untaggedPreamp = Number.isFinite(cfg.rgUntaggedPreampDb) ? cfg.rgUntaggedPreampDb : -4;
    const preventClipping = cfg.rgPreventClipping !== false;

    if (!Number.isFinite(gainDb)) {
      gainDb = untaggedPreamp;
      peak = null;
      source = 'untagged';
    } else {
      gainDb += taggedPreamp;
    }

    let linear = Math.pow(10, gainDb / 20);
    let clipped = false;
    if (preventClipping && Number.isFinite(peak) && peak > 0 && linear * peak > 0.99) {
      linear = 0.99 / peak;
      clipped = true;
    }
    linear = Math.max(0.063, Math.min(3.98, linear));
    const appliedDb = 20 * Math.log10(linear);
    return { linear, appliedDb, source, clipped };
  }

  function computeEqHeadroomDb(bands) {
    if (!Array.isArray(bands) || !bands.length) return 0;
    let maxPos = 0;
    for (const v of bands) {
      const n = Number(v) || 0;
      if (n > maxPos) maxPos = n;
    }
    return maxPos > 0 ? -(maxPos * 0.7) : 0;
  }

  function computeEqualPowerCurve(steps = 64, fadeIn = true) {
    const n = Math.max(2, steps);
    const curve = new Float32Array(n);
    for (let i = 0; i < n; i += 1) {
      const x = i / (n - 1);
      curve[i] = fadeIn ? Math.sin(x * Math.PI * 0.5) : Math.cos(x * Math.PI * 0.5);
    }
    return curve;
  }

  function isConsecutiveAlbumTrack(cur, next, { shuffle = false, albumGapless = true } = {}) {
    if (!albumGapless || shuffle || !cur || !next) return false;
    if (!cur.albumId || !next.albumId || cur.albumId !== next.albumId) return false;
    const curDisc = Number(cur.discNumber) || 1;
    const nextDisc = Number(next.discNumber) || 1;
    if (curDisc !== nextDisc) return false;
    const curTrack = Number(cur.track) || 0;
    const nextTrack = Number(next.track) || 0;
    return curTrack > 0 && nextTrack === curTrack + 1;
  }

  function formatBytesMb(bytes) {
    const n = Number(bytes) || 0;
    if (n <= 0) return '';
    return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  }

  function buildSignalPath({
    track,
    streamSpec,
    quality,
    dspActive = false,
    replayGain = null,
    userPrefs = {},
    outputSampleRate = 0,
    outputLabel = 'System Default',
    albumGaplessBypassed = false,
    landed = false,
  } = {}) {
    if (!track) {
      return {
        status: 'idle',
        statusLabel: 'Idle',
        isExternal: false,
        landed: false,
        nodes: [],
      };
    }

    const isExternal = Boolean(track.isExternal || /^ext-/i.test(String(track.id || '')));
    const isLanded = Boolean(landed || track.landedInLibrary);
    const suffix = String(track.suffix || '').toLowerCase();
    const isLosslessSource = LOSSLESS_SUFFIXES.has(suffix);
    const isTranscoded = Boolean(streamSpec?.isTranscoded);
    const isLosslessDelivery = !isTranscoded
      ? isLosslessSource
      : String(streamSpec?.format || '').toLowerCase() === 'flac';

    let status = 'standard';
    let statusLabel = 'Standard';
    if (isLosslessDelivery && !dspActive) {
      status = 'lossless';
      statusLabel = 'Lossless';
    } else if (isLosslessDelivery && dspActive) {
      status = 'enhanced';
      statusLabel = 'Enhanced';
    } else if ((!isTranscoded && (Number(track.bitRate) || 0) >= 192) || (Number(streamSpec?.maxBitRate) || 0) >= 192) {
      status = 'high';
      statusLabel = 'High Quality';
    }

    // Node 1: Source
    const srcParts = [];
    if (track.suffix) srcParts.push(String(track.suffix).toUpperCase());
    if (track.bitDepth && track.samplingRate) {
      srcParts.push(`${track.bitDepth}-bit / ${(track.samplingRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`);
    } else if (track.samplingRate) {
      srcParts.push(`${(track.samplingRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`);
    }
    if (track.channelCount) srcParts.push(`${track.channelCount} ch`);
    if (track.bitRate) srcParts.push(`${track.bitRate} kbps`);
    const sizeMb = formatBytesMb(track.size);
    if (sizeMb) srcParts.push(sizeMb);
    if (isExternal) srcParts.push(isLanded ? 'Online stream · Saved to library' : 'Online stream');

    // Node 2: Transport
    const transportTitle = isTranscoded
      ? `Server Transcode (${streamSpec?.label || String(streamSpec?.format || 'Transcode').toUpperCase()})`
      : (isExternal ? 'Octo Zero-Wait Stream' : 'Direct Play (HTTP 206 Byte-Range)');
    const transportDetail = isTranscoded
      ? (isExternal
          ? (isLanded
              ? 'Live online stream transcoded for browser playback; saved to your library (future plays use your local copy)'
              : 'Live online stream transcoded for browser playback')
          : (quality?.key === 'original'
              ? 'Automatic browser codec compatibility transcode'
              : `Streaming quality preset: ${quality?.label || quality?.shortLabel || 'Custom'}`))
      : (isExternal
          ? (isLanded
              ? 'Streamed live through Octo; saved to your library (future plays use your local copy)'
              : 'Streamed live through Octo; add to your library to keep a permanent copy')
          : 'Unmodified audio bytes directly from your Octo library');

    // Node 3: Processing
    const dspSteps = [];
    if (replayGain && replayGain.source !== 'off') {
      const dbStr = `${replayGain.appliedDb >= 0 ? '+' : ''}${replayGain.appliedDb.toFixed(1)} dB`;
      dspSteps.push(`ReplayGain (${replayGain.source}): ${dbStr}${replayGain.clipped ? ' · peak guarded' : ''}`);
    }
    if (userPrefs.eqEnabled) {
      dspSteps.push(`10-Band EQ (${userPrefs.eqPreset || 'Custom'})`);
    }
    if (userPrefs.mono) dspSteps.push('Mono Downmix');
    if (Math.abs(Number(userPrefs.balance) || 0) > 0.005) {
      const b = Number(userPrefs.balance);
      dspSteps.push(`Balance ${b > 0 ? 'R' : 'L'} ${Math.round(Math.abs(b) * 100)}%`);
    }
    if ((Number(userPrefs.playbackRate) || 1) !== 1) {
      dspSteps.push(`Speed ${Number(userPrefs.playbackRate).toFixed(2).replace(/\.00$/, '')}x (pitch kept)`);
    }
    if (albumGaplessBypassed) {
      dspSteps.push('Crossfade bypassed (Album Gapless)');
    } else if ((Number(userPrefs.crossfadeSec) || 0) > 0) {
      dspSteps.push(`Equal-Power Crossfade (${userPrefs.crossfadeSec}s)`);
    }
    if (dspActive) dspSteps.push('True-Peak Safety Limiter (-0.5 dBFS)');

    const procTitle = dspActive ? 'Web Audio DSP Active' : 'Bit-Perfect Native Bypass';
    const procDetail = dspSteps.length
      ? dspSteps.join(' · ')
      : 'No browser DSP attached; audio passes directly to OS output';

    // Node 4: Output
    const srcRate = Number(track.samplingRate) || 0;
    let outDetail = outputLabel || 'System Default';
    if (outputSampleRate > 0) {
      const outKhz = `${(outputSampleRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`;
      if (srcRate > 0 && srcRate !== outputSampleRate) {
        const srcKhz = `${(srcRate / 1000).toFixed(1).replace(/\.0$/, '')} kHz`;
        outDetail = `${outDetail} · OS mixer ${outKhz} (resampled from ${srcKhz})`;
      } else {
        outDetail = `${outDetail} · ${outKhz}`;
      }
    }

    return {
      status,
      statusLabel,
      isExternal,
      landed: isLanded,
      nodes: [
        { stage: 'Source', title: track.title || 'Track', detail: srcParts.join(' · ') || 'Audio file' },
        { stage: 'Transport', title: transportTitle, detail: transportDetail },
        { stage: 'Processing', title: procTitle, detail: procDetail },
        { stage: 'Output', title: 'Browser Audio Engine', detail: outDetail },
      ],
    };
  }

  function createDspChain({ deckA, deckB, getAudioContext } = {}) {
    let ctx = null;
    let attached = false;
    let failed = false;
    let deckAGain = null;
    let deckBGain = null;
    let rgGain = null;
    let eqPreamp = null;
    let eqFilters = [];
    let monoNode = null;
    let pannerNode = null;
    let limiter = null;
    let sleepGain = null;
    let analyser = null;
    let lastRg = { linear: 1.0, appliedDb: 0, source: 'off', clipped: false };

    function resolveCtxCtor() {
      if (typeof getAudioContext === 'function') return getAudioContext;
      const Ctor = (typeof window !== 'undefined' && (window.AudioContext || window.webkitAudioContext)) || null;
      return Ctor ? () => new Ctor() : null;
    }

    function attachIfNeeded() {
      if (attached || failed || !deckA) return attached;
      const factory = resolveCtxCtor();
      if (!factory) {
        failed = true;
        return false;
      }
      try {
        ctx = factory();
        const srcA = ctx.createMediaElementSource(deckA);
        deckAGain = ctx.createGain();
        deckAGain.gain.value = 1;
        srcA.connect(deckAGain);

        rgGain = ctx.createGain();
        rgGain.gain.value = 1;
        deckAGain.connect(rgGain);

        if (deckB && deckB !== deckA) {
          const srcB = ctx.createMediaElementSource(deckB);
          deckBGain = ctx.createGain();
          deckBGain.gain.value = 0;
          srcB.connect(deckBGain);
          deckBGain.connect(rgGain);
        }

        eqPreamp = ctx.createGain();
        eqPreamp.gain.value = 1;
        rgGain.connect(eqPreamp);

        let cursor = eqPreamp;
        eqFilters = EQ_BANDS.map(band => {
          const f = ctx.createBiquadFilter();
          f.type = band.type;
          f.frequency.value = band.freq;
          if (band.type === 'peaking') f.Q.value = Math.SQRT2;
          f.gain.value = 0;
          cursor.connect(f);
          cursor = f;
          return f;
        });

        monoNode = ctx.createGain();
        monoNode.gain.value = 1;
        cursor.connect(monoNode);
        cursor = monoNode;

        if (typeof ctx.createStereoPanner === 'function') {
          pannerNode = ctx.createStereoPanner();
          pannerNode.pan.value = 0;
          cursor.connect(pannerNode);
          cursor = pannerNode;
        }

        if (typeof ctx.createDynamicsCompressor === 'function') {
          limiter = ctx.createDynamicsCompressor();
          limiter.threshold.value = -0.5;
          limiter.knee.value = 0;
          limiter.ratio.value = 20;
          limiter.attack.value = 0.001;
          limiter.release.value = 0.05;
          cursor.connect(limiter);
          cursor = limiter;
        }

        sleepGain = ctx.createGain();
        sleepGain.gain.value = 1;
        cursor.connect(sleepGain);
        sleepGain.connect(ctx.destination);

        if (typeof ctx.addEventListener === 'function') {
          ctx.addEventListener('statechange', () => {
            if (ctx && (ctx.state === 'interrupted' || ctx.state === 'suspended')) {
              // Resumed cleanly on next user gesture or playback trigger.
            }
          });
        }

        attached = true;
        return true;
      } catch {
        failed = true;
        return false;
      }
    }

    function ensureResumed() {
      if (!ctx) return;
      if (ctx.state === 'suspended' || ctx.state === 'interrupted') {
        try { ctx.resume().catch(() => {}); } catch { /* ignore */ }
      }
    }

    function applyPrefs(userPrefs, devicePrefs, track, seqCtx = {}) {
      const need = isDspNeeded(userPrefs, devicePrefs);
      lastRg = computeReplayGain(track, userPrefs?.replayGainMode, seqCtx, userPrefs);

      if (!need && !attached) {
        return { dspActive: false, replayGain: lastRg, sampleRate: 0 };
      }
      if (!attachIfNeeded()) {
        return { dspActive: false, replayGain: lastRg, sampleRate: 0 };
      }

      const now = ctx.currentTime;
      const smooth = (param, target) => {
        if (typeof param.setTargetAtTime === 'function') param.setTargetAtTime(target, now, 0.015);
        else param.value = target;
      };

      // ReplayGain
      smooth(rgGain.gain, lastRg.linear);

      // 10-Band EQ + Auto-Headroom
      const bands = Array.isArray(userPrefs?.eqBands) ? userPrefs.eqBands : EQ_PRESETS.Flat;
      const eqOn = Boolean(userPrefs?.eqEnabled);
      const headroomDb = eqOn ? computeEqHeadroomDb(bands) : 0;
      smooth(eqPreamp.gain, Math.pow(10, headroomDb / 20));
      eqFilters.forEach((filter, i) => {
        smooth(filter.gain, eqOn ? (Number(bands[i]) || 0) : 0);
      });

      // Late Night gentle dynamics when selected
      if (limiter) {
        const lateNight = eqOn && userPrefs?.eqPreset === 'Late Night';
        limiter.threshold.value = lateNight ? -20 : -0.5;
        limiter.ratio.value = lateNight ? 3 : 20;
      }

      // Mono downmix
      if (monoNode) {
        if (userPrefs?.mono) {
          monoNode.channelCount = 1;
          monoNode.channelCountMode = 'explicit';
          monoNode.channelInterpretation = 'speakers';
        } else {
          monoNode.channelCount = 2;
          monoNode.channelCountMode = 'max';
          monoNode.channelInterpretation = 'speakers';
        }
      }

      // Stereo balance
      if (pannerNode) {
        smooth(pannerNode.pan, Math.max(-1, Math.min(1, Number(userPrefs?.balance) || 0)));
      }

      // Lazy AnalyserNode (only connected when visualizer is enabled)
      const wantViz = devicePrefs?.visualizer && devicePrefs.visualizer !== 'off';
      if (wantViz && !analyser && typeof ctx.createAnalyser === 'function') {
        analyser = ctx.createAnalyser();
        analyser.fftSize = devicePrefs.visualizer === 'spectrum' ? 256 : 128;
        analyser.smoothingTimeConstant = 0.82;
        sleepGain.connect(analyser);
      } else if (!wantViz && analyser) {
        try { sleepGain.disconnect(analyser); } catch { /* ignore */ }
        analyser = null;
      }

      return { dspActive: need, replayGain: lastRg, sampleRate: ctx.sampleRate || 0 };
    }

    function setDeckGains(gainA, gainB) {
      if (!attached || !ctx) return;
      const now = ctx.currentTime;
      if (deckAGain) {
        if (typeof deckAGain.gain.cancelScheduledValues === 'function') deckAGain.gain.cancelScheduledValues(now);
        deckAGain.gain.value = gainA;
      }
      if (deckBGain) {
        if (typeof deckBGain.gain.cancelScheduledValues === 'function') deckBGain.gain.cancelScheduledValues(now);
        deckBGain.gain.value = gainB;
      }
    }

    function scheduleCrossfade(outgoingDeckIndex, durationSec) {
      if (!attachIfNeeded() || !ctx || !deckAGain || !deckBGain || durationSec <= 0) return false;
      ensureResumed();
      const now = ctx.currentTime;
      const outGain = outgoingDeckIndex === 0 ? deckAGain.gain : deckBGain.gain;
      const inGain = outgoingDeckIndex === 0 ? deckBGain.gain : deckAGain.gain;
      try {
        outGain.cancelScheduledValues(now);
        inGain.cancelScheduledValues(now);
        outGain.setValueCurveAtTime(computeEqualPowerCurve(64, false), now, durationSec);
        inGain.setValueCurveAtTime(computeEqualPowerCurve(64, true), now, durationSec);
        return true;
      } catch {
        outGain.value = 0;
        inGain.value = 1;
        return false;
      }
    }

    function setSleepGain(val) {
      if (!attached || !sleepGain || !ctx) return;
      const now = ctx.currentTime;
      if (typeof sleepGain.gain.setTargetAtTime === 'function') {
        sleepGain.gain.setTargetAtTime(Math.max(0.0001, Math.min(1, val)), now, 0.08);
      } else {
        sleepGain.gain.value = val;
      }
    }

    async function setSinkId(deviceId) {
      if (ctx && typeof ctx.setSinkId === 'function') {
        try { await ctx.setSinkId(deviceId === 'default' ? '' : deviceId); } catch { /* ignore */ }
      }
    }

    return {
      isAttached: () => attached,
      getSampleRate: () => (ctx?.sampleRate || 0),
      getLastReplayGain: () => lastRg,
      getAnalyser: () => analyser,
      ensureResumed,
      applyPrefs,
      setDeckGains,
      scheduleCrossfade,
      setSleepGain,
      setSinkId,
    };
  }

  root.OctoPlayerDsp = {
    EQ_BANDS,
    EQ_PRESETS,
    isDspNeeded,
    computeReplayGain,
    computeEqHeadroomDb,
    computeEqualPowerCurve,
    isConsecutiveAlbumTrack,
    buildSignalPath,
    createDspChain,
  };
})(typeof window !== 'undefined' ? window : globalThis);
