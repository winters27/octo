// The Library scan page: one full page that follows a switch to Octo's own library from the
// restart through finding and reading every song to ready, and any later scan. It follows the
// scan twice a second on GET /api/admin/library-scan (which probes no service) and hands the full
// GET /api/admin/status to the rest of the dashboard every few seconds. Numbers count up between
// answers and the page is patched in place, so it moves song by song. A switch in flight is kept
// in sessionStorage, so a reload or a restart from any button lands back here at the right step.
(function (root) {
  'use strict';

  const SWITCH_KEY = 'octo.libscan.switch';
  const SWITCH_MAX_AGE_MS = 15 * 60_000;
  const POLL_MS = 500;
  const IDLE_POLL_FACTOR = 20;
  const FULL_STATUS_MS = 5000;
  const RESTART_TIMEOUT_MS = 60_000;
  const RESTART_GRACE_MS = 4000;
  const START_GRACE_POLLS = 4;
  const RATE_WINDOW_MS = 15_000;
  const RATE_MIN_SPAN_MS = 3000;
  const RATE_EASE = 0.2;
  const TWEEN_MS = 600;
  const COUNT_TWEEN_MS = 1200;

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  const num = value => (typeof value === 'number' && Number.isFinite(value) ? value : null);
  const fmtNum = value => Number(value || 0).toLocaleString('en-US');
  const plural = (count, one, many) => `${fmtNum(count)} ${count === 1 ? one : many}`;

  function readLibrary(status) {
    const lib = status?.library || {};
    const mb = status?.musicBackend || {};
    const text = value => (typeof value === 'string' && value.trim() ? value.trim().toLowerCase() : null);
    return {
      running: text(status?.startupMode),
      scanning: Boolean(lib.scanning ?? mb.scanning),
      phase: text(lib.scanPhase ?? mb.scanPhase),
      kind: text(lib.scanKind ?? mb.scanKind),
      listed: num(lib.scanListed ?? mb.scanListed),
      read: num(lib.scanRead ?? mb.scanRead),
      total: num(lib.scanTotal ?? mb.scanTotal),
      elapsedMs: num(lib.scanElapsedMs ?? mb.scanElapsedMs),
      songs: num(lib.songs ?? mb.tracks) ?? 0,
      albums: num(lib.albums ?? mb.albums) ?? 0,
      artists: num(lib.artists ?? mb.artists) ?? 0,
    };
  }

  function songsPerSecond(samples) {
    if (!Array.isArray(samples) || samples.length < 2) return null;
    const span = samples[samples.length - 1].at - samples[0].at;
    if (span < RATE_MIN_SPAN_MS) return null;
    const n = samples.length;
    const meanAt = samples.reduce((sum, s) => sum + s.at, 0) / n;
    const meanRead = samples.reduce((sum, s) => sum + s.read, 0) / n;
    let lean = 0;
    let spread = 0;
    for (const s of samples) {
      lean += (s.at - meanAt) * (s.read - meanRead);
      spread += (s.at - meanAt) ** 2;
    }
    const perMs = spread > 0 ? lean / spread : 0;
    return perMs > 0 ? perMs * 1000 : null;
  }

  function easeRate(previous, next) {
    if (!(next > 0)) return previous ?? null;
    if (!(previous > 0)) return next;
    return previous + (next - previous) * RATE_EASE;
  }

  function timeLeftWords(seconds) {
    if (!(seconds >= 0)) return '';
    if (seconds < 45) return 'Less than a minute left';
    const minutes = Math.round(seconds / 60);
    if (minutes < 60) return `About ${minutes} min left`;
    const hours = Math.floor(minutes / 60);
    const rest = minutes % 60;
    return `About ${hours} h${rest ? ` ${rest} min` : ''} left`;
  }

  function rateWords(rate) {
    const shown = rate >= 10 ? Math.round(rate) : Math.round(rate * 10) / 10;
    return `${shown.toLocaleString('en-US')} ${shown === 1 ? 'song' : 'songs'} a second`;
  }

  function clockWords(ms) {
    const total = Math.max(0, Math.floor(ms / 1000));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = String(total % 60).padStart(2, '0');
    return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${s}` : `${m}:${s}`;
  }

  function stepList(switching, activeId, details = {}) {
    const ids = switching ? ['restart', 'find', 'read', 'ready'] : ['find', 'read', 'ready'];
    const labels = { restart: 'Restart Octo', find: 'Find your music', read: 'Read every song', ready: 'Ready to play' };
    const at = activeId === 'done' ? ids.length : Math.max(0, ids.indexOf(activeId));
    return ids.map((id, i) => ({
      id,
      label: labels[id],
      state: i < at ? 'done' : i === at ? 'active' : 'pending',
      detail: details[id] || '',
    }));
  }

  function eyebrowFor(steps) {
    const at = steps.findIndex(s => s.state === 'active');
    return at < 0 ? 'All done' : `Step ${at + 1} of ${steps.length}`;
  }

  function buildView(input) {
    const stage = input?.stage || 'unreachable';
    const lib = input?.lib || readLibrary(null);
    const switching = Boolean(input?.switching);
    const fromMigration = Boolean(input?.fromMigration);
    const playerHref = input?.playerHref || '/player/';
    const rate = num(input?.rate);
    const view = {
      stage,
      tone: 'work',
      eyebrow: '',
      title: '',
      lead: '',
      meter: null,
      pace: '',
      steps: [],
      counts: null,
      actions: [],
      early: null,
    };

    if (stage === 'restarting') {
      view.steps = stepList(true, 'restart', { restart: 'Back in 5 to 10 seconds' });
      view.title = 'Switching to Octo';
      view.lead = 'Octo is restarting so it can serve your music itself. It is back in 5 to 10 seconds, then it starts indexing.';
      view.meter = { indeterminate: true, caption: 'Waiting for Octo to come back' };
    } else if (stage === 'timeout') {
      view.tone = 'warn';
      view.steps = stepList(true, 'restart', { restart: 'Not back yet' });
      view.title = 'Octo has not come back yet';
      view.lead = 'It has been over a minute. Check that the Octo container is running, then check again.';
      view.actions = [{ id: 'retry', label: 'Check again', kind: 'primary' }];
    } else if (stage === 'wrong-mode') {
      view.tone = 'warn';
      view.steps = stepList(true, 'restart', { restart: 'Still on Navidrome' });
      view.title = 'Octo restarted, but it is still using Navidrome';
      view.lead = 'The switch to Octo was not saved. Choose Octo on the Music server page, then restart.';
      view.actions = [{ id: 'music-server', label: 'Open Music server', kind: 'primary' }];
    } else if (stage === 'unreachable') {
      view.tone = 'warn';
      view.steps = stepList(false, 'find');
      view.title = 'Octo is not answering';
      view.lead = 'It may be restarting. This page keeps checking.';
      view.actions = [{ id: 'retry', label: 'Check now', kind: 'quiet' }];
    } else if (stage === 'off') {
      view.tone = 'off';
      view.steps = [];
      view.eyebrow = 'Library scan';
      view.title = 'Octo is not running its own library';
      view.lead = 'Octo is using Navidrome for your music right now. Move to Octo to bring your music, playlists and history across.';
      view.actions = [{ id: 'move', label: 'Move to Octo', kind: 'primary' }];
    } else if (stage === 'starting') {
      view.steps = stepList(switching, 'find', switching ? { restart: 'Octo is back' } : {});
      view.title = 'Looking for your music';
      view.lead = 'Octo is back and is starting on your music folder.';
      view.meter = { indeterminate: true, caption: 'Getting started' };
    } else if (stage === 'scanning') {
      const whole = !lib.kind || lib.kind === 'whole';
      const restartDetail = switching ? { restart: 'Octo is back' } : {};
      if (lib.phase === 'listing' || (lib.phase !== 'reconciling' && !(lib.total > 0))) {
        const found = lib.listed ?? 0;
        view.steps = stepList(switching, 'find', { ...restartDetail, find: found > 0 ? `${plural(found, 'file', 'files')} found` : 'Starting' });
        view.title = whole ? 'Finding your music' : 'Checking for changes';
        view.lead = 'Octo is going through your music folder to see what is there.';
        view.meter = { indeterminate: true, count: found, value: found > 0 ? fmtNum(found) : '', unit: found > 0 ? (found === 1 ? 'file found' : 'files found') : '', caption: found > 0 ? '' : 'Looking through folders' };
      } else if (lib.phase === 'reconciling') {
        view.steps = stepList(switching, 'read', { ...restartDetail, find: plural(lib.total ?? lib.songs, 'song', 'songs'), read: 'Tidying up albums and artists' });
        view.title = 'Almost done';
        view.lead = 'Every song is read. Octo is putting albums and artists together.';
        view.meter = { count: lib.total ?? lib.songs, value: fmtNum(lib.total ?? lib.songs), of: '', unit: 'songs read', percent: 100, settling: true };
      } else {
        const read = Math.min(lib.read ?? 0, lib.total);
        const percent = Math.max(1, Math.min(99, Math.floor((read / lib.total) * 100)));
        view.steps = stepList(switching, 'read', { ...restartDetail, find: plural(lib.total, 'song', 'songs') });
        view.title = whole ? 'Indexing your music' : 'Updating your library';
        view.lead = 'Octo is reading every song: its tags, artwork and length. You can leave this page; indexing carries on.';
        view.meter = { count: read, value: fmtNum(read), of: fmtNum(lib.total), unit: lib.total === 1 ? 'song' : 'songs', percent };
        const left = rate ? timeLeftWords((lib.total - read) / rate) : 'Working out the time left';
        view.pace = [left, rate ? rateWords(rate) : '', lib.elapsedMs !== null ? `${clockWords(lib.elapsedMs)} so far` : '']
          .filter(Boolean)
          .join(' · ');
      }
      if (lib.songs > 0) view.early = { label: `Start listening now: ${plural(lib.songs, 'song is', 'songs are')} ready`, href: playerHref };
    } else if (stage === 'ready') {
      view.tone = 'done';
      view.steps = stepList(switching, 'done');
      if (lib.songs > 0) {
        view.title = 'Your library is ready';
        view.lead = `${plural(lib.songs, 'song', 'songs')}, ${plural(lib.albums, 'album', 'albums')} and ${plural(lib.artists, 'artist', 'artists')} are in Octo.`
          + (fromMigration ? ' Your playlists, stars and listening history came across too.' : '');
        view.actions = [
          { id: 'player', label: 'Open the Web Player', kind: 'primary', href: playerHref },
          { id: 'apps', label: 'Connect your apps', kind: 'quiet' },
        ];
      } else {
        view.tone = 'warn';
        view.title = 'Octo found no music yet';
        view.lead = 'Octo is running its own library, but the music folder is empty or not mounted. Point Octo at your music on the Library folder page.';
        view.actions = [{ id: 'library', label: 'Open Library folder', kind: 'primary' }];
      }
    }

    if (!view.eyebrow) view.eyebrow = view.steps.length ? eyebrowFor(view.steps) : '';
    if (lib.running === 'octo' && ['starting', 'scanning', 'ready'].includes(stage)) {
      view.counts = [
        { id: 'songs', label: 'Songs in library', count: lib.songs, value: fmtNum(lib.songs), icon: 'i-music-notes' },
        { id: 'albums', label: 'Albums', count: lib.albums, value: fmtNum(lib.albums), icon: 'i-stack' },
        { id: 'artists', label: 'Artists', count: lib.artists, value: fmtNum(lib.artists), icon: 'i-microphone-stage' },
      ];
    }
    return view;
  }

  function stepIcon(state) {
    if (state === 'done') return '<svg class="icon" aria-hidden="true"><use href="#i-check"/></svg>';
    if (state === 'active') return '<svg class="icon ls-spin" aria-hidden="true"><use href="#i-circle-notch"/></svg>';
    return '<span class="ls-step-dot" aria-hidden="true"></span>';
  }

  function meterLabel(meter) {
    return meter.value
      ? `${meter.value}${meter.of ? ` of ${meter.of}` : ''} ${meter.unit || ''}`.trim()
      : (meter.caption || 'Working');
  }

  function meterUnitWords(meter) {
    return `${meter.of ? `of ${meter.of} ` : ''}${meter.unit || ''}`;
  }

  function meterHtml(meter) {
    if (!meter) return '';
    const known = typeof meter.percent === 'number';
    const aria = known
      ? ` aria-valuemin="0" aria-valuemax="100" aria-valuenow="${meter.percent}"`
      : '';
    const label = meterLabel(meter);
    const top = meter.value
      ? `<div class="ls-meter-top">
          <span class="ls-meter-value">${esc(meter.value)}</span>
          <span class="ls-meter-of">${esc(meterUnitWords(meter))}</span>
          ${known ? `<span class="ls-meter-pct">${esc(meter.percent)}%</span>` : ''}
        </div>`
      : `<div class="ls-meter-top"><span class="ls-meter-caption">${esc(meter.caption || '')}</span></div>`;
    const barCls = `ls-bar${known ? '' : ' is-open'}${meter.settling ? ' is-settling' : ''}`;
    const fill = known ? ` style="width:${meter.percent}%"` : '';
    return `<div class="ls-meter" role="progressbar" aria-label="${esc(label)}"${aria}>
      ${top}
      <div class="${barCls}"><span${fill}></span></div>
    </div>`;
  }

  function actionHtml(action) {
    const cls = action.kind === 'primary' ? 'btn btn-primary ls-cta' : 'btn btn-ghost';
    const icon = action.id === 'player'
      ? '<svg class="icon" aria-hidden="true"><use href="#i-arrow-square-out"/></svg>'
      : action.id === 'retry'
        ? '<svg class="icon" aria-hidden="true"><use href="#i-arrows-clockwise"/></svg>'
        : '';
    if (action.href) {
      return `<a class="${cls}" href="${esc(action.href)}" target="_blank" rel="noopener" data-ls-action="${esc(action.id)}"><span>${esc(action.label)}</span>${icon}</a>`;
    }
    return `<button type="button" class="${cls}" data-ls-action="${esc(action.id)}">${icon}<span>${esc(action.label)}</span></button>`;
  }

  function renderView(view) {
    const working = view.tone === 'work';
    const steps = view.steps.length
      ? `<ol class="ls-steps" style="--ls-steps:${view.steps.length}">${view.steps.map(step => `
          <li class="ls-step is-${esc(step.state)}" data-step="${esc(step.id)}"${step.state === 'active' ? ' aria-current="step"' : ''}>
            <span class="ls-step-mark">${stepIcon(step.state)}</span>
            <span class="ls-step-copy">
              <span class="ls-step-label">${esc(step.label)}</span>
              <span class="ls-step-detail">${esc(step.detail)}</span>
            </span>
          </li>`).join('')}
        </ol>`
      : '';
    const counts = view.counts
      ? `<dl class="ls-counts">${view.counts.map(c => `
          <div class="ls-count" data-count="${esc(c.id)}">
            <dt><svg class="icon" aria-hidden="true"><use href="#${esc(c.icon)}"/></svg>${esc(c.label)}</dt>
            <dd>${esc(c.value)}</dd>
          </div>`).join('')}
        </dl>`
      : '';
    const actions = view.actions.length
      ? `<div class="ls-actions">${view.actions.map(actionHtml).join('')}</div>`
      : '';
    const early = view.early
      ? `<p class="ls-early"><a href="${esc(view.early.href)}" target="_blank" rel="noopener">${esc(view.early.label)}</a></p>`
      : '';
    return `<div class="ls-card is-${esc(view.tone)}" data-stage="${esc(view.stage)}">
      <div class="ls-head">
        <span class="ls-mark${working ? ' is-working' : ''}" aria-hidden="true">
          <img src="/Assets/octo_logo.png" alt="" />
        </span>
        <div class="ls-head-copy">
          ${view.eyebrow ? `<p class="ls-eyebrow">${esc(view.eyebrow)}</p>` : ''}
          <h1 class="ls-title" id="ls-title">${esc(view.title)}</h1>
          <p class="ls-lead">${esc(view.lead)}</p>
        </div>
      </div>
      ${meterHtml(view.meter)}
      ${view.pace ? `<p class="ls-pace">${esc(view.pace)}</p>` : ''}
      ${steps}
      ${counts}
      ${actions}
      ${early}
    </div>`;
  }

  function layoutKey(view) {
    const meter = view.meter
      ? [Boolean(view.meter.value), typeof view.meter.percent === 'number', Boolean(view.meter.indeterminate), Boolean(view.meter.settling), Boolean(view.meter.of)]
      : null;
    return JSON.stringify([
      view.stage,
      view.tone,
      view.eyebrow,
      view.title,
      view.steps.map(step => `${step.id}:${step.state}`),
      meter,
      Boolean(view.pace),
      view.counts ? view.counts.map(c => c.id) : null,
      view.actions.map(action => `${action.id}:${action.href || ''}`),
      Boolean(view.early),
    ]);
  }

  function mount(opts) {
    const doc = opts.document;
    const api = opts.api;
    const paneEl = doc.querySelector?.('section[data-pane="libscan"]');
    const bodyEl = doc.getElementById('ls-body');
    if (!paneEl || !bodyEl) return null;

    const storage = opts.storage === undefined ? root.sessionStorage : opts.storage;
    const now = typeof opts.now === 'function' ? opts.now : () => Date.now();
    const pollMs = typeof opts.pollMs === 'number' ? opts.pollMs : POLL_MS;
    const restartTimeoutMs = typeof opts.restartTimeoutMs === 'number' ? opts.restartTimeoutMs : RESTART_TIMEOUT_MS;
    const restartGraceMs = typeof opts.restartGraceMs === 'number' ? opts.restartGraceMs : RESTART_GRACE_MS;
    const openTab = typeof opts.openTab === 'function' ? opts.openTab : () => {};
    const getPlayerUrl = typeof opts.getPlayerUrl === 'function' ? opts.getPlayerUrl : () => '/player/';
    const hook = name => {
      const fn = typeof opts[name] === 'function' ? opts[name] : null;
      return async (...args) => {
        if (!fn) return;
        try {
          await fn(...args);
        } catch (_) {
        }
      };
    };
    const onModeActive = hook('onModeActive');
    const onProgress = hook('onProgress');
    const onReady = hook('onReady');
    const onFocusChange = hook('onFocusChange');

    const state = {
      switching: null,
      finished: null,
      sawDisconnect: false,
      modeAnnounced: false,
      readyAnnounced: false,
      sawScan: false,
      graceLeft: START_GRACE_POLLS,
      samples: [],
      passKey: '',
      rate: null,
      lastFullAt: -Infinity,
      timer: null,
      polling: false,
      shown: false,
      lastView: null,
      lastLayout: '',
      tweens: new Map(),
    };

    const raf = typeof root.requestAnimationFrame === 'function' ? root.requestAnimationFrame.bind(root) : null;
    const caf = typeof root.cancelAnimationFrame === 'function' ? root.cancelAnimationFrame.bind(root) : () => {};
    const clock = () => (root.performance && typeof root.performance.now === 'function' ? root.performance.now() : Date.now());
    const calm = () => Boolean(root.matchMedia?.('(prefers-reduced-motion: reduce)')?.matches);

    function saveSwitch() {
      try {
        if (state.switching) storage?.setItem(SWITCH_KEY, JSON.stringify(state.switching));
        else storage?.removeItem(SWITCH_KEY);
      } catch (_) {
      }
    }

    function loadSwitch() {
      try {
        const saved = JSON.parse(storage?.getItem(SWITCH_KEY) || 'null');
        if (saved && typeof saved.at === 'number' && now() - saved.at < SWITCH_MAX_AGE_MS) return saved;
        storage?.removeItem(SWITCH_KEY);
      } catch (_) {
      }
      return null;
    }

    function resetProgress() {
      state.modeAnnounced = false;
      state.readyAnnounced = false;
      state.sawScan = false;
      state.graceLeft = START_GRACE_POLLS;
      state.samples = [];
      state.passKey = '';
      state.rate = null;
    }

    function noteSample(lib) {
      const key = `${lib.kind || ''}|${lib.total ?? ''}`;
      if (!lib.scanning || lib.phase !== 'reading' || key !== state.passKey) {
        state.samples = [];
        state.passKey = key;
        state.rate = null;
      }
      if (lib.scanning && lib.phase === 'reading' && lib.read !== null) {
        const at = now();
        state.samples.push({ at, read: lib.read });
        while (state.samples.length > 2 && at - state.samples[0].at > RATE_WINDOW_MS) state.samples.shift();
        state.rate = easeRate(state.rate, songsPerSecond(state.samples));
      }
    }

    function tweenAt(entry, at) {
      const t = entry.ms > 0 ? Math.min(1, Math.max(0, (at - entry.began) / entry.ms)) : 1;
      return Math.round(entry.from + (entry.to - entry.from) * t);
    }

    function settled(value) {
      return { from: value, to: value, began: 0, ms: 0, frame: null };
    }

    function showNumber(key, el, target, ms) {
      if (!el || !Number.isFinite(target)) return;
      const entry = state.tweens.get(key) || settled(target);
      state.tweens.set(key, entry);
      if (entry.frame !== null) caf(entry.frame);
      entry.frame = null;
      const at = clock();
      const current = tweenAt(entry, at);
      el.textContent = fmtNum(current);
      if (current === target || !raf || calm() || doc.hidden) {
        Object.assign(entry, settled(target));
        el.textContent = fmtNum(target);
        return;
      }
      Object.assign(entry, { from: current, to: target, began: at, ms });
      const step = () => {
        const value = tweenAt(entry, clock());
        el.textContent = fmtNum(value);
        entry.frame = value === entry.to ? null : raf(step);
      };
      entry.frame = raf(step);
    }

    function settleNumbers(view) {
      for (const entry of state.tweens.values()) {
        if (entry.frame !== null) caf(entry.frame);
      }
      state.tweens.clear();
      if (Number.isFinite(view.meter?.count)) state.tweens.set('meter', settled(view.meter.count));
      for (const c of view.counts || []) {
        if (Number.isFinite(c.count)) state.tweens.set(`count:${c.id}`, settled(c.count));
      }
    }

    function setText(el, text) {
      if (el && el.textContent !== text) el.textContent = text;
    }

    function patch(view) {
      const q = selector => bodyEl.querySelector(selector);
      setText(q('.ls-lead'), view.lead);
      if (view.meter) {
        showNumber('meter', q('.ls-meter-value'), view.meter.count, TWEEN_MS);
        setText(q('.ls-meter-of'), meterUnitWords(view.meter));
        setText(q('.ls-meter-caption'), view.meter.caption || '');
        const meterEl = q('.ls-meter');
        meterEl?.setAttribute('aria-label', meterLabel(view.meter));
        if (typeof view.meter.percent === 'number') {
          setText(q('.ls-meter-pct'), `${view.meter.percent}%`);
          meterEl?.setAttribute('aria-valuenow', String(view.meter.percent));
          const fill = q('.ls-bar > span');
          if (fill) fill.style.width = `${view.meter.percent}%`;
        }
      }
      setText(q('.ls-pace'), view.pace);
      for (const step of view.steps) setText(q(`[data-step="${step.id}"] .ls-step-detail`), step.detail);
      for (const c of view.counts || []) showNumber(`count:${c.id}`, q(`[data-count="${c.id}"] dd`), c.count, COUNT_TWEEN_MS);
      const early = q('.ls-early a');
      if (early && view.early) {
        setText(early, view.early.label);
        if (early.getAttribute('href') !== view.early.href) early.setAttribute('href', view.early.href);
      }
    }

    function draw(view) {
      state.lastView = view;
      const layout = layoutKey(view);
      if (layout === state.lastLayout && typeof bodyEl.querySelector === 'function') {
        patch(view);
        return;
      }
      state.lastLayout = layout;
      settleNumbers(view);
      bodyEl.innerHTML = renderView(view);
    }

    function stopPolling() {
      if (state.timer) clearTimeout(state.timer);
      state.timer = null;
    }

    function schedule(delay = pollMs) {
      stopPolling();
      if (!state.shown && !state.switching) return;
      state.timer = setTimeout(tick, delay);
    }

    async function readJson(url) {
      try {
        const res = await api(url, { cache: 'no-store' });
        if (!res) return { body: null, missing: false };
        if (res.status === 404) return { body: null, missing: true };
        if (!res.ok) return { body: null, missing: false };
        return { body: await res.json(), missing: false };
      } catch (_) {
        return { body: null, missing: false };
      }
    }

    async function readScan() {
      const light = await readJson('/api/admin/library-scan');
      if (!light.missing) return light.body;
      return (await readJson('/api/admin/status')).body;
    }

    function shareFullStatus() {
      if (now() - state.lastFullAt < FULL_STATUS_MS) return;
      state.lastFullAt = now();
      readJson('/api/admin/status').then(full => {
        if (full.body) onProgress(full.body);
      });
    }

    function stageFor(status, lib) {
      if (state.switching) {
        const waited = now() - state.switching.at;
        if (!status) {
          state.sawDisconnect = true;
          return waited > restartTimeoutMs ? 'timeout' : 'restarting';
        }
        if (lib.running !== 'octo') {
          if ((state.sawDisconnect && waited > restartGraceMs) || waited > restartTimeoutMs) return 'wrong-mode';
          return 'restarting';
        }
      } else {
        if (!status) return 'unreachable';
        if (lib.running !== 'octo') return 'off';
      }
      if (lib.scanning) {
        state.sawScan = true;
        return 'scanning';
      }
      if (state.switching && !state.sawScan && state.graceLeft > 0) {
        state.graceLeft -= 1;
        return 'starting';
      }
      return 'ready';
    }

    async function tick() {
      state.timer = null;
      if (state.polling) return;
      state.polling = true;
      try {
        const status = await readScan();
        const lib = readLibrary(status);
        const stage = stageFor(status, lib);
        if (status && lib.running === 'octo') {
          if (state.switching && !state.modeAnnounced) {
            state.modeAnnounced = true;
            await onModeActive(status);
          }
          shareFullStatus();
        }
        noteSample(lib);
        if (stage === 'scanning' && !state.switching) state.finished = null;
        const journey = state.switching || state.finished;
        const fromMigration = Boolean(journey?.fromMigration);
        const wasSwitching = Boolean(journey);
        if (stage === 'ready' || stage === 'wrong-mode') {
          if (state.switching && stage === 'ready') state.finished = state.switching;
          state.switching = null;
          saveSwitch();
        }
        draw(buildView({
          stage,
          lib,
          switching: wasSwitching,
          fromMigration,
          rate: state.rate,
          playerHref: (status && typeof status.playerUrl === 'string' && status.playerUrl.trim()) || getPlayerUrl() || '/player/',
        }));
        if (stage === 'ready' && !state.readyAnnounced) {
          state.readyAnnounced = true;
          await onReady(status);
        }
        if (stage === 'timeout' || stage === 'wrong-mode' || stage === 'off') return;
        if (stage === 'ready' && !state.shown) return;
        schedule(stage === 'ready' ? pollMs * IDLE_POLL_FACTOR : pollMs);
      } finally {
        state.polling = false;
      }
    }

    function start() {
      if (state.timer || state.polling) return;
      tick();
    }

    async function beginSwitch(options = {}) {
      stopPolling();
      resetProgress();
      state.switching = { at: now(), fromMigration: Boolean(options.fromMigration) };
      state.sawDisconnect = false;
      saveSwitch();
      openTab('libscan');
      draw(buildView({ stage: 'restarting', switching: true }));
      try {
        await api('/api/admin/restart', { method: 'POST' });
      } catch (_) {
        state.sawDisconnect = true;
      }
      schedule();
    }

    function retry() {
      if (state.lastView?.stage === 'timeout') {
        state.switching = { ...(state.switching || { fromMigration: false }), at: now() };
        state.sawDisconnect = true;
        saveSwitch();
      }
      stopPolling();
      start();
    }

    function shown() {
      state.shown = true;
      doc.body?.classList?.add?.('ls-focused');
      onFocusChange(true);
      if (!state.switching) {
        resetProgress();
        state.finished = null;
        state.lastView = null;
      }
      if (!state.lastView) draw(buildView({ stage: state.switching ? 'restarting' : 'starting', switching: Boolean(state.switching) }));
      stopPolling();
      start();
    }

    function hidden() {
      state.shown = false;
      doc.body?.classList?.remove?.('ls-focused');
      onFocusChange(false);
      if (!state.switching) stopPolling();
    }

    function resume() {
      const saved = loadSwitch();
      if (!saved) return false;
      state.switching = saved;
      state.sawDisconnect = true;
      resetProgress();
      openTab('libscan');
      return true;
    }

    paneEl.addEventListener('click', ev => {
      const target = ev.target;
      const action = target?.closest?.('[data-ls-action]')?.getAttribute?.('data-ls-action');
      if (target?.closest?.('#ls-back-btn')) {
        opts.onBack?.();
        return;
      }
      if (!action) return;
      if (action === 'retry') retry();
      else if (action === 'move') openTab('migration');
      else if (action === 'music-server') openTab('subsonic');
      else if (action === 'library') openTab('library');
      else if (action === 'apps') opts.onConnectApps?.();
    });

    return {
      beginSwitch,
      shown,
      hidden,
      resume,
      retry,
      isSwitching: () => Boolean(state.switching),
      getView: () => state.lastView,
    };
  }

  root.OctoLibScan = {
    SWITCH_KEY,
    readLibrary,
    songsPerSecond,
    easeRate,
    layoutKey,
    timeLeftWords,
    rateWords,
    clockWords,
    buildView,
    renderView,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
