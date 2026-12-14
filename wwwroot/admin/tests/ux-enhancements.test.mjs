import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');

const indexHtml = read('../index.html');
const adminCss = read('../admin.css');
const adminJs = read('../admin.js');
const iconsSvg = read('../icons.svg');
const testSource = read('./ux-enhancements.test.mjs');

const QUICK_JUMP_ANCHOR = ';(function initOctoAdminQuickJump(root) {';
const quickJumpStart = adminJs.indexOf(QUICK_JUMP_ANCHOR);
assert.ok(quickJumpStart >= 0, 'OctoAdminQuickJump IIFE is present in admin.js');
const quickJumpSource = adminJs.slice(quickJumpStart);

function loadQuickJump(extra = {}) {
  const timers = [];
  const storageMap = new Map();
  const storage = {
    getItem: key => (storageMap.has(key) ? storageMap.get(key) : null),
    setItem: (key, val) => storageMap.set(key, String(val)),
    removeItem: key => storageMap.delete(key),
  };
  const sandbox = {
    window: {},
    URL,
    Set,
    Map,
    Array,
    Number,
    String,
    Boolean,
    Math,
    localStorage: storage,
    setTimeout: (fn, ms) => {
      const id = timers.length + 1;
      timers.push({ id, fn, ms, cleared: false });
      return id;
    },
    clearTimeout: id => {
      const t = timers.find(item => item.id === id);
      if (t) t.cleared = true;
    },
    requestAnimationFrame: fn => fn(),
    ...extra,
  };
  sandbox.window.localStorage = storage;
  sandbox.window.requestAnimationFrame = sandbox.requestAnimationFrame;
  vm.createContext(sandbox);
  vm.runInContext(quickJumpSource, sandbox);
  return { QJ: sandbox.window.OctoAdminQuickJump, timers, storage, storageMap };
}

function makeClassList(initial = []) {
  const set = new Set(initial);
  return {
    add: (...cls) => cls.forEach(c => set.add(c)),
    remove: (...cls) => cls.forEach(c => set.delete(c)),
    contains: c => set.has(c),
    toggle: (c, force) => {
      const next = force === undefined ? !set.has(c) : Boolean(force);
      if (next) set.add(c);
      else set.delete(c);
      return next;
    },
    list: () => [...set],
  };
}

function makeFakeSearchDoc() {
  function makeEl({
    tagName = 'DIV',
    text = '',
    hidden = false,
    attrs = {},
    children = [],
    classes = [],
  } = {}) {
    const el = {
      tagName,
      textContent: text,
      hidden,
      attrs: { ...attrs },
      dataset: {},
      children: [],
      parentElement: null,
      classList: makeClassList(classes),
      scrolled: null,
      hasAttribute(name) {
        if (name === 'hidden' && this.hidden) return true;
        return Object.hasOwn(this.attrs, name);
      },
      getAttribute(name) {
        return Object.hasOwn(this.attrs, name) ? this.attrs[name] : null;
      },
      scrollIntoView(opts) {
        this.scrolled = opts || true;
      },
      closest(sel) {
        let cur = this;
        while (cur) {
          if (sel.startsWith('.') && cur.classList.contains(sel.slice(1))) return cur;
          cur = cur.parentElement;
        }
        return null;
      },
      querySelector(sel) {
        const hits = this.querySelectorAll(sel);
        return hits[0] || null;
      },
      querySelectorAll(sel) {
        const out = [];
        const walk = node => {
          for (const child of node.children) {
            if (matches(child, sel)) out.push(child);
            walk(child);
          }
        };
        walk(this);
        return out;
      },
    };
    for (const [k, v] of Object.entries(attrs)) {
      if (k.startsWith('data-')) {
        const camel = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
        el.dataset[camel] = v;
      }
    }
    for (const child of children) {
      child.parentElement = el;
      el.children.push(child);
    }
    return el;
  }

  function matches(el, sel) {
    if (sel === 'button.sidebar-nav-item[data-tab]') {
      return el.tagName === 'BUTTON' && el.classList.contains('sidebar-nav-item') && el.hasAttribute('data-tab');
    }
    if (sel === 'section[data-pane]') {
      return el.tagName === 'SECTION' && el.hasAttribute('data-pane');
    }
    if (sel === 'span:not(.sidebar-nav-badge):not(.nav-flag):not(.sidebar-nav-icon):not(.visually-hidden)') {
      return el.tagName === 'SPAN' && !el.classList.contains('sidebar-nav-badge') && !el.classList.contains('nav-flag') && !el.classList.contains('sidebar-nav-icon');
    }
    if (sel === 'use') return el.tagName === 'USE';
    if (sel.startsWith('.')) return el.classList.contains(sel.slice(1));
    return false;
  }

  function makeNavSection(groupLabel, items) {
    return makeEl({
      classes: ['sidebar-nav-section'],
      children: [
        makeEl({ classes: ['sidebar-nav-label'], text: groupLabel }),
        ...items.map(item => makeEl({
          tagName: 'BUTTON',
          classes: ['sidebar-nav-item'],
          hidden: Boolean(item.hidden),
          attrs: { 'data-tab': item.tab },
          children: [
            makeEl({ tagName: 'USE', attrs: { href: item.icon || '#i-pulse' } }),
            makeEl({ tagName: 'SPAN', text: item.label }),
          ],
        })),
      ],
    });
  }

  function makeRow(title, desc, extra = {}) {
    return makeEl({
      classes: ['set-row'],
      hidden: Boolean(extra.hidden),
      attrs: extra.manageHidden ? { 'data-manage-hidden': '' } : {},
      children: [
        makeEl({ classes: ['set-info-t'], text: title }),
        makeEl({ classes: ['set-info-d'], text: desc }),
      ],
    });
  }

  function makeSection(title, desc, rows, extra = {}) {
    return makeEl({
      classes: ['set-section'],
      hidden: Boolean(extra.hidden),
      children: [
        makeEl({
          classes: ['set-head'],
          children: [
            makeEl({ classes: ['set-title'], text: title }),
            makeEl({ classes: ['set-desc'], text: desc }),
          ],
        }),
        ...rows,
      ],
    });
  }

  const root = makeEl({
    children: [
      makeNavSection('Setup', [
        { tab: 'subsonic', label: 'Music server', icon: '#b-navidrome' },
        { tab: 'migration', label: 'Move to Octo', icon: '#i-file-arrow-up' },
        { tab: 'library', label: 'Library folder', icon: '#i-folder-open' },
        { tab: 'family', label: 'Family', icon: '#i-pulse', hidden: true },
      ]),
      makeNavSection('Getting songs', [
        { tab: 'downloads', label: 'Streams & hearts', icon: '#i-heart' },
      ]),
      makeNavSection('Your library', [
        { tab: 'lyrics', label: 'Lyrics', icon: '#i-microphone-stage' },
        { tab: 'libraryactions', label: 'Library actions', icon: '#i-wrench' },
      ]),
      makeNavSection('System', [
        { tab: 'backup', label: 'Backup & restore', icon: '#i-hard-drives' },
      ]),
      makeEl({
        tagName: 'SECTION',
        attrs: { 'data-pane': 'subsonic' },
        children: [
          makeSection('Server mode', 'Choose Octo built-in server or external Navidrome.', [
            makeRow('Music server mode', 'Run Octo directly or sit in front of Navidrome.'),
            makeRow('Hidden Navidrome URL', 'Hidden in Octo mode.', { hidden: true }),
          ]),
        ],
      }),
      makeEl({
        tagName: 'SECTION',
        attrs: { 'data-pane': 'downloads' },
        children: [
          makeSection('Playback quality', 'Choose how streams and downloads sound.', [
            makeRow('Maximum stream bitrate', 'Cap transcode bitrate for mobile streams.'),
            makeRow('Download on heart', 'Fetch a FLAC copy when you heart a song.'),
          ]),
        ],
      }),
      makeEl({
        tagName: 'SECTION',
        attrs: { 'data-pane': 'libraryactions' },
        children: [
          makeSection('Trash & removed files', 'Safety net for removed files.', [
            makeRow('Trash retention days', 'Keep deleted files in trash before purging.'),
            makeRow('Navidrome-only warning', 'Hidden in Octo mode.', { manageHidden: true }),
          ]),
        ],
      }),
      makeEl({
        tagName: 'SECTION',
        attrs: { 'data-pane': 'family' },
        hidden: true,
        children: [
          makeSection('Family notifications', 'Hidden pane when Family is disabled.', [
            makeRow('Secret family toggle', 'Must never appear in search when pane is hidden.'),
          ]),
        ],
      }),
    ],
  });

  return root;
}

test('indexAdminSearchTargets and filterAdminSearchTargets match tabs, settings, synonyms, and skip hidden panes', () => {
  const { QJ } = loadQuickJump();
  const doc = makeFakeSearchDoc();
  const targets = QJ.indexAdminSearchTargets(doc);

  assert.ok(targets.some(t => t.kind === 'tab' && t.tab === 'migration'), 'indexes visible tabs');
  assert.ok(targets.some(t => t.kind === 'setting' && t.title === 'Maximum stream bitrate'), 'indexes visible setting rows');
  assert.ok(targets.some(t => t.kind === 'section' && t.title === 'Trash & removed files'), 'indexes visible section headers');

  assert.ok(!targets.some(t => t.tab === 'family'), 'skips hidden #family-pane and its settings');
  assert.ok(!targets.some(t => t.title === 'Secret family toggle'), 'never leaks settings from hidden panes');
  assert.ok(!targets.some(t => t.title === 'Hidden Navidrome URL'), 'skips hidden setting rows');
  assert.ok(!targets.some(t => t.title === 'Navidrome-only warning'), 'skips data-manage-hidden rows');

  const pcloudHits = QJ.filterAdminSearchTargets(targets, 'pcloud');
  assert.equal(pcloudHits[0]?.tab, 'migration', 'pcloud synonym jumps to Move to Octo');

  const bitrateHits = QJ.filterAdminSearchTargets(targets, 'bitrate');
  assert.ok(bitrateHits.some(t => t.title === 'Maximum stream bitrate'), 'bitrate matches stream bitrate setting');
  assert.equal(bitrateHits[0]?.title, 'Maximum stream bitrate', 'direct setting title match ranks first');

  const trashHits = QJ.filterAdminSearchTargets(targets, 'trash');
  assert.ok(trashHits.some(t => t.tab === 'libraryactions'), 'trash keyword matches Library actions');

  const lyricsHits = QJ.filterAdminSearchTargets(targets, 'lrclib');
  assert.equal(lyricsHits[0]?.tab, 'lyrics', 'lrclib synonym jumps to Lyrics');

  const backupHits = QJ.filterAdminSearchTargets(targets, 'snapshot');
  assert.equal(backupHits[0]?.tab, 'backup', 'snapshot synonym jumps to Backup & restore');

  const manyTargets = Array.from({ length: 40 }, (_, i) => ({
    id: `setting:test:${i}`,
    kind: 'setting',
    tab: 'downloads',
    tabLabel: 'Streams & hearts',
    group: 'Getting songs',
    title: `Audio setting ${i}`,
    description: 'Audio tuning',
    keywords: 'audio',
    iconHref: '#i-heart',
    element: null,
  }));
  const capped = QJ.filterAdminSearchTargets(manyTargets, 'audio');
  assert.equal(capped.length, 16, 'caps results cleanly to top 16');
});

test('summarizeBackgroundWork covers Octo scanning, multi-task active, warning, and idle states', () => {
  const { QJ } = loadQuickJump();

  const scanning = QJ.summarizeBackgroundWork(
    {
      serverMode: 'octo',
      library: { scanning: true, scanPhase: 'Reading tags', scanRead: 1240, scanTotal: 2827, tracks: 1240 },
    },
    [{ id: 'octo-scan', kind: 'scan', title: 'Scanning library', state: 'running', page: 'status' }]
  );
  assert.equal(scanning.state, 'active');
  assert.equal(scanning.label, 'Scanning · 1,240 / 2,827');
  assert.equal(scanning.count, 1, 'deduplicates scan across status and activity');
  assert.equal(scanning.items[0].tab, 'status');
  assert.equal(scanning.items[0].state, 'active');

  const scanningNoPhase = QJ.summarizeBackgroundWork(
    {
      serverMode: 'octo',
      library: { scanning: true, scanRead: 10, scanTotal: 25 },
    },
    []
  );
  assert.equal(scanningNoPhase.items[0].detail, '10 of 25 songs');

  const scanningByCount = QJ.summarizeBackgroundWork(
    {
      serverMode: 'octo',
      library: { scanning: true, tracks: 14 },
    },
    []
  );
  assert.equal(scanningByCount.label, 'Scanning · 14 songs');
  assert.equal(scanningByCount.items[0].detail, '14 songs indexed');

  const multi = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 2827 } },
    [
      { id: 'dl-1', kind: 'downloads', title: 'Downloading hearted songs', state: 'downloading', done: 2, total: 5, page: 'fetched' },
      { id: 'tag-1', kind: 'tags', title: 'Checking genre tags', state: 'checking', detail: '40 albums left', page: 'tags' },
    ]
  );
  assert.equal(multi.state, 'active');
  assert.equal(multi.label, '2 tasks running');
  assert.equal(multi.count, 2);
  assert.deepEqual(Array.from(multi.items, i => i.tab), ['fetched', 'tags']);
  assert.deepEqual(Array.from(multi.items, i => i.state), ['active', 'active']);

  const mixed = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 2827 } },
    [
      { id: 'dl-1', kind: 'downloads', title: 'Downloading hearted songs', state: 'downloading', done: 1, total: 3, page: 'fetched' },
      { id: 'w-1', kind: 'downloads', title: 'Heart download waiting', state: 'waiting', detail: 'Soulseek offline', page: 'downloads' },
    ]
  );
  assert.equal(mixed.state, 'active');
  assert.equal(mixed.label, '1 running, 1 needs attention');
  assert.equal(mixed.count, 2);
  assert.deepEqual(Array.from(mixed.items, i => i.state), ['active', 'warn']);

  const mixedPlural = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 2827 } },
    [
      { id: 'dl-1', kind: 'downloads', title: 'Downloading hearted songs', state: 'downloading', page: 'fetched' },
      { id: 'h-1', kind: 'health', title: 'Checking duplicates', state: 'running', page: 'health' },
      { id: 'w-1', kind: 'downloads', title: 'Heart download waiting', state: 'waiting', page: 'downloads' },
      { id: 'w-2', kind: 'tags', title: 'Tag check paused', state: 'paused', page: 'tags' },
    ]
  );
  assert.equal(mixedPlural.state, 'active');
  assert.equal(mixedPlural.label, '2 running, 2 need attention');
  assert.equal(mixedPlural.count, 4);
  assert.deepEqual(Array.from(mixedPlural.items, i => i.state), ['active', 'active', 'warn', 'warn']);

  const singleJob = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 2827 } },
    [{ id: 'h-1', kind: 'health', title: 'Checking duplicates', state: 'running', page: 'health' }]
  );
  assert.equal(singleJob.state, 'active');
  assert.equal(singleJob.label, 'Checking duplicates');
  assert.equal(singleJob.count, 1);

  const warnOnly = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 500 } },
    [{ id: 'w-1', kind: 'downloads', title: 'Heart download waiting', state: 'waiting', detail: 'Soulseek offline', page: 'downloads' }]
  );
  assert.equal(warnOnly.state, 'warn');
  assert.equal(warnOnly.count, 1);
  assert.equal(warnOnly.items[0].tab, 'downloads');
  assert.equal(warnOnly.items[0].state, 'warn');

  const idle = QJ.summarizeBackgroundWork(
    { serverMode: 'octo', library: { scanning: false, tracks: 2827 } },
    []
  );
  assert.equal(idle.state, 'idle');
  assert.equal(idle.label, 'All quiet');
  assert.equal(idle.count, 0);
  assert.deepEqual(Array.from(idle.items), []);
});

test('buildSetupGuideSteps handles fresh Navidrome, active Octo scanning, fully ready Octo, and dismissal', () => {
  const { QJ } = loadQuickJump();

  const freshNav = QJ.buildSetupGuideSteps(
    {
      serverMode: 'navidrome',
      services: {
        navidrome: { ok: false, detail: 'Not configured' },
        slskd: { ok: true, configured: false },
      },
      library: { scanning: false, tracks: 0 },
    },
    { Server: { Mode: 'Navidrome' } }
  );
  assert.equal(freshNav.visible, true);
  assert.equal(freshNav.allCoreDone, false);
  assert.equal(freshNav.completedCount, 0);
  assert.equal(freshNav.totalCount, 4);
  assert.equal(freshNav.steps[0].state, 'todo');
  assert.equal(freshNav.steps[0].tab, 'subsonic');
  assert.equal(freshNav.steps[1].state, 'todo');
  assert.equal(freshNav.steps[1].tab, 'library');
  assert.doesNotMatch(freshNav.steps[1].detail, /Choose your music folder so Octo can scan/i);
  assert.equal(freshNav.steps[2].state, 'todo');
  assert.equal(freshNav.steps[2].href, '/player/');
  assert.match(freshNav.steps[2].detail, /once songs appear/i);
  assert.equal(freshNav.steps[3].state, 'optional');
  assert.equal(freshNav.steps[3].tab, 'soulseek');
  assert.ok(!freshNav.steps[3].detail.startsWith('Optional.'), 'downloads optional step omits redundant bare Optional prefix');

  const connectedNavNullTracks = QJ.buildSetupGuideSteps(
    {
      serverMode: 'navidrome',
      services: { navidrome: { ok: true } },
      library: { scanning: false },
    },
    { Server: { Mode: 'Navidrome' } }
  );
  assert.equal(connectedNavNullTracks.steps[0].state, 'done');
  assert.equal(connectedNavNullTracks.steps[0].tab, 'migration');
  assert.equal(connectedNavNullTracks.steps[1].state, 'done', 'connected Navidrome with null song count treats library as ready');
  assert.match(connectedNavNullTracks.steps[1].detail, /Navidrome/i);
  assert.doesNotMatch(connectedNavNullTracks.steps[1].detail, /Choose your music folder so Octo can scan/i);
  assert.equal(connectedNavNullTracks.steps[2].state, 'done');
  assert.equal(connectedNavNullTracks.allCoreDone, true);
  assert.equal(connectedNavNullTracks.visible, false);

  const connectedNavZeroTracks = QJ.buildSetupGuideSteps(
    {
      serverMode: 'navidrome',
      services: { navidrome: { ok: true } },
      library: { scanning: false, tracks: 0 },
    },
    { Server: { Mode: 'Navidrome' } }
  );
  assert.equal(connectedNavZeroTracks.steps[0].state, 'done');
  assert.equal(connectedNavZeroTracks.steps[0].tab, 'migration');
  assert.equal(connectedNavZeroTracks.steps[1].state, 'todo', 'explicit 0 tracks stays distinct from null');
  assert.doesNotMatch(connectedNavZeroTracks.steps[1].detail, /Choose your music folder so Octo can scan/i);
  assert.equal(connectedNavZeroTracks.visible, true);

  const connectedNavWithSongs = QJ.buildSetupGuideSteps(
    {
      serverMode: 'navidrome',
      services: { navidrome: { ok: true } },
      library: { scanning: false, tracks: 512 },
    },
    { Server: { Mode: 'Navidrome' } }
  );
  assert.equal(connectedNavWithSongs.steps[1].state, 'done');
  assert.match(connectedNavWithSongs.steps[1].detail, /512 songs ready in Navidrome/);
  assert.equal(connectedNavWithSongs.allCoreDone, true);
  assert.equal(connectedNavWithSongs.visible, false);

  const scanningOcto = QJ.buildSetupGuideSteps(
    {
      serverMode: 'octo',
      octo: { ok: true },
      services: { navidrome: { ok: true } },
      library: { scanning: true, scanRead: 420, scanTotal: 2827, tracks: 420 },
    },
    { Server: { Mode: 'Octo' } }
  );
  assert.equal(scanningOcto.visible, true);
  assert.equal(scanningOcto.allCoreDone, false);
  assert.equal(scanningOcto.steps[0].state, 'done');
  assert.equal(scanningOcto.steps[0].tab, 'subsonic');
  assert.equal(scanningOcto.steps[1].state, 'active');
  assert.match(scanningOcto.steps[1].detail, /420 \/ 2,827 songs/);

  const readyOcto = QJ.buildSetupGuideSteps(
    {
      serverMode: 'octo',
      octo: { ok: true },
      services: {
        navidrome: { ok: true },
        slskd: { ok: true, configured: true },
      },
      library: { scanning: false, tracks: 2827 },
    },
    { Server: { Mode: 'Octo' } }
  );
  assert.equal(readyOcto.allCoreDone, true);
  assert.equal(readyOcto.completedCount, 4);
  assert.equal(readyOcto.totalCount, 4);
  assert.equal(readyOcto.visible, false);
  assert.match(readyOcto.steps[1].detail, /2,827 songs indexed and ready/);
  assert.equal(readyOcto.steps[3].state, 'done');

  const mornyeReady = QJ.buildSetupGuideSteps(
    {
      serverMode: 'octo',
      octo: { ok: true },
      services: {
        navidrome: { ok: true },
        slskd: { ok: true, configured: false },
        mornye: { ok: true, configured: true },
      },
      library: { scanning: false, tracks: 0 },
    },
    { Server: { Mode: 'Octo' } }
  );
  assert.equal(mornyeReady.steps[3].state, 'done');
  assert.match(mornyeReady.steps[3].detail, /Mornye/);

  const dismissedScanning = QJ.buildSetupGuideSteps(
    {
      serverMode: 'octo',
      octo: { ok: true },
      services: { navidrome: { ok: true } },
      library: { scanning: true, scanRead: 100, scanTotal: 500, tracks: 100 },
    },
    { Server: { Mode: 'Octo' } },
    { dismissed: true }
  );
  assert.equal(dismissedScanning.visible, false);
  assert.equal(dismissedScanning.steps[2].state, 'done');

  const warnedGuide = QJ.buildSetupGuideSteps(
    {
      services: {
        navidrome: {
          ok: true,
          warning: true,
          state: 'warn',
          detail: 'Connected to the music server. Music can still play, but it does not say it is Navidrome.',
        },
        slskd: { ok: true },
      },
      musicBackend: {
        kind: 'subsonic',
        name: 'Music Server',
        warning: true,
        connected: true,
        configured: true,
      },
      library: { folderReady: true },
      setup: {
        rows: [
          { id: 'musicServer', required: true, state: 'warn', detail: 'Not Navidrome.' },
          { id: 'libraryFolder', required: true, state: 'ok', detail: 'Ready.' },
          { id: 'downloadSource', required: true, state: 'ok', detail: 'Ready.' },
        ],
      },
    },
    { Server: { Mode: 'ExternalSubsonic' } },
    { dismissed: false }
  );
  assert.equal(warnedGuide.visible, true);
  assert.equal(warnedGuide.steps[0].state, 'todo');
  assert.equal(warnedGuide.steps[0].title, 'Music server needs attention');
  assert.equal(warnedGuide.steps[0].tab, 'subsonic');
  assert.equal(warnedGuide.steps[0].actionLabel, 'Fix');
  assert.doesNotMatch(warnedGuide.steps[1].detail || '', /in Navidrome/);
});

test('mounted controller wires Ctrl+K palette, hit pulse, work pill popover, sign-in gate guard, and dismiss persistence', () => {
  const { QJ, timers, storage, storageMap } = loadQuickJump();
  const listeners = new Map();
  const openedTabs = [];
  let dismissedCount = 0;

  function makeControl(id, extra = {}) {
    const elListeners = new Map();
    return {
      id,
      hidden: Boolean(extra.hidden),
      value: '',
      innerHTML: '',
      textContent: '',
      dataset: {},
      style: {},
      attrs: {},
      focused: false,
      classList: makeClassList(extra.classes || []),
      setAttribute(k, v) { this.attrs[k] = String(v); },
      getAttribute(k) { return Object.hasOwn(this.attrs, k) ? this.attrs[k] : null; },
      removeAttribute(k) { delete this.attrs[k]; },
      focus() {
        this.focused = true;
        doc.activeElement = this;
      },
      addEventListener(type, fn) { elListeners.set(type, fn); },
      trigger(type, event = {}) { elListeners.get(type)?.(event); },
      contains() { return false; },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      ...extra,
    };
  }

  let openModal = false;
  const searchDoc = makeFakeSearchDoc();
  const elements = {
    'signin-gate': makeControl('signin-gate', { hidden: false }),
    'mobile-nav-toggle': makeControl('mobile-nav-toggle'),
    'mobile-drawer-backdrop': makeControl('mobile-drawer-backdrop', { hidden: true }),
    'admin-quick-search-btn': makeControl('admin-quick-search-btn'),
    'admin-cmd-palette': makeControl('admin-cmd-palette', { hidden: true }),
    'admin-cmd-input': makeControl('admin-cmd-input'),
    'admin-cmd-list': makeControl('admin-cmd-list'),
    'admin-cmd-close': makeControl('admin-cmd-close'),
    'admin-work-pill-wrap': makeControl('admin-work-pill-wrap', { hidden: true }),
    'admin-work-pill': makeControl('admin-work-pill'),
    'admin-work-label': makeControl('admin-work-label'),
    'admin-work-count': makeControl('admin-work-count', { hidden: true }),
    'admin-work-popover': makeControl('admin-work-popover', { hidden: true }),
    'admin-work-pop-meta': makeControl('admin-work-pop-meta'),
    'admin-work-pop-list': makeControl('admin-work-pop-list'),
    'status-setup-guide': makeControl('status-setup-guide', { hidden: true }),
    'setup-guide-steps': makeControl('setup-guide-steps'),
    'setup-guide-title': makeControl('setup-guide-title'),
    'setup-guide-progress': makeControl('setup-guide-progress'),
    'setup-guide-bar-fill': makeControl('setup-guide-bar-fill'),
    'setup-guide-dismiss': makeControl('setup-guide-dismiss'),
  };

  const doc = {
    body: { classList: makeClassList([]) },
    activeElement: elements['admin-quick-search-btn'],
    getElementById: id => elements[id] || null,
    querySelector: sel => {
      if (sel === '.modal-backdrop:not([hidden])') return openModal ? { id: 'confirm-modal' } : null;
      return null;
    },
    querySelectorAll: sel => searchDoc.querySelectorAll(sel),
    addEventListener: (type, fn) => listeners.set(type, fn),
  };

  QJ.mount({
    document: doc,
    storage,
    openTab: tab => openedTabs.push(tab),
    onDismissSetupGuide: () => { dismissedCount += 1; },
  });

  assert.equal(elements['admin-work-pill-wrap'].hidden, true, 'work pill stays hidden while sign-in gate is visible');

  let prevented = false;
  listeners.get('keydown')?.({ ctrlKey: true, key: 'k', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false, 'Ctrl+K is ignored while sign-in gate is open');
  assert.equal(elements['admin-cmd-palette'].hidden, true);

  elements['signin-gate'].hidden = true;
  QJ.onGateChange(false);
  assert.equal(elements['admin-work-pill-wrap'].hidden, false, 'work pill appears after sign-in');

  openModal = true;
  prevented = false;
  listeners.get('keydown')?.({ ctrlKey: true, key: 'k', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false, 'Ctrl+K open is blocked while a modal backdrop is visible');
  assert.equal(elements['admin-cmd-palette'].hidden, true);
  QJ.openPalette();
  assert.equal(elements['admin-cmd-palette'].hidden, true, 'openPalette() is blocked while a modal backdrop is visible');
  openModal = false;

  doc.body.classList.add('drawer-open');
  elements['mobile-nav-toggle'].setAttribute('aria-expanded', 'true');
  elements['mobile-drawer-backdrop'].hidden = false;

  listeners.get('keydown')?.({ ctrlKey: true, key: 'k', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(elements['admin-cmd-palette'].hidden, false);
  assert.equal(elements['admin-cmd-input'].focused, true);
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-0');
  assert.equal(doc.body.classList.contains('drawer-open'), false, 'opening palette closes mobile sidebar drawer');
  assert.equal(elements['mobile-nav-toggle'].getAttribute('aria-expanded'), 'false');
  assert.equal(elements['mobile-drawer-backdrop'].hidden, true);

  openModal = true;
  prevented = false;
  listeners.get('keydown')?.({ ctrlKey: true, key: 'k', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true, 'Ctrl+K still closes an already-open palette even if a modal is present');
  assert.equal(elements['admin-cmd-palette'].hidden, true);
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), null);
  openModal = false;

  QJ.openPalette();
  assert.equal(doc.activeElement, elements['admin-cmd-input']);
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-0');

  listeners.get('keydown')?.({ key: 'ArrowDown', preventDefault: () => {} });
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-1');
  elements['admin-cmd-list'].trigger('mousemove', {
    target: { closest: () => ({ dataset: { cmdIdx: '2' } }) },
  });
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-2', 'mousemove syncs aria-activedescendant');
  listeners.get('keydown')?.({ key: 'ArrowUp', preventDefault: () => {} });
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-1');
  listeners.get('keydown')?.({ key: 'ArrowUp', preventDefault: () => {} });
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-0');

  let tabPrevented = false;
  listeners.get('keydown')?.({ key: 'Tab', shiftKey: false, preventDefault: () => { tabPrevented = true; } });
  assert.equal(tabPrevented, true);
  assert.equal(doc.activeElement, elements['admin-cmd-close'], 'Tab moves focus from input to close button');

  let enterPrevented = false;
  const tabsBeforeCloseEnter = openedTabs.length;
  listeners.get('keydown')?.({ key: 'Enter', target: elements['admin-cmd-close'], preventDefault: () => { enterPrevented = true; } });
  assert.equal(enterPrevented, false, 'Enter on close button is not hijacked');
  assert.equal(openedTabs.length, tabsBeforeCloseEnter, 'Enter on close button does not execute palette item');

  listeners.get('keydown')?.({ key: 'Tab', shiftKey: false, preventDefault: () => {} });
  assert.equal(doc.activeElement, elements['admin-cmd-input'], 'Tab wraps focus from close button back to input');
  listeners.get('keydown')?.({ key: 'Tab', shiftKey: true, preventDefault: () => {} });
  assert.equal(doc.activeElement, elements['admin-cmd-close'], 'Shift+Tab wraps focus from input to close button');
  listeners.get('keydown')?.({ key: 'Tab', shiftKey: true, preventDefault: () => {} });
  assert.equal(doc.activeElement, elements['admin-cmd-input'], 'Shift+Tab moves focus from close button to input');

  let escStopped = false;
  let escPrevented = false;
  listeners.get('keydown')?.({
    key: 'Escape',
    preventDefault: () => { escPrevented = true; },
    stopImmediatePropagation: () => { escStopped = true; },
  });
  assert.equal(escPrevented, true);
  assert.equal(escStopped, true, 'Escape closing palette calls stopImmediatePropagation');
  assert.equal(elements['admin-cmd-palette'].hidden, true);

  QJ.openPalette();
  elements['admin-cmd-input'].value = 'zzzz-no-match-zzzz';
  elements['admin-cmd-input'].trigger('input');
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), null, 'clears aria-activedescendant on empty results');

  elements['admin-cmd-input'].value = 'bitrate';
  elements['admin-cmd-input'].trigger('input');
  assert.match(elements['admin-cmd-list'].innerHTML, /Maximum stream bitrate/);
  assert.equal(elements['admin-cmd-input'].getAttribute('aria-activedescendant'), 'admin-cmd-opt-0');

  listeners.get('keydown')?.({ key: 'Enter', target: elements['admin-cmd-input'], preventDefault: () => {} });
  assert.equal(elements['admin-cmd-palette'].hidden, true);
  assert.deepEqual(openedTabs, ['downloads']);

  const bitrateRow = searchDoc.querySelectorAll('.set-row').find(r => r.querySelector('.set-info-t')?.textContent === 'Maximum stream bitrate');
  assert.equal(bitrateRow.classList.contains('search-hit-pulse'), true, 'adds search-hit-pulse ring');
  assert.deepEqual({ ...bitrateRow.scrolled }, { behavior: 'smooth', block: 'center' });
  const pulseTimer = timers.find(t => t.ms === 2200);
  assert.ok(pulseTimer, 'schedules 2.2s pulse removal');
  pulseTimer.fn();
  assert.equal(bitrateRow.classList.contains('search-hit-pulse'), false, 'removes search-hit-pulse after 2.2s');

  elements['admin-quick-search-btn'].trigger('click');
  assert.equal(elements['admin-cmd-palette'].hidden, false);
  listeners.get('keydown')?.({ key: 'ArrowDown', preventDefault: () => {} });
  listeners.get('keydown')?.({ key: 'ArrowUp', preventDefault: () => {} });
  elements['admin-cmd-palette'].trigger('click', { target: elements['admin-cmd-palette'] });
  assert.equal(elements['admin-cmd-palette'].hidden, true, 'backdrop click dismisses palette');

  QJ.updateStatus({ serverMode: 'octo', library: { scanning: true, scanRead: 10, scanTotal: 50 } });
  assert.equal(elements['admin-work-label'].textContent, 'Scanning · 10 / 50');

  QJ.updateActivity([
    { id: 'w-1', kind: 'downloads', title: 'Heart download waiting', state: 'waiting', detail: 'Soulseek offline', page: 'downloads' },
  ]);
  assert.equal(elements['admin-work-label'].textContent, '1 running, 1 needs attention');
  assert.match(elements['admin-work-pop-list'].innerHTML, /class="admin-work-item is-active"[^>]*data-work-tab="status"/);
  assert.match(elements['admin-work-pop-list'].innerHTML, /class="admin-work-item is-warn"[^>]*data-work-tab="downloads"/);

  elements['admin-work-pill'].trigger('click', { stopPropagation: () => {} });
  assert.equal(elements['admin-work-popover'].hidden, false);
  elements['admin-work-pop-list'].trigger('click', {
    target: { closest: () => ({ dataset: { workTab: 'health' } }) },
  });
  assert.equal(elements['admin-work-popover'].hidden, true, 'clicking popover item closes popover');
  assert.equal(openedTabs[openedTabs.length - 1], 'health', 'clicking popover item jumps to task pane');
  elements['admin-work-pill'].trigger('click', { stopPropagation: () => {} });

  openModal = true;
  prevented = false;
  listeners.get('keydown')?.({ key: 'Escape', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false, 'Escape ignores work popover while a modal backdrop is open');
  assert.equal(elements['admin-work-popover'].hidden, false);
  openModal = false;

  listeners.get('keydown')?.({ key: 'Escape', preventDefault: () => {} });
  assert.equal(elements['admin-work-popover'].hidden, true);

  elements['setup-guide-dismiss'].trigger('click');
  assert.equal(storageMap.get(QJ.DISMISS_SETUP_GUIDE_KEY), '1');
  assert.equal(dismissedCount, 1);
});

test('mobile drawer Escape, Ctrl+S palette guard, and Setup Checklist required-error visibility hold in admin.js', () => {
  const drawerStart = adminJs.indexOf("mobileDrawerBackdrop?.addEventListener('click', () => setMobileDrawer(false));");
  const drawerEnd = adminJs.indexOf("if (mobileTopbar && 'ResizeObserver' in window)", drawerStart);
  assert.ok(drawerStart > 0 && drawerEnd > drawerStart);
  const drawerSnippet = adminJs.slice(drawerStart, drawerEnd);

  let drawerOpen = true;
  let openOverlaySelector = '#admin-cmd-palette:not([hidden])';
  let drawerClosedCalls = 0;
  let drawerKeyHandler = null;
  const drawerSandbox = {
    mobileDrawerBackdrop: { addEventListener() {} },
    mobileNavToggle: { focus() {} },
    setMobileDrawer: val => {
      drawerOpen = Boolean(val);
      if (!val) drawerClosedCalls += 1;
    },
    document: {
      body: { classList: { contains: cls => cls === 'drawer-open' && drawerOpen } },
      querySelector: sel => (openOverlaySelector && sel.includes(openOverlaySelector) ? {} : null),
      addEventListener: (type, fn) => { if (type === 'keydown') drawerKeyHandler = fn; },
    },
  };
  vm.runInNewContext(drawerSnippet, drawerSandbox);
  assert.ok(drawerKeyHandler, 'mobile drawer Escape listener attaches');

  for (const blocking of [
    '#admin-cmd-palette:not([hidden])',
    '#admin-work-popover:not([hidden])',
    '.modal-backdrop:not([hidden])',
  ]) {
    openOverlaySelector = blocking;
    drawerOpen = true;
    drawerClosedCalls = 0;
    drawerKeyHandler({ key: 'Escape' });
    assert.equal(drawerClosedCalls, 0, `mobile drawer ignores Escape while ${blocking} is open`);
  }
  openOverlaySelector = null;
  drawerOpen = true;
  drawerKeyHandler({ key: 'Escape' });
  assert.equal(drawerClosedCalls, 1, 'mobile drawer closes on Escape when no higher overlay is open');

  const ctrlSLine = adminJs.indexOf("if (!(event.ctrlKey || event.metaKey) || event.altKey || event.key.toLowerCase() !== 's') return;");
  const ctrlSStart = adminJs.lastIndexOf("document.addEventListener('keydown', event => {", ctrlSLine);
  const ctrlSEnd = adminJs.indexOf('function saveStatus(', ctrlSStart);
  assert.ok(ctrlSLine > 0 && ctrlSStart > 0 && ctrlSLine - ctrlSStart < 120, 'the Ctrl+S listener is the keydown listener sliced');
  assert.ok(ctrlSStart > 0 && ctrlSEnd > ctrlSStart);
  const ctrlSSnippet = adminJs.slice(ctrlSStart, ctrlSEnd);

  let ctrlSHandler = null;
  let paletteOpen = true;
  let submitted = 0;
  const fakeSubmit = { disabled: false, closest: () => null };
  const fakeForm = {
    querySelector: () => fakeSubmit,
    requestSubmit: () => { submitted += 1; },
  };
  const ctrlSSandbox = {
    rawDirty: false,
    rawForm: null,
    document: {
      activeElement: { closest: () => fakeForm },
      querySelector: sel => {
        if (sel === '#admin-cmd-palette:not([hidden])') return paletteOpen ? {} : null;
        if (sel === '.modal-backdrop:not([hidden])') return null;
        if (sel === 'section[data-pane].active') return { dataset: { pane: 'downloads' }, querySelectorAll: () => [] };
        return null;
      },
      addEventListener: (type, fn) => { if (type === 'keydown') ctrlSHandler = fn; },
    },
  };
  vm.runInNewContext(ctrlSSnippet, ctrlSSandbox);
  assert.ok(ctrlSHandler, 'Ctrl+S listener attaches');

  let ctrlSPrevented = false;
  ctrlSHandler({ ctrlKey: true, altKey: false, key: 's', preventDefault: () => { ctrlSPrevented = true; } });
  assert.equal(ctrlSPrevented, true);
  assert.equal(submitted, 0, 'Ctrl+S returns early while #admin-cmd-palette is open');

  paletteOpen = false;
  ctrlSHandler({ ctrlKey: true, altKey: false, key: 's', preventDefault: () => {} });
  assert.equal(submitted, 1, 'Ctrl+S submits active form once palette is closed');

  const checklistStart = adminJs.indexOf('function renderSetupChecklist() {');
  const checklistEnd = adminJs.indexOf("document.getElementById('setup-summary')?.addEventListener", checklistStart);
  assert.ok(checklistStart > 0 && checklistEnd > checklistStart);
  const checklistSnippet = adminJs.slice(checklistStart, checklistEnd);
  const foldsSnippet = [
    'const codeOpens = new WeakSet();',
    adminJs.slice(adminJs.indexOf('function openFoldOnce('), adminJs.indexOf('\n}\n', adminJs.indexOf('function openFoldOnce(')) + 3),
    adminJs.slice(adminJs.indexOf('function closeFoldOnce('), adminJs.indexOf('\n}\n', adminJs.indexOf('function closeFoldOnce(')) + 3),
    adminJs.slice(adminJs.indexOf('function setupMarkup('), adminJs.indexOf('\n}\n', adminJs.indexOf('function setupMarkup(')) + 3),
    adminJs.slice(adminJs.indexOf('function syncSetupFlags('), adminJs.indexOf('\n}\n', adminJs.indexOf('function syncSetupFlags(')) + 3),
  ].join('\n');

  function runChecklistCase({ writable, guideVisible, rows = null, summaryData = null }) {
    const wrap = {
      hidden: false,
      open: false,
      dataset: {},
      classList: makeClassList([]),
    };
    const holder = { dataset: {}, innerHTML: '' };
    const summary = { innerHTML: '' };
    const flaggedTabs = [];
    const effectiveRows = rows || [
      { title: 'Library folder', text: writable ? 'Octo can write here.' : 'Octo cannot write here.', state: writable ? 'ok' : 'bad', required: true, fix: { tab: 'library' } },
      { title: 'Last.fm', text: 'Not set up.', state: 'off', required: false, fix: { tab: 'lastfm' } },
    ];
    const effectiveSummary = summaryData || { text: writable ? 'Ready.' : '1 step left.', required: 1, done: writable ? 1 : 0, missing: writable ? 0 : 1, checking: 0 };
    const sandbox = {
      lastStatus: {
        serverMode: rows ? 'navidrome' : 'octo',
        setup: {
          rows: effectiveRows,
          summary: effectiveSummary,
        },
      },
      currentServerMode: rows ? 'navidrome' : 'octo',
      currentSettings: { Notifications: {} },
      managePlayerUrl: '/player/',
      setupRowMarkup: row => `<li>${row.title || row.label}</li>`,
      setupSummaryMarkup: s => `<span>${s.text}</span>`,
      pressGuard: () => true,
      resolveTab: tab => { flaggedTabs.push(tab); return { pane: tab, spot: null }; },
      window: {
        OctoAdminQuickJump: { renderSetupGuide: () => guideVisible },
      },
      document: {
        getElementById: id => ({
          'setup-checklist': holder,
          'setup-summary': summary,
          'setup-checklist-wrap': wrap,
        })[id] || null,
        querySelector: () => null,
        querySelectorAll: () => [],
      },
    };
    vm.runInNewContext(`${foldsSnippet}\n${checklistSnippet}\nrenderSetupChecklist();`, sandbox);
    assert.deepEqual(flaggedTabs, rows ? ['subsonic'] : (writable ? [] : ['library']), 'only the missing required row flags its page');
    assert.match(holder.innerHTML, rows ? /Music server/ : /Library folder/);
    return wrap;
  }

  const missingWrap = runChecklistCase({ writable: false, guideVisible: true });
  assert.equal(missingWrap.hidden, false, 'setup checklist stays visible when required items need attention');
  assert.equal(missingWrap.open, true, 'setup checklist opens when required items need attention');

  const warnWrap = runChecklistCase({
    writable: true,
    guideVisible: true,
    rows: [
      { id: 'musicServer', label: 'Music server', required: true, state: 'warn', detail: 'Other server.', fix: { tab: 'subsonic', label: 'Fix' } },
      { id: 'libraryFolder', label: 'Library folder', required: true, state: 'ok', detail: 'Ready.' },
      { id: 'downloadSource', label: 'Download source', required: true, state: 'ok', detail: 'Ready.' },
    ],
    summaryData: { required: 3, done: 3, missing: 0, checking: 0, text: '1 step needs attention.' },
  });
  assert.equal(warnWrap.hidden, false, 'setup checklist stays visible when a required item warns even if missing is 0');
  assert.equal(warnWrap.open, true, 'setup checklist opens when a required item warns');

  const cleanWrap = runChecklistCase({ writable: true, guideVisible: true });
  assert.equal(cleanWrap.hidden, true, 'setup checklist hides when guide is visible and no required items are missing');
});

test('HTML, CSS, icons, and hygiene checks stay clean and strictly layered', () => {
  const launchpadPos = indexHtml.indexOf('id="sidebar-player-launchpad"');
  const searchBtnPos = indexHtml.indexOf('id="admin-quick-search-btn"');
  const sidebarNavPos = indexHtml.indexOf('<nav class="sidebar-nav"');
  assert.ok(launchpadPos > 0 && searchBtnPos > launchpadPos && sidebarNavPos > searchBtnPos, 'search button sits right below launchpad and above sidebar nav');
  assert.match(indexHtml, /id="admin-quick-search-btn"[^>]*title="Jump to setting \(Ctrl\+K\)"/);
  assert.match(indexHtml, /id="admin-cmd-input"[^>]*role="combobox"/);
  assert.match(indexHtml, /Jump to setting\.\.\./);
  assert.match(indexHtml, /<kbd class="sidebar-search-kbd">Ctrl K<\/kbd>/);

  const railMediaStart = adminCss.lastIndexOf('@media (min-width: 761px) and (max-width: 1024px)');
  assert.ok(railMediaStart > adminCss.indexOf('.sidebar-search-slot {'), 'collapsed icon rail media query sits after base .sidebar-search-slot');
  const railBlock = adminCss.slice(railMediaStart, adminCss.indexOf('@media (max-width: 760px)', railMediaStart));
  assert.match(railBlock, /\.sidebar-search-slot\s*\{[\s\S]*?justify-content:\s*center;/);
  assert.match(railBlock, /\.sidebar-search-btn\s*\{[\s\S]*?width:\s*48px;[\s\S]*?height:\s*40px;/);
  assert.match(railBlock, /\.sidebar-search-label,\s*\.sidebar-search-kbd\s*\{\s*display:\s*none;\s*\}/);

  const mainClosePos = indexHtml.indexOf('</main>');
  const cmdPalettePos = indexHtml.indexOf('id="admin-cmd-palette"');
  const firstScriptPos = indexHtml.indexOf('<script src="/admin/listening.js">');
  assert.ok(cmdPalettePos > mainClosePos && cmdPalettePos < firstScriptPos, 'command palette sits outside .app before scripts');
  assert.match(indexHtml, /id="admin-work-pill-wrap" hidden/);
  assert.match(indexHtml, /id="status-setup-guide"[^>]*hidden/);

  const zVal = token => {
    const m = adminCss.match(new RegExp(`${token}:\\s*(\\d+);`));
    assert.ok(m, `${token} is defined in admin.css`);
    return Number(m[1]);
  };
  const zPill = zVal('--z-work-pill');
  const zTopbar = zVal('--z-topbar');
  const zDrawerBg = zVal('--z-drawer-scrim');
  const zDrawer = zVal('--z-drawer');
  const zModal = zVal('--z-modal');
  const zPalette = zVal('--z-cmd-palette');
  const zGate = zVal('--z-gate');
  const zToast = zVal('--z-toast');
  assert.ok(zPill < zTopbar && zTopbar < zDrawerBg && zDrawerBg < zDrawer && zDrawer < zModal && zModal < zPalette && zPalette < zGate && zGate < zToast, 'centralized z-index scale is strictly ordered');
  for (const gone of ['--z-mobile-topbar', '--z-drawer-backdrop', '--z-activity', '--z-signin-gate']) {
    assert.equal(adminCss.includes(gone), false, `${gone} is folded into the one scale`);
  }

  const spriteIds = new Set([...iconsSvg.matchAll(/<symbol id="([^"]+)"/g)].map(m => m[1]));
  const usedHtmlIcons = [...indexHtml.matchAll(/href="#([ib]-[a-z0-9-]+)"/gi)].map(m => m[1]);
  const usedJsIcons = [...quickJumpSource.matchAll(/#([ib]-[a-z0-9-]+)/gi)].map(m => m[1]);
  for (const id of [...usedHtmlIcons, ...usedJsIcons]) {
    assert.ok(spriteIds.has(id), `icon #${id} exists in icons.svg`);
  }

  const cssAdditionStart = adminCss.indexOf('.sidebar-search-slot {');
  const cssNote = words => `${'/' + '*'} ${words}`;
  const sharedBlocksStart = adminCss.indexOf(cssNote('Status: the apps address'), cssAdditionStart);
  const musicGraphStart = adminCss.indexOf('.music-graph-status-row {', sharedBlocksStart);
  const appsBlockStart = adminCss.indexOf(cssNote('Get the apps:'), musicGraphStart);
  assert.ok(cssAdditionStart > 0 && sharedBlocksStart > cssAdditionStart && musicGraphStart > sharedBlocksStart && appsBlockStart > musicGraphStart);
  const cssAddition = adminCss.slice(cssAdditionStart, sharedBlocksStart) + adminCss.slice(musicGraphStart, appsBlockStart);
  const workPillStart = indexHtml.indexOf('<div class="admin-work-pill-wrap"');
  const workPillEnd = indexHtml.indexOf('id="admin-work-pop-list"></div>') + 80;
  const htmlAddedBlocks = [
    indexHtml.slice(indexHtml.indexOf('<div class="sidebar-search-slot">'), indexHtml.indexOf('<nav class="sidebar-nav"')),
    indexHtml.slice(workPillStart, workPillEnd),
    indexHtml.slice(indexHtml.indexOf('<section class="set-card setup-guide"'), indexHtml.indexOf('<details class="set-card setup-checklist"')),
    indexHtml.slice(indexHtml.indexOf('<div class="admin-cmd-backdrop"'), indexHtml.indexOf('<script src="/admin/listening.js">')),
  ].join('\n');

  const commentPattern = new RegExp(`(${'/' + '/'}|${'/' + '\\*'}|${'\\*' + '/'}|${'<!' + '--'})`);
  const dashPattern = /[\u2014\u2013]/;

  for (const [label, text] of [
    ['quickJumpSource', quickJumpSource],
    ['cssAddition', cssAddition],
    ['htmlAddedBlocks', htmlAddedBlocks],
    ['ux-enhancements.test.mjs', testSource],
  ]) {
    assert.equal(commentPattern.test(text), false, `${label} has zero inline comments`);
    assert.equal(dashPattern.test(text), false, `${label} has zero em or en dashes`);
  }
});

function extractJsStringLiterals(source) {
  const literals = [];
  const beforeRegex = new Set(['', '(', ',', '=', ':', '[', '!', '&', '|', '?', '{', '}', ';', '+', '-', '*', '%', '<', '>', '~', '^']);
  const wordsBeforeRegex = new Set(['return', 'typeof', 'case', 'do', 'else', 'in', 'of', 'instanceof', 'new', 'delete', 'void', 'throw', 'yield', 'await']);
  const n = source.length;
  let i = 0;

  function regexMayStart(lastChar, lastIdx) {
    if (beforeRegex.has(lastChar)) return true;
    if (!/[\w$]/.test(lastChar)) return false;
    const m = /[\w$]+$/.exec(source.slice(Math.max(0, lastIdx - 20), lastIdx + 1));
    return m !== null && wordsBeforeRegex.has(m[0]);
  }

  function scanQuoted(quote) {
    let buf = '';
    i += 1;
    while (i < n && source[i] !== quote && source[i] !== '\n') {
      if (source[i] === '\\' && i + 1 < n) {
        buf += source[i] + source[i + 1];
        i += 2;
      } else {
        buf += source[i];
        i += 1;
      }
    }
    if (i < n && source[i] === quote) i += 1;
    literals.push(buf);
  }

  function scanRegex() {
    i += 1;
    let inClass = false;
    while (i < n && source[i] !== '\n') {
      const ch = source[i];
      if (ch === '\\') {
        i += 2;
        continue;
      }
      if (ch === '[') inClass = true;
      else if (ch === ']') inClass = false;
      else if (ch === '/' && !inClass) {
        i += 1;
        break;
      }
      i += 1;
    }
    while (i < n && /[a-z]/.test(source[i])) i += 1;
  }

  function scanTemplate() {
    let buf = '';
    i += 1;
    while (i < n && source[i] !== '`') {
      if (source[i] === '\\' && i + 1 < n) {
        buf += source[i] + source[i + 1];
        i += 2;
      } else if (source[i] === '$' && source[i + 1] === '{') {
        literals.push(buf);
        buf = '';
        i += 2;
        scanCode(true);
      } else {
        buf += source[i];
        i += 1;
      }
    }
    if (i < n && source[i] === '`') i += 1;
    literals.push(buf);
  }

  function scanCode(untilBrace) {
    let depth = 0;
    let last = '';
    let lastIdx = -1;
    while (i < n) {
      const ch = source[i];
      if (ch === "'" || ch === '"') {
        scanQuoted(ch);
        last = 'v';
        lastIdx = i - 1;
      } else if (ch === '`') {
        scanTemplate();
        last = 'v';
        lastIdx = i - 1;
      } else if (ch === '/') {
        if (regexMayStart(last, lastIdx)) {
          scanRegex();
          last = 'v';
          lastIdx = i - 1;
        } else {
          i += 1;
          last = '/';
          lastIdx = i - 1;
        }
      } else {
        if (ch === '{') depth += 1;
        if (ch === '}') {
          if (untilBrace && depth === 0) {
            i += 1;
            return;
          }
          depth -= 1;
        }
        if (!/\s/.test(ch)) {
          last = ch;
          lastIdx = i;
        }
        i += 1;
      }
    }
  }

  scanCode(false);
  return literals;
}

test('OctoAdminQuickJump JS literals and index.html additions satisfy Octo vocabulary hygiene', () => {
  const workPillStart = indexHtml.indexOf('<div class="admin-work-pill-wrap"');
  const workPillEnd = indexHtml.indexOf('id="admin-work-pop-list"></div>') + 80;
  const htmlAddedBlocks = [
    indexHtml.slice(indexHtml.indexOf('<div class="sidebar-search-slot">'), indexHtml.indexOf('<nav class="sidebar-nav"')),
    indexHtml.slice(workPillStart, workPillEnd),
    indexHtml.slice(indexHtml.indexOf('<section class="set-card setup-guide"'), indexHtml.indexOf('<details class="set-card setup-checklist"')),
    indexHtml.slice(indexHtml.indexOf('<div class="admin-cmd-backdrop"'), indexHtml.indexOf('<script src="/admin/listening.js">')),
  ].join('\n');

  const bannedVocab = [
    { name: 'slskd', re: /\bslskd\b/i },
    { name: 'lossless', re: /lossless/i },
    { name: 'quarantine', re: /quarantin/i },
    { name: 'preview', re: /\bpreview\b/i },
    { name: 'dry-run', re: /dry[ -]run/i },
    { name: 'track', re: /\btracks?\b/i },
    { name: 'captcha', re: /\bcaptcha\b/i },
  ];

  const jsLiterals = extractJsStringLiterals(quickJumpSource);
  assert.ok(jsLiterals.length > 100, 'extracts all QuickJump JS string and template literals');
  assert.ok(extractJsStringLiterals("const x = 'slskd'; const y = `${a} tracks`;").some(s => /\bslskd\b/.test(s)), 'scanner detects banned literals');
  const violations = [];
  for (const literal of jsLiterals) {
    for (const { name, re } of bannedVocab) {
      if (re.test(literal)) violations.push(`admin.js literal (${name}): ${literal}`);
    }
  }
  for (const { name, re } of bannedVocab) {
    const hit = htmlAddedBlocks.match(re);
    if (hit) violations.push(`index.html (${name}): ${hit[0]}`);
  }
  assert.deepEqual(violations, [], 'zero banned vocabulary hits across QuickJump JS literals and HTML additions');
});
