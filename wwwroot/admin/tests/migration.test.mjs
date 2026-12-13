import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const migrationSrc = fs.readFileSync(path.join(__dirname, '..', 'migration.js'), 'utf8');
const indexHtml = fs.readFileSync(path.join(__dirname, '..', 'index.html'), 'utf8');

function loadMigration() {
  const sandbox = { window: {}, globalThis: {}, setTimeout, clearTimeout };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;
  vm.runInNewContext(migrationSrc, sandbox, { filename: 'migration.js' });
  return sandbox.OctoMigration;
}

function makeFakeElement(id, tag = 'div') {
  const listeners = new Map();
  const classes = new Set();
  const attrs = new Map();
  return {
    id,
    tagName: tag.toUpperCase(),
    hidden: false,
    disabled: false,
    checked: id === 'mig-switch-mode',
    type: id.includes('pass') || id.includes('key') || id.includes('secret') ? 'password' : 'text',
    value: '',
    textContent: '',
    innerHTML: '',
    classList: {
      add: (c) => classes.add(c),
      remove: (c) => classes.delete(c),
      toggle: (c, force) => {
        if (force === undefined) {
          if (classes.has(c)) classes.delete(c);
          else classes.add(c);
        } else if (force) {
          classes.add(c);
        } else {
          classes.delete(c);
        }
      },
      contains: (c) => classes.has(c),
    },
    setAttribute: (k, v) => attrs.set(k, String(v)),
    getAttribute: (k) => attrs.get(k) ?? null,
    addEventListener: (ev, fn) => {
      if (!listeners.has(ev)) listeners.set(ev, []);
      listeners.get(ev).push(fn);
    },
    dispatch: (ev, eventObj = {}) => {
      for (const fn of listeners.get(ev) || []) {
        fn({ preventDefault() {}, ...eventObj });
      }
    },
    focus() {},
    querySelectorAll() {
      return [];
    },
  };
}

function makeFakeDoc() {
  const ids = [
    'navidrome-migration-section',
    'mig-pill-1',
    'mig-pill-2',
    'mig-pill-3',
    'mig-step-inspect',
    'mig-step-review',
    'mig-step-done',
    'mig-error',
    'mig-db-path',
    'mig-password-key',
    'mig-admin-user',
    'mig-admin-pass',
    'mig-inspect-btn',
    'mig-inspect-status',
    'mig-review-path',
    'mig-review-badges',
    'mig-review-kpis',
    'mig-review-warn',
    'mig-review-warn-list',
    'mig-review-key-wrap',
    'mig-review-password-key',
    'mig-recheck-key-btn',
    'mig-review-lastfm-wrap',
    'mig-lastfm-key',
    'mig-lastfm-secret',
    'mig-rollback-list',
    'mig-switch-mode',
    'mig-change-file-btn',
    'mig-back-btn',
    'mig-run-btn',
    'mig-run-status',
    'mig-done-badges',
    'mig-done-summary',
    'mig-done-kpis',
    'mig-done-notes',
    'mig-done-notes-list',
    'mig-done-reset-btn',
  ];
  const map = new Map();
  for (const id of ids) {
    map.set(id, makeFakeElement(id));
  }
  return {
    elements: map,
    getElementById: (id) => map.get(id) || null,
  };
}

test('migration.js buildPayload trims fields and omits empty optional secrets', () => {
  const M = loadMigration();
  const minimal = M.buildPayload({
    dbPath: '  /data/navidrome.db  ',
    passwordKey: '   ',
    switchToOctoMode: true,
  });
  assert.deepEqual({ ...minimal }, {
    dbPath: '/data/navidrome.db',
    switchToOctoMode: true,
  });

  const full = M.buildPayload({
    dbPath: '/data/navidrome.db',
    passwordKey: 'custom-key',
    adminUsername: 'alice',
    adminPassword: 'pw',
    lastFmApiKey: 'lfm-k',
    lastFmSecret: 'lfm-s',
    pathPrefixFrom: '  /data/media/music  ',
    pathPrefixTo: '',
    switchToOctoMode: false,
  });
  assert.equal(full.passwordKey, 'custom-key');
  assert.equal(full.adminUsername, 'alice');
  assert.equal(full.lastFmApiKey, 'lfm-k');
  assert.equal(full.lastFmSecret, 'lfm-s');
  assert.equal(full.pathPrefixFrom, '/data/media/music');
  assert.equal(full.pathPrefixTo, '');
  assert.equal(full.switchToOctoMode, false);
});

test('migration.js summarizePreviewKpis and summarizeReportKpis format 6 balanced tiles', () => {
  const M = loadMigration();
  const previewKpis = M.summarizePreviewKpis({
    counts: {
      users: 4,
      libraries: 2,
      userLibraryGrants: 6,
      songs: 1200,
      albums: 110,
      annotations: 340,
      playlists: 8,
      smartPlaylists: 3,
      playQueues: 2,
      bookmarks: 1,
      shares: 4,
      internetRadios: 5,
      playerCaps: 2,
      listenBrainzTokens: 2,
      lastFmSessions: 1,
    },
  });
  assert.equal(previewKpis.length, 6);
  assert.equal(previewKpis[0].label, 'Accounts');
  assert.equal(previewKpis[0].value, '4');
  assert.equal(previewKpis[2].value, '11');

  const reportKpis = M.summarizeReportKpis({
    usersCreated: 3,
    usersUpdated: 1,
    librariesImported: 2,
    aliasesRecorded: 1350,
    annotationsImported: 340,
    playlistsImported: 8,
    smartPlaylistsImported: 3,
    playQueuesImported: 2,
    bookmarksImported: 1,
    sharesImported: 4,
    internetRadiosImported: 5,
    playerCapsImported: 2,
    listenBrainzTokensImported: 2,
    lastFmSessionsImported: 1,
  });
  assert.equal(reportKpis.length, 6);
  assert.equal(reportKpis[0].value, '4');
  assert.equal(reportKpis[1].sub, '1,350 Navidrome IDs kept as aliases, so old links resolve');
  assert.equal(reportKpis[4].sub, '2 play queues · 1 bookmark · 4 shares');
  assert.equal(reportKpis[2].sub, 'Ratings, hearts, and play counts');
  assert.equal(
    M.summarizeReportKpis({ annotationsImported: 340, songsDated: 2827 })[2].sub,
    'Ratings, hearts, and play counts · 2,827 songs kept the date you added them'
  );
  assert.equal(
    M.summarizeReportKpis({ songsDated: 1 })[2].sub,
    'Ratings, hearts, and play counts · 1 song kept the date you added it'
  );
  assert.equal(previewKpis[0].sub, '2 libraries · 6 per-user library grants');
  assert.equal(previewKpis[3].sub, '2 play queues · 1 bookmark · 4 shares');
  assert.equal(previewKpis[4].sub, '5 radio stations · 2 player bitrate caps');

  const one = M.summarizePreviewKpis({ counts: { libraries: 1, userLibraryGrants: 1, playQueues: 1, bookmarks: 3, shares: 1, songs: 1, albums: 1 } });
  assert.equal(one[0].sub, '1 library · 1 per-user library grant');
  assert.equal(one[1].sub, 'across 1 song · 1 album');
  assert.equal(one[3].sub, '1 play queue · 3 bookmarks · 1 share');
});

test('migration.js full 3-step inspect -> review -> import workflow updates DOM and mode callback', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const calls = [];
  let switchedMode = null;
  const toasts = [];

  const api = async (url, init) => {
    calls.push({ url, body: JSON.parse(init.body) });
    if (url === '/api/admin/migration/inspect') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          dbPath: '/navidrome/navidrome.db',
          schemaVersion: 20250601000000,
          supported: true,
          counts: {
            users: 2,
            libraries: 1,
            userLibraryGrants: 2,
            songs: 420,
            albums: 35,
            annotations: 88,
            playlists: 4,
            smartPlaylists: 2,
            playQueues: 1,
            bookmarks: 0,
            shares: 1,
            internetRadios: 2,
            playerCaps: 1,
            listenBrainzTokens: 1,
            lastFmSessions: 1,
          },
          customPasswordKeyRequired: true,
          passwordKeyVerified: false,
          usersNeedingPasswordReset: ['alice'],
          needsLastFmKeys: true,
          lastFmUsers: ['alice'],
          listenBrainzUsers: ['alice'],
          warnings: ['Custom password encryption key required.'],
          rollbackNotes: ['Octo never writes to navidrome.db.', 'A safety snapshot is saved first.'],
        }),
      };
    }
    if (url === '/api/admin/migration/run') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          dbPath: '/navidrome/navidrome.db',
          schemaVersion: 20250601000000,
          preSnapshotTaken: true,
          librariesImported: 1,
          usersCreated: 2,
          usersUpdated: 0,
          aliasesRecorded: 455,
          annotationsImported: 88,
          playlistsImported: 4,
          smartPlaylistsImported: 2,
          playQueuesImported: 1,
          bookmarksImported: 0,
          sharesImported: 1,
          internetRadiosImported: 2,
          playerCapsImported: 1,
          lastFmSessionsImported: 1,
          listenBrainzTokensImported: 1,
          usersNeedingPasswordReset: [],
          lastFmUsersToRelink: [],
          switchedToOctoMode: true,
          rollbackNotes: [],
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: (m) => toasts.push(m),
    onModeSwitched: (m) => {
      switchedMode = m;
    },
  });

  // Step 1: empty path shows inline validation error without calling API
  await ctrl.runInspect();
  assert.equal(calls.length, 0);
  assert.equal(doc.elements.get('mig-error').hidden, false);

  // Fill path and inspect
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';
  const preview = await ctrl.runInspect();
  assert.ok(preview);
  assert.equal(ctrl.getState().step, 2);
  assert.equal(doc.elements.get('mig-step-review').hidden, false);
  assert.equal(doc.elements.get('mig-review-warn').hidden, false);
  assert.equal(doc.elements.get('mig-review-key-wrap').hidden, false);
  assert.equal(doc.elements.get('mig-review-lastfm-wrap').hidden, false);
  assert.match(doc.elements.get('mig-rollback-list').innerHTML, /never writes to navidrome\.db/);

  // Provide custom password key + Last.fm keys and run import
  doc.elements.get('mig-review-password-key').value = 'my-custom-key';
  doc.elements.get('mig-lastfm-key').value = 'lfm-key';
  doc.elements.get('mig-lastfm-secret').value = 'lfm-secret';

  const report = await ctrl.runImport();
  assert.ok(report);
  assert.equal(ctrl.getState().step, 3);
  assert.equal(doc.elements.get('mig-step-done').hidden, false);
  assert.equal(doc.elements.get('mig-done-notes').hidden, true);
  assert.equal(switchedMode, 'Octo');
  assert.equal(toasts.length, 1);
  assert.equal(calls[1].body.passwordKey, 'my-custom-key');
  assert.equal(calls[1].body.lastFmApiKey, 'lfm-key');
  assert.equal(calls[1].body.switchToOctoMode, true);
});

test('admin index.html wires migration.css, migration.js, and wizard element IDs', () => {
  assert.match(indexHtml, /href="\/admin\/migration\.css"/);
  assert.match(indexHtml, /src="\/admin\/migration\.js"/);
  assert.match(indexHtml, /id="navidrome-migration-section"/);
  assert.match(indexHtml, /id="move-to-octo-hub"/);
  assert.match(indexHtml, /id="umig-step-1"/);
  assert.match(indexHtml, /id="umig-step-2"/);
  assert.match(indexHtml, /id="umig-step-3"/);
  assert.match(indexHtml, /id="umig-step-4"/);
  assert.match(indexHtml, /id="umig-hybrid-strip"/);
  assert.match(indexHtml, /id="mig-navidrome-card"/);
  assert.match(indexHtml, /id="mig-step-inspect"/);
  assert.match(indexHtml, /id="mig-step-review"/);
  assert.match(indexHtml, /id="mig-step-done"/);
});

test('Universal Move to Octo hub ships all 13 local SVG brand marks with zero external URLs', () => {
  const M = loadMigration();
  const iconsSvg = fs.readFileSync(path.join(__dirname, '..', 'icons.svg'), 'utf8');
  const migCss = fs.readFileSync(path.join(__dirname, '..', 'migration.css'), 'utf8');

  assert.equal(M.DEFAULT_SOURCES.length, 13);
  const groups = new Set(M.DEFAULT_SOURCES.map((s) => s.group));
  assert.deepEqual([...groups].sort(), ['history', 'servers', 'streaming']);

  for (const s of M.DEFAULT_SOURCES) {
    assert.ok(s.iconId && s.iconId.startsWith('b-'), `expected brand symbol for ${s.kind}`);
    assert.match(
      iconsSvg,
      new RegExp(`id="${s.iconId}"`),
      `missing <symbol id="${s.iconId}"> in icons.svg`,
    );
  }

  assert.doesNotMatch(iconsSvg, /(?:href|src)\s*=\s*["']https?:\/\//i);
  assert.doesNotMatch(migCss, /https?:\/\//i);
  assert.doesNotMatch(migrationSrc, /\u2014/);
  assert.doesNotMatch(migCss, /\u2014/);
  assert.match(migCss, /\.mig-done-banner\.is-warn\s+\.mig-done-title\s+\.icon\s*\{[^}]*color:\s*var\(--warn\)/);
  assert.doesNotMatch(migCss, /var\(--surface-1\)/);
  assert.match(migCss, /grid-template-columns:\s*repeat\(auto-fill,\s*minmax\(206px,\s*1fr\)\)/);
  assert.match(migCss, /#mig-hub-stepper\s*\{[^}]*grid-template-columns:\s*repeat\(4,\s*minmax\(0,\s*1fr\)\)/);
  assert.match(migCss, /\.mig-source-logo\s*\{[^}]*background:\s*transparent/);
  assert.match(migCss, /@media\s*\(hover:\s*hover\)/);
  assert.match(migCss, /#move-to-octo-hub\s+\.set-input::placeholder/);
  assert.match(indexHtml, /Streaming-to-owned upgrade progress/);
  assert.ok(
    indexHtml.indexOf('id="umig-step-4"') < indexHtml.indexOf('id="umig-hybrid-strip"'),
    'expected umig-hybrid-strip to sit below umig-step-4',
  );
  const adminJsSrc = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');
  assert.doesNotMatch(adminJsSrc, /\nensureMigrationController\(\);\s*\n/);
  assert.doesNotMatch(adminJsSrc, /\nloadSonic\(\);\s*\n/);
  assert.doesNotMatch(adminJsSrc, /\nloadRadioOutcomes\(\);\s*\n/);
  assert.match(migCss, /#umig-step-3\s*\{[^}]*scroll-margin-top:/);
  assert.doesNotMatch(migCss, /\.mig-source-name\s*\{[^}]*white-space:\s*nowrap/);
  assert.match(migCss, /\.mig-source-card\s*\{[^}]*overflow:\s*hidden/);
});

test('Universal Hub passes targetUsername on inspect and updates diff counts on Match Review override', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const hubIds = [
    'move-to-octo-hub',
    'mig-navidrome-card',
    'mig-back-to-hub-btn',
    'umig-error',
    'umig-pill-1',
    'umig-pill-2',
    'umig-pill-3',
    'umig-pill-4',
    'umig-step-1',
    'umig-step-2',
    'umig-step-3',
    'umig-step-4',
    'umig-source-groups',
    'umig-hybrid-strip',
    'umig-hybrid-meta',
    'umig-hybrid-owned-bar',
    'umig-hybrid-stream-bar',
    'umig-reconcile-btn',
    'umig-step2-target-user',
    'umig-matched-badge',
    'umig-not-owned-badge',
    'umig-acquire-title',
    'umig-reassure-text',
  ];
  for (const id of hubIds) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }
  doc.elements.get('umig-step2-target-user').value = 'alice';

  const overrideSel = makeFakeElement('override-0');
  overrideSel.dataset = { umigOverride: '0' };
  overrideSel.value = 'song-99';
  doc.elements.get('umig-step-3').querySelectorAll = (sel) => (sel === '[data-umig-override]' ? [overrideSel] : []);

  const inspectBodies = [];
  const api = async (url, init = {}) => {
    if (url === '/api/admin/migration/sources') {
      return {
        ok: true,
        json: async () => ({
          sources: M.DEFAULT_SOURCES,
          detectedPaths: [],
          ownServerMode: true,
          librarySongCount: 50,
          tricklePerHour: 10,
          users: ['brandon', 'alice'],
        }),
      };
    }
    if (url === '/api/admin/migration/progress') {
      return {
        ok: true,
        json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0, totalTracked: 0, pendingFavorites: 0 }, jobs: [] }),
      };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      inspectBodies.push(JSON.parse(init.body));
      return {
        ok: true,
        json: async () => ({
          sessionId: 'mig-test-2',
          sourceKind: 'spotify',
          sourceLabel: 'Spotify',
          onboardingMode: 'collector_diff',
          librarySongCount: 50,
          matchSummary: {
            total: 10,
            matchedTotal: 7,
            exactFile: 5,
            exactId: 2,
            exactMeta: 0,
            fuzzyHigh: 0,
            ambiguous: 1,
            unmatched: 2,
            matchPct: 70,
            elapsedMs: 8,
          },
          playlists: [],
          annotationsCount: 0,
          playEventsCount: 0,
          radiosCount: 0,
          sourceUsers: [],
          ambiguousSamples: [
            {
              trackIdx: 0,
              importedTitle: 'Idioteque',
              importedArtist: 'Radiohead',
              importedDuration: 309,
              candidates: [{ songId: 'song-99', title: 'Idioteque', artist: 'Radiohead', suffix: 'flac', score: 0.91 }],
            },
          ],
          warnings: [],
          rollbackNotes: [],
          tricklePerHour: 10,
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({ document: doc, api, toast: () => {} });
  await new Promise((r) => setTimeout(r, 10));

  const spotify = M.DEFAULT_SOURCES.find((s) => s.kind === 'spotify');
  ctrl.hub.openSourceStep2(spotify);
  assert.match(doc.elements.get('umig-step-2').innerHTML, /id="umig-step2-target-user"/);

  await ctrl.hub.runUniversalInspect();
  assert.equal(inspectBodies.length, 1);
  assert.equal(inspectBodies[0].targetUsername, 'alice');

  // Selecting an override decrements missing diff count from 3 -> 2 and matched 7 -> 8 immediately.
  ctrl.hub.updateMatchReviewCounts();
  assert.match(doc.elements.get('umig-matched-badge').textContent, /Matched 8 \/ 10/);
  assert.match(doc.elements.get('umig-not-owned-badge').textContent, /2 streaming \/ missing/);
  assert.match(doc.elements.get('umig-acquire-title').textContent, /\(2 tracks\)/);
});

test('summarizeUniversalPreviewKpis and summarizeUniversalReportKpis return 6 balanced tiles', () => {
  const M = loadMigration();
  const previewTiles = M.summarizeUniversalPreviewKpis({
    matchSummary: {
      total: 100,
      matchedTotal: 82,
      exactFile: 50,
      exactId: 20,
      exactMeta: 10,
      fuzzyHigh: 2,
      ambiguous: 4,
      unmatched: 14,
      matchPct: 82,
      elapsedMs: 120,
    },
    playlists: [
      { id: 'pl1', name: 'Favorites', trackCount: 50, matchedCount: 45, isSmart: false },
      { id: 'pl2', name: 'Recent', trackCount: 0, matchedCount: 0, isSmart: true },
    ],
    annotationsCount: 60,
    playEventsCount: 1500,
    radiosCount: 3,
  });
  assert.equal(previewTiles.length, 6);
  assert.equal(previewTiles[0].value, '82');
  assert.equal(previewTiles[1].value, '14');
  assert.equal(previewTiles[2].value, '4');
  assert.equal(previewTiles[3].value, '2');

  const reportTiles = M.summarizeUniversalReportKpis({
    ownedMatched: 82,
    streamingHybridTracks: 14,
    queuedToAcquire: 14,
    playlistsImported: 2,
    playlistsMerged: 1,
    smartPlaylistsImported: 1,
    annotationsImported: 60,
    pendingFavoritesSaved: 5,
    playEventsImported: 1500,
    radiosImported: 3,
  });
  assert.equal(reportTiles.length, 6);
  assert.equal(reportTiles[0].value, '82');
  assert.equal(reportTiles[1].value, '14');
  assert.equal(reportTiles[2].value, '14');
  assert.equal(reportTiles[3].value, '4');
});

test('Universal Hub 4-step workflow handles Mode 1 zero-local Spotify streaming migration', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const hubIds = [
    'move-to-octo-hub',
    'mig-navidrome-card',
    'mig-back-to-hub-btn',
    'umig-error',
    'umig-pill-1',
    'umig-pill-2',
    'umig-pill-3',
    'umig-pill-4',
    'umig-step-1',
    'umig-step-2',
    'umig-step-3',
    'umig-step-4',
    'umig-source-groups',
    'umig-hybrid-strip',
    'umig-hybrid-meta',
    'umig-hybrid-owned-bar',
    'umig-hybrid-stream-bar',
    'umig-reconcile-btn',
  ];
  for (const id of hubIds) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }

  const calls = [];
  const toasts = [];
  const api = async (url, init = {}) => {
    calls.push({ url, method: init.method || 'GET', body: init.body ? JSON.parse(init.body) : null });
    if (url === '/api/admin/migration/sources') {
      return {
        ok: true,
        json: async () => ({
          sources: M.DEFAULT_SOURCES,
          detectedPaths: [],
          ownServerMode: true,
          librarySongCount: 0,
          tricklePerHour: 15,
          users: ['brandon'],
        }),
      };
    }
    if (url === '/api/admin/migration/progress') {
      return {
        ok: true,
        json: async () => ({
          hybrid: { ownedCount: 0, streamingCount: 0, totalTracked: 0, pendingFavorites: 0 },
          jobs: [],
        }),
      };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      return {
        ok: true,
        json: async () => ({
          sessionId: 'mig-test-1',
          sourceKind: 'spotify',
          sourceLabel: 'Spotify',
          onboardingMode: 'streaming_zero_local',
          librarySongCount: 0,
          matchSummary: {
            total: 25,
            matchedTotal: 0,
            exactFile: 0,
            exactId: 0,
            exactMeta: 0,
            fuzzyHigh: 0,
            ambiguous: 0,
            unmatched: 25,
            matchPct: 0,
            elapsedMs: 12,
          },
          playlists: [{ id: 'pl-1', name: 'Liked Songs', trackCount: 25, matchedCount: 0, isSmart: false }],
          annotationsCount: 25,
          playEventsCount: 0,
          radiosCount: 0,
          sourceUsers: [],
          ambiguousSamples: [],
          warnings: [],
          rollbackNotes: ['Safety snapshot saved first.'],
          tricklePerHour: 15,
        }),
      };
    }
    if (url === '/api/admin/migration/universal/run') {
      return {
        ok: true,
        json: async () => ({
          jobId: 'job-test-1',
          sourceKind: 'spotify',
          sourceLabel: 'Spotify',
          status: 'completed',
          preSnapshotTaken: true,
          targetUsername: 'brandon',
          ownedMatched: 0,
          streamingHybridTracks: 25,
          queuedToAcquire: 25,
          playlistsImported: 1,
          playlistsMerged: 0,
          smartPlaylistsImported: 0,
          annotationsImported: 0,
          pendingFavoritesSaved: 25,
          playEventsImported: 0,
          radiosImported: 0,
          unmatchedCount: 25,
          switchedToOctoMode: false,
          errors: [],
          itemErrors: [],
          notes: ['Queued 25 missing tracks <script>alert(1)</script> for gentle acquisition.'],
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({ document: doc, api, toast: (m) => toasts.push(m) });
  await new Promise((r) => setTimeout(r, 10));

  const groupsHtml = doc.elements.get('umig-source-groups').innerHTML;
  assert.match(groupsHtml, /Spotify/);
  assert.match(groupsHtml, /Plex/);
  assert.match(groupsHtml, /ListenBrainz/);
  assert.match(groupsHtml, /data-count="5"/);
  assert.match(groupsHtml, /data-count="3"/);

  const lastFm = M.DEFAULT_SOURCES.find((s) => s.kind === 'last-fm');
  assert.deepEqual([...lastFm.inputModes], ['file']);

  const spotify = M.DEFAULT_SOURCES.find((s) => s.kind === 'spotify');
  ctrl.hub.openSourceStep2(spotify);
  assert.equal(ctrl.hub.getHubState().step, 2);
  const step2Html = doc.elements.get('umig-step-2').innerHTML;
  assert.match(step2Html, /Spotify/);
  assert.match(step2Html, /mig-dropzone-icon/);

  const preview = await ctrl.hub.runUniversalInspect();
  assert.ok(preview);
  assert.equal(ctrl.hub.getHubState().step, 3);
  const step3Html = doc.elements.get('umig-step-3').innerHTML;
  assert.match(step3Html, /Zero-Wait ready/);
  assert.doesNotMatch(step3Html, /mig-badge ok" id="umig-matched-badge"/);
  assert.match(step3Html, /Zero-Wait Onboarding \(0 local files needed\)/);
  assert.match(step3Html, /Stream Now \+ Gradually Build My Owned Library/);
  assert.match(step3Html, /mig-onboard-radio/);
  assert.match(step3Html, /<details class="mig-disclosure">/);

  const report = await ctrl.hub.runUniversalCommit();
  assert.ok(report);
  assert.equal(ctrl.hub.getHubState().step, 4);
  assert.equal(doc.elements.get('umig-hybrid-strip').hidden, true);
  const step4Html = doc.elements.get('umig-step-4').innerHTML;
  assert.match(step4Html, /mig-done-medallion/);
  assert.match(step4Html, /mig-done-cta-row/);
  assert.match(step4Html, /data-umig-csv-job="job-test-1"/);
  assert.doesNotMatch(step4Html, /<script>alert\(1\)<\/script>/);
  assert.match(step4Html, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
  assert.equal(toasts.length, 1);
});

test('migration.js done notes name the smart playlists that came in as regular playlists', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const api = async (url) => {
    assert.equal(url, '/api/admin/migration/run');
    return {
      ok: true,
      status: 200,
      json: async () => ({
        dbPath: '/navidrome/navidrome.db',
        schemaVersion: 20250601000000,
        preSnapshotTaken: true,
        librariesImported: 1,
        usersCreated: 1,
        usersUpdated: 0,
        aliasesRecorded: 0,
        annotationsImported: 0,
        playlistsImported: 3,
        smartPlaylistsImported: 1,
        smartPlaylistsAsManual: ['Chain', 'Live cuts'],
        smartPlaylistsCapped: ['Loved holds the first 2,000 of 2,450 songs.'],
        playQueuesImported: 0,
        bookmarksImported: 0,
        sharesImported: 0,
        internetRadiosImported: 0,
        playerCapsImported: 0,
        lastFmSessionsImported: 0,
        listenBrainzTokensImported: 0,
        usersNeedingPasswordReset: [],
        lastFmUsersToRelink: [],
        switchedToOctoMode: false,
        rollbackNotes: [],
      }),
    };
  };
  const ctrl = M.mount({ document: doc, api, toast: () => {}, onModeSwitched: () => {} });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';
  const report = await ctrl.runImport();
  assert.ok(report);
  assert.equal(doc.elements.get('mig-done-notes').hidden, false);
  assert.match(
    doc.elements.get('mig-done-notes-list').innerHTML,
    /came in as regular playlists of the songs Navidrome had in them: Chain, Live cuts\./,
  );
  assert.match(
    doc.elements.get('mig-done-notes-list').innerHTML,
    /A smart playlist plays up to 2,000 songs\. Loved holds the first 2,000 of 2,450 songs\./,
  );
});

test('dedicated Move to Octo pane, sidebar nav, subsonic pointer card, and hash redirect are wired cleanly', () => {
  const adminJsSrc = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');
  const navIdx = indexHtml.indexOf('data-tab="subsonic"');
  const migNavIdx = indexHtml.indexOf('data-tab="migration"');
  const libNavIdx = indexHtml.indexOf('data-tab="library"');
  assert.ok(navIdx > 0 && migNavIdx > navIdx && libNavIdx > migNavIdx, 'Move to Octo sits right after Music server in Setup nav');

  const subsonicPaneStart = indexHtml.indexOf('<section data-pane="subsonic">');
  const subsonicPaneEnd = indexHtml.indexOf('</section>', subsonicPaneStart);
  const subsonicPaneHtml = indexHtml.slice(subsonicPaneStart, subsonicPaneEnd);
  assert.doesNotMatch(subsonicPaneHtml, /id="navidrome-migration-section"/);
  assert.match(subsonicPaneHtml, /data-open-tab="migration"/);
  assert.match(subsonicPaneHtml, /Open Move to Octo/);

  const migPaneStart = indexHtml.indexOf('<section data-pane="migration">');
  const migPaneEnd = indexHtml.indexOf('</section>', migPaneStart);
  assert.ok(migPaneStart > 0 && migPaneEnd > migPaneStart, 'dedicated migration pane exists');
  const migPaneHtml = indexHtml.slice(migPaneStart, migPaneEnd);
  assert.match(migPaneHtml, /id="mig-focus-bar"/);
  assert.match(migPaneHtml, /id="mig-exit-focus-btn"/);
  assert.match(migPaneHtml, /id="mig-focus-crumb"/);
  assert.match(migPaneHtml, /id="mig-focus-all-sources-btn"/);
  assert.match(migPaneHtml, /id="mig-page-header"/);
  assert.match(migPaneHtml, /id="navidrome-migration-section"\s+data-spot="move-to-octo-hub"/);
  assert.match(migPaneHtml, /id="mig-review-warn-title"/);
  assert.match(migPaneHtml, /id="mig-review-wal-help"/);

  assert.match(adminJsSrc, /'subsonic\/move-to-octo-hub': 'migration',/);
  const tabsStart = adminJsSrc.indexOf('// ── Tabs');
  const tabsEnd = adminJsSrc.indexOf('// ── end Tabs', tabsStart);
  assert.ok(tabsStart >= 0 && tabsEnd > tabsStart, 'the Tabs block is in admin.js');
  const routesStart = adminJsSrc.indexOf('const paneRoutes');
  const routesEnd = adminJsSrc.indexOf('\n};\n', routesStart);
  const followed = [];
  const location = { hash: '#subsonic/move-to-octo-hub' };
  const tabsWorld = {
    location,
    history: { replaceState: (state, title, url) => { followed.push(`replace:${url}`); location.hash = url; } },
    document: {
      querySelector: sel => {
        const pane = /^section\[data-pane="([\w-]+)"\]$/.exec(sel)?.[1];
        if (pane === 'migration' || pane === 'subsonic') return { classList: { contains: () => false } };
        if (sel === '[data-spot="move-to-octo-hub"]') return { closest: () => ({ dataset: { pane: 'migration' } }) };
        return null;
      },
    },
    activateTab: name => followed.push(`tab:${name}`),
    showSpot: spot => followed.push(`spot:${spot}`),
  };
  vm.createContext(tabsWorld);
  vm.runInContext([
    adminJsSrc.slice(routesStart, routesEnd + 3),
    adminJsSrc.slice(tabsStart, tabsEnd),
    'globalThis.follow = followHash;',
  ].join('\n'), tabsWorld);
  tabsWorld.follow();
  assert.deepEqual(followed, ['replace:#migration', 'tab:migration'], 'the old Music server hub address opens Move to Octo');
  assert.match(adminJsSrc, /onExitFocus:\s*\(\)\s*=>\s*openTab\(lastNonMigrationTab \|\| 'status'\)/);
});

test('focus mode toggles body.mig-focused across Navidrome, Universal Hub steps, All sources, Back to Admin, and inactive pane', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const body = makeFakeElement('body', 'body');
  const migPane = makeFakeElement('mig-pane', 'section');
  migPane.classList.add('active');
  doc.body = body;
  doc.querySelector = (sel) => (sel === 'section[data-pane="migration"]' ? migPane : null);

  const extraIds = [
    'move-to-octo-hub',
    'mig-navidrome-card',
    'mig-back-to-hub-btn',
    'mig-focus-bar',
    'mig-focus-crumb',
    'mig-exit-focus-btn',
    'mig-focus-all-sources-btn',
    'umig-error',
    'umig-pill-1',
    'umig-pill-2',
    'umig-pill-3',
    'umig-pill-4',
    'umig-step-1',
    'umig-step-2',
    'umig-step-3',
    'umig-step-4',
    'umig-source-groups',
    'umig-hybrid-strip',
    'umig-hybrid-meta',
    'umig-hybrid-owned-bar',
    'umig-hybrid-stream-bar',
    'umig-reconcile-btn',
  ];
  for (const id of extraIds) {
    const el = makeFakeElement(id);
    el.style = {};
    if (id === 'mig-navidrome-card' || id === 'mig-focus-bar') el.hidden = true;
    doc.elements.set(id, el);
  }

  let exited = 0;
  const api = async (url) => {
    if (url === '/api/admin/migration/sources') {
      return { ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users: ['brandon'] }) };
    }
    return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0 } }) };
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: () => {},
    onExitFocus: () => {
      exited += 1;
    },
  });

  assert.equal(body.classList.contains('mig-focused'), false);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, true);

  const navSource = M.DEFAULT_SOURCES.find((s) => s.kind === 'navidrome');
  ctrl.hub.openSourceStep2(navSource);
  assert.equal(body.classList.contains('mig-focused'), true);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, false);
  assert.equal(doc.elements.get('mig-focus-crumb').textContent, 'Move from Navidrome');

  doc.elements.get('mig-focus-all-sources-btn').dispatch('click');
  assert.equal(body.classList.contains('mig-focused'), false);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, true);
  assert.equal(doc.elements.get('mig-navidrome-card').hidden, true);

  const plexSource = M.DEFAULT_SOURCES.find((s) => s.kind === 'plex');
  ctrl.hub.openSourceStep2(plexSource);
  assert.equal(body.classList.contains('mig-focused'), true);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, false);
  assert.equal(doc.elements.get('mig-focus-crumb').textContent, 'Move from Plex / Plexamp');

  migPane.classList.remove('active');
  ctrl.syncFocusMode();
  assert.equal(body.classList.contains('mig-focused'), false);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, true);

  migPane.classList.add('active');
  ctrl.syncFocusMode();
  assert.equal(body.classList.contains('mig-focused'), true);

  doc.elements.get('mig-exit-focus-btn').dispatch('click');
  assert.equal(exited, 1);
  assert.equal(body.classList.contains('mig-focused'), false);
  assert.equal(doc.elements.get('mig-focus-bar').hidden, true);
});

test('classifyMigrationWarnings, renderPauseServerHelpMarkup, calm vs hard WAL modes, Re-inspect, and Universal Hub WAL guide work cleanly', async () => {
  const M = loadMigration();
  const split = M.classifyMigrationWarnings([
    'Found active -wal journal next to navidrome.db',
    'Database has active WAL transactions',
    'Custom password encryption key required.',
  ]);
  assert.equal(split.walWarnings.length, 2);
  assert.deepEqual([...split.otherWarnings], ['Custom password encryption key required.']);

  const helpHtml = M.renderPauseServerHelpMarkup('Plex / Plexamp', 'plex');
  assert.match(helpHtml, /How to pause Plex \/ Plexamp \(optional\)/);
  assert.match(helpHtml, /data-mig-copy="docker compose stop plex"/);
  assert.match(helpHtml, /docker compose start plex/);
  assert.match(helpHtml, /find plex, and click Stop\./);
  assert.match(helpHtml, /data-mig-copy="sudo systemctl stop plex"/);

  const doc = makeFakeDoc();
  for (const id of ['mig-review-warn-title', 'mig-review-warn-icon', 'mig-review-wal-help', 'mig-wal-reinspect-btn']) {
    doc.elements.set(id, makeFakeElement(id));
  }
  doc.elements.get('mig-wal-reinspect-btn').hidden = true;
  const toasts = [];
  let inspectCalls = 0;
  const basePreview = {
    dbPath: '/navidrome/navidrome.db',
    schemaVersion: 20250601000000,
    counts: { users: 1, libraries: 1, userLibraryGrants: 1, songs: 10, albums: 1, annotations: 2, playlists: 1, smartPlaylists: 0, playQueues: 0, bookmarks: 0, shares: 0, internetRadios: 0, playerCaps: 0, listenBrainzTokens: 0, lastFmSessions: 0 },
    customPasswordKeyRequired: false,
    passwordKeyVerified: true,
    needsLastFmKeys: false,
    rollbackNotes: ['Read-only.'],
  };
  const api = async (url) => {
    assert.equal(url, '/api/admin/migration/inspect');
    inspectCalls += 1;
    if (inspectCalls === 1) {
      return { ok: true, json: async () => ({ ...basePreview, warnings: ['Found active -wal journal alongside navidrome.db.'] }) };
    }
    return { ok: true, json: async () => ({ ...basePreview, warnings: [] }) };
  };

  const ctrl = M.mount({ document: doc, api, toast: (m, t) => toasts.push({ m, t }) });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';

  await ctrl.runInspect();
  assert.equal(doc.elements.get('mig-review-warn').hidden, false);
  assert.equal(doc.elements.get('mig-review-warn').classList.contains('is-calm'), true);
  assert.equal(doc.elements.get('mig-review-warn-title').textContent, 'Navidrome is still running (safe to continue)');
  assert.equal(doc.elements.get('mig-review-warn-icon').getAttribute('href'), '#i-info-fill');
  assert.equal(doc.elements.get('mig-review-warn-list').hidden, true);
  assert.equal(doc.elements.get('mig-review-wal-help').hidden, false);
  assert.equal(doc.elements.get('mig-wal-reinspect-btn').hidden, false);
  assert.doesNotMatch(doc.elements.get('mig-review-wal-help').innerHTML, /mig-wal-action-row/);
  assert.match(doc.elements.get('mig-review-wal-help').innerHTML, /docker compose stop navidrome/);

  ctrl.renderPreview({
    ...basePreview,
    customPasswordKeyRequired: true,
    warnings: ['Active WAL file detected.', 'Custom password encryption key required.'],
  });
  assert.equal(doc.elements.get('mig-review-warn').classList.contains('is-calm'), false);
  assert.equal(doc.elements.get('mig-review-warn-title').textContent, 'Action recommended before importing');
  assert.equal(doc.elements.get('mig-review-warn-icon').getAttribute('href'), '#i-warning');
  assert.equal(doc.elements.get('mig-review-warn-list').hidden, false);
  assert.match(doc.elements.get('mig-review-warn-list').innerHTML, /Custom password encryption key required\./);
  assert.doesNotMatch(doc.elements.get('mig-review-warn-list').innerHTML, /Active WAL/);
  assert.equal(doc.elements.get('mig-review-wal-help').hidden, false);
  assert.equal(doc.elements.get('mig-wal-reinspect-btn').hidden, false);

  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '#mig-wal-reinspect-btn' ? {} : null) },
  });
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(inspectCalls, 2);
  assert.equal(doc.elements.get('mig-review-warn').hidden, true);
  assert.equal(doc.elements.get('mig-wal-reinspect-btn').hidden, true);
  assert.match(doc.elements.get('mig-review-badges').innerHTML, /Flushed and ready/);
  assert.equal(toasts.length, 1);
  assert.match(toasts[0].m, /Navidrome is paused and flushed/);

  const hubDoc = makeFakeDoc();
  for (const id of [
    'move-to-octo-hub', 'mig-navidrome-card', 'mig-back-to-hub-btn', 'umig-error',
    'umig-pill-1', 'umig-pill-2', 'umig-pill-3', 'umig-pill-4',
    'umig-step-1', 'umig-step-2', 'umig-step-3', 'umig-step-4',
    'umig-source-groups', 'umig-hybrid-strip', 'umig-hybrid-meta',
    'umig-hybrid-owned-bar', 'umig-hybrid-stream-bar', 'umig-reconcile-btn',
  ]) {
    const el = makeFakeElement(id);
    el.style = {};
    hubDoc.elements.set(id, el);
  }
  const hubApi = async (url) => {
    if (url === '/api/admin/migration/sources') {
      return { ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users: ['brandon'] }) };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      return {
        ok: true,
        json: async () => ({
          sessionId: 's-wal-1',
          sourceKind: 'jellyfin',
          sourceLabel: 'Jellyfin',
          onboardingMode: 'collector_diff',
          matchSummary: { total: 5, matchedTotal: 5, ambiguous: 0, unmatched: 0, matchPct: 100, elapsedMs: 4 },
          playlists: [],
          annotationsCount: 0,
          playEventsCount: 0,
          radiosCount: 0,
          sourceUsers: [],
          ambiguousSamples: [],
          warnings: ['Jellyfin database has an active -wal journal.'],
          rollbackNotes: [],
          tricklePerHour: 10,
        }),
      };
    }
    return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0 } }) };
  };
  const hubCtrl = M.mount({ document: hubDoc, api: hubApi, toast: () => {} });
  hubCtrl.hub.openSourceStep2(M.DEFAULT_SOURCES.find((s) => s.kind === 'jellyfin'));
  await hubCtrl.hub.runUniversalInspect();
  const step3Html = hubDoc.elements.get('umig-step-3').innerHTML;
  assert.match(step3Html, /mig-warn-box is-calm/);
  assert.match(step3Html, /Jellyfin is still running \(safe to continue\)/);
  assert.match(step3Html, /<div class="mig-warn-head">[\s\S]*?id="umig-wal-reinspect-btn"[\s\S]*?<\/div>/);
  assert.doesNotMatch(step3Html, /mig-wal-action-row/);
  assert.match(step3Html, /data-mig-copy="docker compose stop jellyfin"/);
  assert.match(step3Html, /#i-info-fill/);
  assert.match(indexHtml, /<div class="mig-warn-head">[\s\S]*?id="mig-review-warn-title"[\s\S]*?id="mig-wal-reinspect-btn"[\s\S]*?<\/div>/);
});

test('Universal Hub Step 3 Re-inspect disables controls, updates status text, and preserves Step 3 target user', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of [
    'move-to-octo-hub', 'mig-navidrome-card', 'mig-back-to-hub-btn', 'umig-error',
    'umig-pill-1', 'umig-pill-2', 'umig-pill-3', 'umig-pill-4',
    'umig-step-1', 'umig-step-2', 'umig-step-3', 'umig-step-4',
    'umig-source-groups', 'umig-hybrid-strip', 'umig-hybrid-meta',
    'umig-hybrid-owned-bar', 'umig-hybrid-stream-bar', 'umig-reconcile-btn',
    'umig-step2-target-user', 'umig-target-user', 'umig-wal-reinspect-btn',
    'umig-run-btn', 'umig-step3-status',
  ]) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }
  doc.elements.get('umig-step2-target-user').value = 'alice';
  doc.elements.get('umig-target-user').value = 'bob';
  doc.elements.get('umig-step3-status').textContent = 'Automatic safety snapshot saved before writing.';

  const inspectBodies = [];
  let releaseSecondInspect = null;
  let inspectCount = 0;
  const makePreview = (warnings) => ({
    sessionId: `s-reinspect-${inspectCount}`,
    sourceKind: 'jellyfin',
    sourceLabel: 'Jellyfin',
    onboardingMode: 'collector_diff',
    matchSummary: { total: 5, matchedTotal: 5, ambiguous: 0, unmatched: 0, matchPct: 100, elapsedMs: 4 },
    playlists: [],
    annotationsCount: 0,
    playEventsCount: 0,
    radiosCount: 0,
    sourceUsers: [],
    ambiguousSamples: [],
    warnings,
    rollbackNotes: [],
    tricklePerHour: 10,
  });
  const api = async (url, init = {}) => {
    if (url === '/api/admin/migration/sources') {
      return { ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users: ['alice', 'bob'] }) };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      inspectCount += 1;
      inspectBodies.push(JSON.parse(init.body));
      if (inspectCount === 1) {
        return { ok: true, json: async () => makePreview(['Active -wal journal found.']) };
      }
      await new Promise((resolve) => { releaseSecondInspect = resolve; });
      return { ok: true, json: async () => makePreview([]) };
    }
    return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0 } }) };
  };

  const ctrl = M.mount({ document: doc, api, toast: () => {} });
  await new Promise((r) => setTimeout(r, 10));
  ctrl.hub.openSourceStep2(M.DEFAULT_SOURCES.find((s) => s.kind === 'jellyfin'));
  await ctrl.hub.runUniversalInspect();
  assert.equal(ctrl.hub.getHubState().step, 3);
  assert.equal(inspectBodies[0].targetUsername, 'alice');

  const reinspectBtn = doc.elements.get('umig-wal-reinspect-btn');
  const runBtn = doc.elements.get('umig-run-btn');
  const step3Status = doc.elements.get('umig-step3-status');

  const pending = ctrl.hub.runUniversalInspect();
  assert.equal(reinspectBtn.disabled, true);
  assert.equal(runBtn.disabled, true);
  assert.match(step3Status.textContent, /Re-inspecting Jellyfin/);

  releaseSecondInspect();
  await pending;

  assert.equal(reinspectBtn.disabled, false);
  assert.equal(runBtn.disabled, false);
  assert.equal(step3Status.textContent, 'Automatic safety snapshot saved before writing.');
  assert.equal(inspectBodies.length, 2);
  assert.equal(inspectBodies[1].targetUsername, 'bob');
  assert.equal(ctrl.hub.getHubState().targetUser, 'bob');
});

test('fallbackCopy honors execCommand boolean return and admin focus/sidebar/mobile-crumb guards hold', () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const appended = [];
  let execResult = false;
  doc.body = { appendChild: (el) => appended.push(el) };
  doc.createElement = (tag) => {
    const el = makeFakeElement('tmp', tag);
    el.style = {};
    el.select = () => {};
    el.remove = () => {};
    return el;
  };
  doc.execCommand = () => execResult;

  const toasts = [];
  const api = async () => ({ ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users: ['brandon'] }) });
  M.mount({ document: doc, api, toast: (m) => toasts.push(m) });

  const copyBtn = makeFakeElement('copy-1', 'button');
  copyBtn.dataset = {};
  copyBtn.textContent = 'Copy';
  copyBtn.setAttribute('data-mig-copy', 'docker compose stop navidrome');

  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '[data-mig-copy]' ? copyBtn : null) },
  });
  assert.equal(copyBtn.textContent, 'Copy failed');
  assert.equal(toasts.length, 1);
  clearTimeout(copyBtn._migCopyTimer);

  execResult = true;
  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '[data-mig-copy]' ? copyBtn : null) },
  });
  assert.equal(copyBtn.textContent, 'Copied');
  clearTimeout(copyBtn._migCopyTimer);

  const adminJs = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');
  const migCss = fs.readFileSync(path.join(__dirname, '..', 'migration.css'), 'utf8');
  assert.match(adminJs, /function updateFamilyEntry\(status\)\s*\{[\s\S]*?syncSidebarIndicator\(true\)/);
  assert.match(adminJs, /document\.fonts\?\.ready\?\.then\?\.\(\(\)\s*=>\s*syncSidebarIndicator\(true\)\)/);
  assert.match(adminJs, /name === 'migration' && document\.body\?\.classList\?\.contains\?\.\('mig-focused'\)[\s\S]*?mig-exit-focus-btn/);
  assert.match(migCss, /\.mig-warn-head-action\s*\{[^}]*margin-left:\s*auto/);
  assert.match(migCss, /@media\s*\(max-width:\s*760px\)\s*\{[\s\S]*?\.mig-focus-bar\s+\.mig-focus-crumb\s*\{\s*display:\s*none;\s*\}/);
});

test('admin and migration motion rules define Firefox-proof keyframes, sliding sidebar indicator, and reduced-motion guards', () => {
  const adminCss = fs.readFileSync(path.join(__dirname, '..', 'admin.css'), 'utf8');
  const adminJs = fs.readFileSync(path.join(__dirname, '..', 'admin.js'), 'utf8');
  const migCss = fs.readFileSync(path.join(__dirname, '..', 'migration.css'), 'utf8');

  assert.match(adminCss, /@keyframes\s+pane-in\s*\{[\s\S]*?translateY\(12px\)\s+scale\(0\.994\)/);
  assert.match(adminCss, /section\[data-pane\]\.active\s*\{[^}]*animation:\s*pane-in\s+250ms\s+cubic-bezier\(0\.22,\s*1,\s*0\.36,\s*1\)\s+both/);
  assert.match(adminCss, /@keyframes\s+modal-rise\s*\{[\s\S]*?translateY\(14px\)\s+scale\(0\.975\)/);
  assert.match(adminCss, /\.sidebar-nav-indicator\s*\{/);
  assert.match(adminCss, /\.sidebar-nav\.has-indicator\s+\.sidebar-nav-item\.active\s*\{[^}]*background:\s*transparent/);
  assert.match(adminCss, /\.btn:active\s*\{[^}]*scale\(0\.975\)/);
  assert.match(adminCss, /\.sidebar-nav-item:active\s*\{[^}]*scale\(0\.985\)/);
  assert.match(adminCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[\s\S]*?section\[data-pane\]\.active[\s\S]*?\.sidebar-nav-indicator/);
  assert.match(adminJs, /sidebar-nav-indicator/);
  assert.match(adminJs, /syncSidebarIndicator/);

  assert.match(migCss, /@keyframes\s+migStepIn\s*\{[\s\S]*?translateY\(12px\)\s+scale\(0\.992\)/);
  assert.match(migCss, /@keyframes\s+migReveal\s*\{/);
  assert.match(migCss, /\.mig-panel:not\(\[hidden\]\)[\s\S]*?animation:\s*migStepIn\s+240ms\s+cubic-bezier\(0\.22,\s*1,\s*0\.36,\s*1\)\s+both/);
  assert.match(migCss, /\.mig-disclosure\[open\]\s*>\s*\.mig-disclosure-body\s*\{[^}]*animation:\s*migReveal\s+200ms/);
  assert.match(migCss, /\.mig-focus-bar:not\(\[hidden\]\)\s*\{[^}]*animation:\s*migReveal\s+220ms/);
  assert.match(migCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[\s\S]*?\.mig-panel:not\(\[hidden\]\)/);
});

test('Navidrome Done renders live milestones, prominent Restart Octo now CTA when switched, and drives Restart to Octo Active to Live Scan handoff', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of ['mig-run-progress', 'mig-done-headline', 'mig-done-cta-row', 'mig-done-handoff']) {
    doc.elements.set(id, makeFakeElement(id));
  }
  doc.elements.get('mig-run-progress').hidden = true;
  doc.elements.get('mig-done-handoff').hidden = true;

  let fakeNow = 0;
  let statusCall = 0;
  let restartCalls = 0;
  const hookEvents = [];
  let releaseImport = null;

  const api = async (url, init = {}) => {
    if (url === '/api/admin/migration/run') {
      await new Promise((resolve) => { releaseImport = resolve; });
      return {
        ok: true,
        status: 200,
        json: async () => ({
          dbPath: '/navidrome/navidrome.db',
          schemaVersion: 20250601000000,
          preSnapshotTaken: true,
          librariesImported: 1,
          usersCreated: 2,
          usersUpdated: 0,
          aliasesRecorded: 120,
          annotationsImported: 95,
          playlistsImported: 5,
          smartPlaylistsImported: 1,
          playQueuesImported: 0,
          bookmarksImported: 0,
          sharesImported: 0,
          internetRadiosImported: 0,
          playerCapsImported: 0,
          lastFmSessionsImported: 0,
          listenBrainzTokensImported: 0,
          usersNeedingPasswordReset: [],
          lastFmUsersToRelink: [],
          switchedToOctoMode: true,
          rollbackNotes: [],
        }),
      };
    }
    if (url === '/api/admin/restart' && init.method === 'POST') {
      restartCalls += 1;
      return { ok: true, status: 200, json: async () => ({ restarting: true }) };
    }
    if (url === '/api/admin/status') {
      statusCall += 1;
      if (statusCall === 1) {
        fakeNow = 500;
        return { ok: true, status: 200, json: async () => ({ startupMode: 'navidrome', serverMode: 'Octo' }) };
      }
      if (statusCall === 2) {
        fakeNow = 2000;
        throw new Error('ECONNREFUSED');
      }
      if (statusCall === 3) {
        fakeNow = 3600;
        return {
          ok: true,
          status: 200,
          json: async () => ({
            startupMode: 'octo',
            serverMode: 'Octo',
            playerUrl: '/player/',
            library: { scanning: true, songs: 0, scanPhase: 'listing', scanListed: 2827 },
          }),
        };
      }
      if (statusCall === 4) {
        fakeNow = 5600;
        return {
          ok: true,
          status: 200,
          json: async () => ({
            startupMode: 'octo',
            serverMode: 'Octo',
            playerUrl: '/player/',
            library: { scanning: true, songs: 1240, scanPhase: 'reading', scanRead: 1240, scanTotal: 2827 },
          }),
        };
      }
      fakeNow = 7600;
      return {
        ok: true,
        status: 200,
        json: async () => ({
          startupMode: 'octo',
          serverMode: 'Octo',
          playerUrl: '/player/',
          library: { scanning: false, songs: 2827, scanRead: 2827, scanTotal: 2827 },
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: () => {},
    now: () => fakeNow,
    restartPollMs: 5,
    restartGraceMs: 1500,
    scanPollMs: 5,
    onRestartAndTrack: async (ev) => {
      hookEvents.push(ev.phase);
      if (ev.phase === 'scanning' && ev.progress?.scanListed === 2827 && !ev.progress?.scanTotal) {
        assert.match(doc.elements.get('mig-done-handoff').innerHTML, /Finding music files \(2,827 found\)\.\.\./);
      }
      if (ev.phase === 'scanning' && ev.progress?.scanRead === 1240) {
        const html = doc.elements.get('mig-done-handoff').innerHTML;
        assert.match(html, /Indexing 1,240 of 2,827 songs\.\.\./);
        assert.match(html, /Open Web Player \(1,240 ready\)/);
      }
    },
  });

  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';
  const importPromise = ctrl.runImport();
  assert.equal(doc.elements.get('mig-run-progress').hidden, false);
  const progressHtml = doc.elements.get('mig-run-progress').innerHTML;
  assert.match(progressHtml, /Taking pre-migration safety backup snapshot/);
  assert.match(progressHtml, /Importing accounts, playlists, favorites &amp; listening history/);
  assert.match(progressHtml, /Saving Octo built-in server mode/);

  releaseImport();
  await importPromise;
  assert.equal(doc.elements.get('mig-run-progress').hidden, true);

  const ctaBeforeRestart = doc.elements.get('mig-done-cta-row').innerHTML;
  assert.match(ctaBeforeRestart, /id="mig-restart-now-btn"/);
  assert.match(ctaBeforeRestart, /btn btn-primary[^>]*id="mig-restart-now-btn"/);
  assert.match(ctaBeforeRestart, /Restart Octo now/);
  assert.doesNotMatch(ctaBeforeRestart, /Open Web Player/);
  assert.match(doc.elements.get('mig-done-summary').textContent, /Restart Octo now to switch over/);
  assert.match(doc.elements.get('mig-done-summary').textContent, /5 to 10 seconds/);

  const finalStatus = await ctrl.startRestartHandoff('navidrome');
  assert.ok(finalStatus);
  assert.equal(restartCalls, 1);
  assert.equal(statusCall, 5);
  assert.deepEqual(hookEvents, ['active', 'scanning', 'scanning', 'ready']);

  const handoffHtml = doc.elements.get('mig-done-handoff').innerHTML;
  assert.match(handoffHtml, /mig-handoff-card is-complete/);
  assert.match(handoffHtml, /2,827 songs ready in Octo!/);
  assert.match(doc.elements.get('mig-done-badges').innerHTML, /Octo mode active/);
  const ctaAfterReady = doc.elements.get('mig-done-cta-row').innerHTML;
  assert.match(ctaAfterReady, /btn btn-primary[^>]*href="\/player\/"[^>]*>Open Web Player<\/a>/);
  assert.doesNotMatch(ctaAfterReady, /mig-restart-now-btn/);

  ctrl.renderReport({
    preSnapshotTaken: true,
    usersCreated: 1,
    usersUpdated: 0,
    annotationsImported: 10,
    playlistsImported: 1,
    smartPlaylistsImported: 0,
    switchedToOctoMode: false,
  });
  const unchangedCta = doc.elements.get('mig-done-cta-row').innerHTML;
  assert.match(unchangedCta, /btn btn-primary[^>]*>Open Web Player<\/a>/);
  assert.doesNotMatch(unchangedCta, /mig-restart-now-btn/);
});

test('Universal Hub Step 4 renders Restart Octo now primary CTA when switchedToOctoMode is true and completes Restart to Scan handoff cleanly', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const hubIds = [
    'move-to-octo-hub',
    'mig-navidrome-card',
    'mig-back-to-hub-btn',
    'umig-error',
    'umig-pill-1',
    'umig-pill-2',
    'umig-pill-3',
    'umig-pill-4',
    'umig-step-1',
    'umig-step-2',
    'umig-step-3',
    'umig-step-4',
    'umig-source-groups',
    'umig-hybrid-strip',
    'umig-hybrid-meta',
    'umig-hybrid-owned-bar',
    'umig-hybrid-stream-bar',
    'umig-reconcile-btn',
    'umig-switch-octo',
    'umig-run-progress',
  ];
  for (const id of hubIds) {
    const el = makeFakeElement(id);
    el.style = {};
    if (id === 'umig-switch-octo') el.checked = true;
    doc.elements.set(id, el);
  }

  let statusCall = 0;
  let fakeNow = 0;
  const api = async (url, init = {}) => {
    if (url === '/api/admin/migration/sources') {
      return {
        ok: true,
        json: async () => ({
          sources: M.DEFAULT_SOURCES,
          detectedPaths: [],
          ownServerMode: false,
          librarySongCount: 0,
          tricklePerHour: 12,
          users: ['brandon'],
        }),
      };
    }
    if (url === '/api/admin/migration/progress') {
      return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0 }, jobs: [] }) };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      return {
        ok: true,
        json: async () => ({
          sessionId: 'sess-plex-1',
          sourceKind: 'plex',
          sourceLabel: 'Plex / Plexamp',
          onboardingMode: 'collector_diff',
          matchSummary: { total: 40, matchedTotal: 40, ambiguous: 0, unmatched: 0, matchPct: 100, elapsedMs: 6 },
          playlists: [{ id: 'p1', name: 'Favorites', trackCount: 40, matchedCount: 40, isSmart: false }],
          annotationsCount: 40,
          playEventsCount: 120,
          radiosCount: 0,
          sourceUsers: [],
          ambiguousSamples: [],
          warnings: [],
          rollbackNotes: [],
          tricklePerHour: 12,
        }),
      };
    }
    if (url === '/api/admin/migration/universal/run') {
      return {
        ok: true,
        json: async () => ({
          jobId: 'job-plex-1',
          sourceKind: 'plex',
          sourceLabel: 'Plex / Plexamp',
          status: 'completed',
          preSnapshotTaken: true,
          targetUsername: 'brandon',
          ownedMatched: 40,
          streamingHybridTracks: 0,
          queuedToAcquire: 0,
          playlistsImported: 1,
          playlistsMerged: 0,
          smartPlaylistsImported: 0,
          annotationsImported: 40,
          pendingFavoritesSaved: 0,
          playEventsImported: 120,
          radiosImported: 0,
          unmatchedCount: 0,
          switchedToOctoMode: true,
          errors: [],
          itemErrors: [],
          notes: [],
        }),
      };
    }
    if (url === '/api/admin/restart' && init.method === 'POST') {
      return { ok: true, json: async () => ({ restarting: true }) };
    }
    if (url === '/api/admin/status') {
      statusCall += 1;
      fakeNow += 2000;
      if (statusCall === 1) {
        return {
          ok: true,
          json: async () => ({
            startupMode: 'octo',
            playerUrl: '/player/',
            library: { scanning: true, songs: 20, scanRead: 20, scanTotal: 40 },
          }),
        };
      }
      return {
        ok: true,
        json: async () => ({
          startupMode: 'octo',
          playerUrl: '/player/',
          library: { scanning: false, songs: 40, scanRead: 40, scanTotal: 40 },
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: () => {},
    now: () => fakeNow,
    restartPollMs: 5,
    restartGraceMs: 0,
    scanPollMs: 5,
  });
  await new Promise((r) => setTimeout(r, 10));

  ctrl.hub.openSourceStep2(M.DEFAULT_SOURCES.find((s) => s.kind === 'plex'));
  await ctrl.hub.runUniversalInspect();
  await ctrl.hub.runUniversalCommit();

  const beforeRestartHtml = doc.elements.get('umig-step-4').innerHTML;
  assert.match(beforeRestartHtml, /id="umig-restart-now-btn"/);
  assert.match(beforeRestartHtml, /Restart Octo now/);
  assert.doesNotMatch(beforeRestartHtml, /Open Web Player/);
  assert.match(beforeRestartHtml, /mig-badge is-next">Restart to switch to Octo</);
  assert.match(beforeRestartHtml, /Imported\. One step left/);
  assert.match(beforeRestartHtml, /mig-done-banner is-next/);
  assert.doesNotMatch(beforeRestartHtml, /Open Web Player/);
  assert.match(beforeRestartHtml, /Restart Octo now to switch over/);

  await ctrl.hub.startRestartHandoff();
  const afterReadyHtml = doc.elements.get('umig-step-4').innerHTML;
  assert.match(afterReadyHtml, /mig-handoff-card is-complete/);
  assert.match(afterReadyHtml, /40 songs ready in Octo!/);
  assert.match(afterReadyHtml, /Octo mode active/);
  assert.match(afterReadyHtml, /btn btn-primary[^>]*href="\/player\/"[^>]*>Open Web Player<\/a>/);
  assert.doesNotMatch(afterReadyHtml, /umig-restart-now-btn/);
});

test('Handoff tracker cleans up polling timers immediately when navigating away from migration pane', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const body = makeFakeElement('body', 'body');
  const migPane = makeFakeElement('mig-pane', 'section');
  migPane.classList.add('active');
  doc.body = body;
  doc.querySelector = (sel) => (sel === 'section[data-pane="migration"]' ? migPane : null);
  for (const id of ['mig-done-cta-row', 'mig-done-handoff', 'mig-done-headline']) {
    doc.elements.set(id, makeFakeElement(id));
  }

  let statusPolls = 0;
  const api = async (url) => {
    if (url === '/api/admin/restart') return { ok: true, json: async () => ({}) };
    if (url === '/api/admin/status') {
      statusPolls += 1;
      return { ok: true, json: async () => ({ startupMode: 'navidrome' }) };
    }
    return { ok: true, json: async () => ({}) };
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: () => {},
    restartPollMs: 15,
    restartGraceMs: 1500,
    scanPollMs: 15,
  });

  const handoffPromise = ctrl.startRestartHandoff('navidrome');
  await new Promise((r) => setTimeout(r, 25));
  migPane.classList.remove('active');
  ctrl.syncFocusMode();
  const result = await handoffPromise;
  const pollsAtCancel = statusPolls;
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(result, null);
  assert.equal(statusPolls, pollsAtCancel);
});

test('Retry check does not falsely declare Octo is live when status still reports startupMode navidrome', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const body = makeFakeElement('body', 'body');
  const migPane = makeFakeElement('mig-pane', 'section');
  migPane.classList.add('active');
  doc.body = body;
  doc.querySelector = (sel) => (sel === 'section[data-pane="migration"]' ? migPane : null);
  for (const id of ['mig-done-cta-row', 'mig-done-handoff', 'mig-done-headline']) {
    doc.elements.set(id, makeFakeElement(id));
  }

  let restartPosts = 0;
  let statusPolls = 0;
  let clock = 0;
  const phases = [];
  const toasts = [];
  const api = async (url) => {
    if (url === '/api/admin/restart') {
      restartPosts += 1;
      return { ok: true, json: async () => ({}) };
    }
    if (url === '/api/admin/status') {
      statusPolls += 1;
      clock += 10;
      return { ok: true, json: async () => ({ startupMode: 'navidrome', serverMode: 'Octo' }) };
    }
    return { ok: true, json: async () => ({}) };
  };

  const ctrl = M.mount({
    document: doc,
    api,
    toast: (msg, kind) => toasts.push({ msg, kind }),
    onRestartAndTrack: ev => phases.push(ev.phase),
    now: () => clock,
    restartPollMs: 5,
    restartGraceMs: 0,
    restartTimeoutMs: 35,
    scanPollMs: 5,
  });

  const result = await ctrl.startRestartHandoff('navidrome', { skipRestartPost: true });
  assert.equal(result, null);
  assert.equal(restartPosts, 0);
  assert.equal(statusPolls, 4);
  assert.equal(phases.includes('active'), false);
  assert.notEqual(doc.elements.get('mig-done-headline').textContent, 'Octo is live');
  assert.match(doc.elements.get('mig-done-handoff').innerHTML, /Still waiting for Octo to restart/);
  assert.match(doc.elements.get('mig-done-handoff').innerHTML, /Timed out/);
  assert.equal(toasts.some(t => t.kind === 'error'), true);
});

test('renderMusicFilesPreflightMarkup renders all 6 statuses, safety callout, multi-library list, read-only badge, and escapes untrusted text', () => {
  const M = loadMigration();
  const iconsSvg = fs.readFileSync(path.join(__dirname, '..', 'icons.svg'), 'utf8');

  assert.equal(M.renderMusicFilesPreflightMarkup(null, {}), '');
  assert.equal(M.renderMusicFilesPreflightMarkup(undefined, {}), '');
  assert.equal(M.renderMusicFilesPreflightMarkup({ status: 'not_applicable' }, {}), '');

  const verifiedHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'verified',
      octoMusicFolder: '/music',
      octoFolderExists: true,
      octoFolderEmpty: false,
      octoFolderReadOnly: true,
      sampledCount: 25,
      foundCount: 25,
      foundViaRemapCount: 0,
      suggestedPrefixFrom: null,
      suggestedPrefixTo: null,
      libraries: [{ name: 'Main Music', sourcePath: '/music', sampled: 25, found: 25, status: 'verified' }],
      summary: 'All 25 sampled tracks exist in /music.',
      guidance: ['Your mount is read-only, so Octo can scan and play files but will not write downloads there.'],
      doNotDeleteSourceWarning: false,
    },
    { sourceName: 'Navidrome', isServer: true, recheckBtnId: 'mig-files-recheck-btn' },
  );
  assert.match(verifiedHtml, /mig-files-card is-verified/);
  assert.match(verifiedHtml, /#i-check-circle/);
  assert.match(verifiedHtml, /Music files verified in place/);
  assert.match(verifiedHtml, /25 \/ 25 verified/);
  assert.match(verifiedHtml, /<code>\/music<\/code>/);
  assert.match(verifiedHtml, /Read-only mount/);
  assert.match(verifiedHtml, /id="mig-files-recheck-btn"/);
  assert.doesNotMatch(verifiedHtml, /mig-files-safety-note/);
  assert.doesNotMatch(verifiedHtml, /mig-files-libs/);
  assert.match(verifiedHtml, /<details class="mig-files-guide">\s*<summary>Storage notes<\/summary>/);

  const remapHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'remap_suggested',
      octoMusicFolder: '/music',
      octoFolderExists: true,
      octoFolderEmpty: false,
      octoFolderReadOnly: false,
      sampledCount: 25,
      foundCount: 25,
      foundViaRemapCount: 25,
      suggestedPrefixFrom: '/data/media/music',
      suggestedPrefixTo: '',
      libraries: [{ name: 'Music', sourcePath: '/data/media/music', sampled: 25, found: 25, status: 'remap_suggested' }],
      summary: 'Found all 25 sampled tracks after remapping /data/media/music to /music.',
      guidance: ['Apply the suggested path mapping to bind tracks immediately.'],
      doNotDeleteSourceWarning: false,
    },
    {
      sourceName: 'Plex / Plexamp',
      isServer: true,
      recheckBtnId: 'umig-files-recheck-btn',
      applyRemapBtnId: 'umig-files-apply-remap-btn',
    },
  );
  assert.match(remapHtml, /mig-files-card is-remap/);
  assert.match(remapHtml, /#i-folder/);
  assert.match(remapHtml, /Music files found under a different folder path/);
  assert.match(remapHtml, /25 \/ 25 matched via remap/);
  assert.match(remapHtml, /<code>\/data\/media\/music<\/code>\s*->\s*<code>\/music<\/code>/);
  assert.match(remapHtml, /id="umig-files-apply-remap-btn"/);
  assert.match(remapHtml, /data-prefix-from="\/data\/media\/music"/);
  assert.match(remapHtml, /data-prefix-to=""/);
  assert.match(remapHtml, /Apply path mapping &amp; re-check/);
  assert.doesNotMatch(remapHtml, /Read-only mount/);

  const partialHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'partial',
      octoMusicFolder: '/music',
      octoFolderExists: true,
      octoFolderEmpty: false,
      octoFolderReadOnly: false,
      sampledCount: 25,
      foundCount: 12,
      foundViaRemapCount: 0,
      suggestedPrefixFrom: null,
      suggestedPrefixTo: null,
      libraries: [
        { name: 'FLAC Archive', sourcePath: '/music/flac', sampled: 12, found: 12, status: 'verified' },
        { name: 'Soundtracks', sourcePath: '/mnt/ost', sampled: 13, found: 0, status: 'not_visible' },
      ],
      summary: '12 of 25 sampled tracks are visible to Octo.',
      guidance: ['Mount /mnt/ost inside Octo and click Re-check folder.'],
      doNotDeleteSourceWarning: true,
    },
    { sourceName: 'Jellyfin', isServer: true, recheckBtnId: 'umig-files-recheck-btn' },
  );
  assert.match(partialHtml, /mig-files-card is-warn/);
  assert.match(partialHtml, /#i-warning/);
  assert.match(partialHtml, /Some music libraries are not visible to Octo yet/);
  assert.match(partialHtml, /12 \/ 25 found/);
  assert.match(partialHtml, /mig-files-safety-note/);
  assert.match(partialHtml, /<strong>Do not delete your old server or container yet\.<\/strong>/);
  assert.match(partialHtml, /mig-files-libs/);
  assert.match(partialHtml, /FLAC Archive/);
  assert.match(partialHtml, /<code>\/music\/flac<\/code>|mig-files-lib-path">\/music\/flac<\/code>/);
  assert.match(partialHtml, /12 \/ 12 verified/);
  assert.match(partialHtml, /Soundtracks/);
  assert.match(partialHtml, /0 \/ 13 not visible/);
  assert.match(partialHtml, /<details class="mig-files-guide">\s*<summary>How to make your music files visible to Octo<\/summary>/);

  const notVisibleHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'not_visible',
      octoMusicFolder: '/music',
      octoFolderExists: true,
      octoFolderEmpty: true,
      octoFolderReadOnly: false,
      sampledCount: 25,
      foundCount: 0,
      foundViaRemapCount: 0,
      suggestedPrefixFrom: null,
      suggestedPrefixTo: null,
      libraries: [{ name: 'Music <script>x</script>', sourcePath: '/srv/audio', sampled: 25, found: 0, status: 'not_visible' }],
      summary: 'Octo checked /music but found 0 of 25 sampled tracks. <img onerror=alert(1)>',
      guidance: ['Bind-mount your music volume to /music.'],
      doNotDeleteSourceWarning: true,
    },
    { sourceName: 'Navidrome', isServer: true, recheckBtnId: 'mig-files-recheck-btn' },
  );
  assert.match(notVisibleHtml, /mig-files-card is-alert is-danger/);
  assert.match(notVisibleHtml, /Octo cannot see your music files yet/);
  assert.match(notVisibleHtml, /0 \/ 25 found/);
  assert.match(notVisibleHtml, /mig-files-safety-note/);
  assert.match(notVisibleHtml, /mig-files-libs/);
  assert.match(notVisibleHtml, /<details class="mig-files-guide" open>/);
  assert.doesNotMatch(notVisibleHtml, /<script>x<\/script>/);
  assert.doesNotMatch(notVisibleHtml, /<img onerror=alert\(1\)>/);

  const missingHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'folder_missing',
      octoMusicFolder: '/music',
      octoFolderExists: false,
      octoFolderEmpty: true,
      octoFolderReadOnly: false,
      sampledCount: 0,
      foundCount: 0,
      foundViaRemapCount: 0,
      suggestedPrefixFrom: null,
      suggestedPrefixTo: null,
      libraries: [],
      summary: 'The configured music folder /music does not exist inside the container.',
      guidance: ['Add a /music volume mount in docker-compose.yml.'],
      doNotDeleteSourceWarning: false,
    },
    { sourceName: 'Navidrome', isServer: true, recheckBtnId: 'mig-files-recheck-btn' },
  );
  assert.match(missingHtml, /mig-files-card is-alert"/);
  assert.doesNotMatch(missingHtml, /is-danger/);
  assert.match(missingHtml, /Octo&#39;s music folder is not mounted/);
  assert.doesNotMatch(missingHtml, /mig-files-counter/);
  assert.doesNotMatch(missingHtml, /mig-files-safety-note/);
  assert.match(missingHtml, /<details class="mig-files-guide" open>/);

  for (const sym of ['i-check-circle', 'i-folder', 'i-warning']) {
    assert.match(iconsSvg, new RegExp(`id="${sym}"`), `missing icon symbol ${sym}`);
  }
  const migCss = fs.readFileSync(path.join(__dirname, '..', 'migration.css'), 'utf8');
  assert.doesNotMatch(migrationSrc, /[\u2013\u2014]/);
  assert.doesNotMatch(migCss, /[\u2013\u2014]/);
});

test('Navidrome preview renders musicFiles preflight card, badges, and Re-check folder triggers /api/admin/migration/inspect', async () => {
  const M = loadMigration();
  const kpiIdx = indexHtml.indexOf('id="mig-review-kpis"');
  const filesIdx = indexHtml.indexOf('id="mig-review-files"');
  const warnIdx = indexHtml.indexOf('id="mig-review-warn"');
  assert.ok(kpiIdx > 0 && filesIdx > kpiIdx && warnIdx > filesIdx, 'mig-review-files sits between mig-review-kpis and mig-review-warn');

  const doc = makeFakeDoc();
  doc.elements.set('mig-review-files', makeFakeElement('mig-review-files'));
  doc.elements.set('mig-files-recheck-btn', makeFakeElement('mig-files-recheck-btn', 'button'));

  const toasts = [];
  let inspectCalls = 0;
  let releaseSecondInspect = null;
  const basePreview = {
    dbPath: '/navidrome/navidrome.db',
    schemaVersion: 20250601000000,
    counts: {
      users: 2, libraries: 1, userLibraryGrants: 2, songs: 500, albums: 40,
      annotations: 80, playlists: 3, smartPlaylists: 1, playQueues: 0,
      bookmarks: 0, shares: 0, internetRadios: 0, playerCaps: 0,
      listenBrainzTokens: 0, lastFmSessions: 0,
    },
    customPasswordKeyRequired: false,
    passwordKeyVerified: true,
    needsLastFmKeys: false,
    warnings: [],
    rollbackNotes: ['Octo never writes to navidrome.db.'],
  };

  const api = async (url) => {
    assert.equal(url, '/api/admin/migration/inspect');
    inspectCalls += 1;
    if (inspectCalls === 1) {
      return {
        ok: true,
        json: async () => ({
          ...basePreview,
          musicFiles: {
            status: 'not_visible',
            octoMusicFolder: '/music',
            octoFolderExists: true,
            octoFolderEmpty: true,
            octoFolderReadOnly: false,
            sampledCount: 25,
            foundCount: 0,
            foundViaRemapCount: 0,
            suggestedPrefixFrom: null,
            suggestedPrefixTo: null,
            libraries: [{ name: 'Music', sourcePath: '/music', sampled: 25, found: 0, status: 'not_visible' }],
            summary: 'Octo cannot find any of the 25 sampled songs in /music.',
            guidance: ['Mount your Navidrome music folder into Octo at /music.'],
            doNotDeleteSourceWarning: true,
          },
        }),
      };
    }
    await new Promise((resolve) => { releaseSecondInspect = resolve; });
    return {
      ok: true,
      json: async () => ({
        ...basePreview,
        musicFiles: {
          status: 'verified',
          octoMusicFolder: '/music',
          octoFolderExists: true,
          octoFolderEmpty: false,
          octoFolderReadOnly: false,
          sampledCount: 25,
          foundCount: 25,
          foundViaRemapCount: 0,
          suggestedPrefixFrom: null,
          suggestedPrefixTo: null,
          libraries: [{ name: 'Music', sourcePath: '/music', sampled: 25, found: 25, status: 'verified' }],
          summary: 'All 25 sampled songs are visible in /music.',
          guidance: [],
          doNotDeleteSourceWarning: false,
        },
      }),
    };
  };

  const ctrl = M.mount({ document: doc, api, toast: (m, t) => toasts.push({ m, t }) });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';

  await ctrl.runInspect();
  assert.equal(inspectCalls, 1);
  assert.equal(doc.elements.get('mig-review-files').hidden, false);
  assert.match(doc.elements.get('mig-review-files').innerHTML, /mig-files-card is-alert is-danger/);
  assert.match(doc.elements.get('mig-review-files').innerHTML, /id="mig-files-recheck-btn"/);
  assert.match(doc.elements.get('mig-review-badges').innerHTML, /Music folder check/);

  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '#mig-files-recheck-btn' ? {} : null) },
  });
  assert.equal(doc.elements.get('mig-files-recheck-btn').disabled, true);

  releaseSecondInspect();
  await new Promise((r) => setTimeout(r, 15));

  assert.equal(inspectCalls, 2);
  assert.equal(doc.elements.get('mig-files-recheck-btn').disabled, false);
  assert.match(doc.elements.get('mig-review-files').innerHTML, /mig-files-card is-verified/);
  assert.match(doc.elements.get('mig-review-badges').innerHTML, /Sample files found/);
  assert.match(doc.elements.get('mig-review-badges').innerHTML, /navidrome\.db schema /);
  assert.equal(toasts.length, 1);
  assert.match(toasts[0].m, /Music files verified in place/);

  ctrl.renderPreview({ ...basePreview, musicFiles: { status: 'not_applicable' } });
  assert.equal(doc.elements.get('mig-review-files').hidden, true);
  assert.equal(doc.elements.get('mig-review-files').innerHTML, '');
});

test('Universal Hub preview wires Apply path mapping & re-check, Re-check folder, pre-scan own-server reassurance, and prefix reset', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of [
    'move-to-octo-hub', 'mig-navidrome-card', 'mig-back-to-hub-btn', 'umig-error',
    'umig-pill-1', 'umig-pill-2', 'umig-pill-3', 'umig-pill-4',
    'umig-step-1', 'umig-step-2', 'umig-step-3', 'umig-step-4',
    'umig-source-groups', 'umig-hybrid-strip', 'umig-hybrid-meta',
    'umig-hybrid-owned-bar', 'umig-hybrid-stream-bar', 'umig-reconcile-btn',
    'umig-files-recheck-btn', 'umig-files-apply-remap-btn', 'umig-run-btn',
  ]) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }

  const inspectBodies = [];
  const toasts = [];
  const api = async (url, init = {}) => {
    if (url === '/api/admin/migration/sources') {
      return {
        ok: true,
        json: async () => ({
          sources: M.DEFAULT_SOURCES,
          detectedPaths: [],
          ownServerMode: false,
          librarySongCount: 0,
          tricklePerHour: 12,
          users: ['brandon'],
        }),
      };
    }
    if (url === '/api/admin/migration/progress') {
      return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0 }, jobs: [] }) };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      const body = JSON.parse(init.body);
      inspectBodies.push(body);
      if (body.pathPrefixFrom === '/data/plex-music' && body.pathPrefixTo === '') {
        return {
          ok: true,
          json: async () => ({
            sessionId: 'sess-plex-verified',
            sourceKind: 'plex',
            sourceLabel: 'Plex / Plexamp',
            onboardingMode: 'collector_diff',
            librarySongCount: 0,
            matchSummary: { total: 40, matchedTotal: 0, ambiguous: 0, unmatched: 40, matchPct: 0, elapsedMs: 6 },
            playlists: [{ id: 'p1', name: 'Favorites', trackCount: 40, matchedCount: 0, isSmart: false }],
            annotationsCount: 40,
            playEventsCount: 120,
            radiosCount: 0,
            sourceUsers: [],
            ambiguousSamples: [],
            warnings: [],
            rollbackNotes: [],
            tricklePerHour: 12,
            musicFiles: {
              status: 'verified',
              octoMusicFolder: '/music',
              octoFolderExists: true,
              octoFolderEmpty: false,
              octoFolderReadOnly: false,
              sampledCount: 25,
              foundCount: 25,
              foundViaRemapCount: 0,
              suggestedPrefixFrom: null,
              suggestedPrefixTo: null,
              libraries: [{ name: 'Music', sourcePath: '/data/plex-music', sampled: 25, found: 25, status: 'verified' }],
              summary: 'All 25 sampled tracks verified in /music.',
              guidance: [],
              doNotDeleteSourceWarning: false,
            },
          }),
        };
      }
      return {
        ok: true,
        json: async () => ({
          sessionId: 'sess-plex-remap',
          sourceKind: 'plex',
          sourceLabel: 'Plex / Plexamp',
          onboardingMode: 'collector_diff',
          librarySongCount: 0,
          matchSummary: { total: 40, matchedTotal: 0, ambiguous: 0, unmatched: 40, matchPct: 0, elapsedMs: 6 },
          playlists: [{ id: 'p1', name: 'Favorites', trackCount: 40, matchedCount: 0, isSmart: false }],
          annotationsCount: 40,
          playEventsCount: 120,
          radiosCount: 0,
          sourceUsers: [],
          ambiguousSamples: [],
          warnings: [],
          rollbackNotes: [],
          tricklePerHour: 12,
          musicFiles: {
            status: 'remap_suggested',
            octoMusicFolder: '/music',
            octoFolderExists: true,
            octoFolderEmpty: false,
            octoFolderReadOnly: false,
            sampledCount: 25,
            foundCount: 25,
            foundViaRemapCount: 25,
            suggestedPrefixFrom: '/data/plex-music',
            suggestedPrefixTo: '',
            libraries: [{ name: 'Music', sourcePath: '/data/plex-music', sampled: 25, found: 25, status: 'remap_suggested' }],
            summary: 'Plex paths start with /data/plex-music, which maps cleanly to /music in Octo.',
            guidance: ['Click Apply path mapping & re-check to verify tracks in place.'],
            doNotDeleteSourceWarning: false,
          },
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({ document: doc, api, toast: (m, t) => toasts.push({ m, t }) });
  await new Promise((r) => setTimeout(r, 10));

  ctrl.hub.openSourceStep2(M.DEFAULT_SOURCES.find((s) => s.kind === 'plex'));
  await ctrl.hub.runUniversalInspect();

  assert.equal(inspectBodies.length, 1);
  assert.equal('pathPrefixFrom' in inspectBodies[0], false);
  const remapStep3Html = doc.elements.get('umig-step-3').innerHTML;
  const barIdx = remapStep3Html.indexOf('mig-hybrid-bar-card');
  const cardIdx = remapStep3Html.indexOf('mig-files-card is-remap');
  const kpiIdx = remapStep3Html.indexOf('mig-kpi-grid');
  assert.ok(barIdx > 0 && cardIdx > barIdx && kpiIdx > cardIdx, 'music files card sits after hybrid bar card and before KPIs');
  assert.match(remapStep3Html, /25 \/ 25 matched via remap/);
  assert.match(remapStep3Html, /<code>\/data\/plex-music<\/code>\s*->\s*<code>\/music<\/code>/);
  assert.match(remapStep3Html, /id="umig-files-apply-remap-btn"/);
  assert.match(remapStep3Html, /data-prefix-from="\/data\/plex-music"/);
  assert.match(remapStep3Html, /data-prefix-to=""/);

  const fakeRemapBtn = makeFakeElement('umig-files-apply-remap-btn', 'button');
  fakeRemapBtn.setAttribute('data-prefix-from', '/data/plex-music');
  fakeRemapBtn.setAttribute('data-prefix-to', '');
  doc.elements.get('move-to-octo-hub').dispatch('click', {
    target: { closest: (sel) => (sel === '#umig-files-apply-remap-btn' ? fakeRemapBtn : null) },
  });
  await new Promise((r) => setTimeout(r, 15));

  assert.equal(inspectBodies.length, 2);
  assert.equal(inspectBodies[1].pathPrefixFrom, '/data/plex-music');
  assert.equal(inspectBodies[1].pathPrefixTo, '');
  assert.equal(ctrl.hub.getHubState().pathPrefixFrom, '/data/plex-music');
  assert.equal(ctrl.hub.getHubState().pathPrefixTo, '');
  assert.equal(ctrl.hub.getHubState().acquireMissing, false);

  const verifiedStep3Html = doc.elements.get('umig-step-3').innerHTML;
  assert.match(verifiedStep3Html, /mig-files-card is-verified/);
  assert.match(verifiedStep3Html, /Files verified on disk/);
  assert.match(verifiedStep3Html, /bind automatically as soon as Octo finishes its first scan after restart/);
  assert.doesNotMatch(verifiedStep3Html, /0% owned/);
  assert.doesNotMatch(verifiedStep3Html, /streaming \/ missing/);
  assert.equal(toasts.length, 1);
  assert.match(toasts[0].m, /Music files verified in place/);

  doc.elements.get('move-to-octo-hub').dispatch('click', {
    target: { closest: (sel) => (sel === '#umig-files-recheck-btn' ? {} : null) },
  });
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(inspectBodies.length, 3);
  assert.equal(inspectBodies[2].pathPrefixFrom, '/data/plex-music');
  assert.equal(inspectBodies[2].pathPrefixTo, '');

  doc.elements.get('move-to-octo-hub').dispatch('click', {
    target: { closest: (sel) => (sel === '#umig-change-input' ? {} : null) },
  });
  assert.equal(ctrl.hub.getHubState().pathPrefixFrom, '');
  assert.equal(ctrl.hub.getHubState().pathPrefixTo, '');
});

test('Navidrome remap_suggested renders matched via remap, sends pathPrefixFrom/To on inspect and run, and resets on file change or new dbPath', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  doc.elements.set('mig-review-files', makeFakeElement('mig-review-files'));
  doc.elements.set('mig-files-recheck-btn', makeFakeElement('mig-files-recheck-btn', 'button'));
  doc.elements.set('mig-files-apply-remap-btn', makeFakeElement('mig-files-apply-remap-btn', 'button'));

  const inspectBodies = [];
  const runBodies = [];
  const toasts = [];
  let releaseRemapInspect = null;
  const basePreview = {
    dbPath: '/navidrome/navidrome.db',
    schemaVersion: 20250601000000,
    counts: {
      users: 2, libraries: 1, userLibraryGrants: 2, songs: 500, albums: 40,
      annotations: 80, playlists: 3, smartPlaylists: 1, playQueues: 0,
      bookmarks: 0, shares: 0, internetRadios: 0, playerCaps: 0,
      listenBrainzTokens: 0, lastFmSessions: 0,
    },
    customPasswordKeyRequired: false,
    passwordKeyVerified: true,
    needsLastFmKeys: false,
    warnings: [],
    rollbackNotes: ['Octo never writes to navidrome.db.'],
  };

  const api = async (url, init = {}) => {
    const body = JSON.parse(init.body);
    if (url === '/api/admin/migration/inspect') {
      inspectBodies.push(body);
      if (body.pathPrefixFrom === '/data/media/music' && body.pathPrefixTo === '') {
        await new Promise((resolve) => { releaseRemapInspect = resolve; });
        return {
          ok: true,
          json: async () => ({
            ...basePreview,
            dbPath: body.dbPath,
            musicFiles: {
              status: 'verified',
              octoMusicFolder: '/music',
              octoFolderExists: true,
              octoFolderEmpty: false,
              octoFolderReadOnly: false,
              sampledCount: 25,
              foundCount: 25,
              foundViaRemapCount: 0,
              suggestedPrefixFrom: null,
              suggestedPrefixTo: null,
              libraries: [{ name: 'Music', sourcePath: '/data/media/music', sampled: 25, found: 25, status: 'verified' }],
              summary: 'All 25 sampled tracks verified in /music.',
              guidance: [],
              doNotDeleteSourceWarning: false,
            },
          }),
        };
      }
      return {
        ok: true,
        json: async () => ({
          ...basePreview,
          dbPath: body.dbPath,
          musicFiles: {
            status: 'remap_suggested',
            octoMusicFolder: '/music',
            octoFolderExists: true,
            octoFolderEmpty: false,
            octoFolderReadOnly: false,
            sampledCount: 25,
            foundCount: 25,
            foundViaRemapCount: 25,
            suggestedPrefixFrom: '/data/media/music',
            suggestedPrefixTo: '',
            libraries: [{ name: 'Music', sourcePath: '/data/media/music', sampled: 25, found: 25, status: 'remap_suggested' }],
            summary: 'Found all 25 sampled tracks under /data/media/music.',
            guidance: ['Click Apply path mapping & re-check to verify tracks in place.'],
            doNotDeleteSourceWarning: false,
          },
        }),
      };
    }
    if (url === '/api/admin/migration/run') {
      runBodies.push(body);
      return {
        ok: true,
        json: async () => ({
          dbPath: body.dbPath,
          schemaVersion: 20250601000000,
          preSnapshotTaken: true,
          librariesImported: 1,
          usersCreated: 2,
          usersUpdated: 0,
          aliasesRecorded: 500,
          annotationsImported: 80,
          playlistsImported: 3,
          smartPlaylistsImported: 1,
          playQueuesImported: 0,
          bookmarksImported: 0,
          sharesImported: 0,
          internetRadiosImported: 0,
          playerCapsImported: 0,
          lastFmSessionsImported: 0,
          listenBrainzTokensImported: 0,
          usersNeedingPasswordReset: [],
          lastFmUsersToRelink: [],
          switchedToOctoMode: true,
          rollbackNotes: [],
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };

  const ctrl = M.mount({ document: doc, api, toast: (m, t) => toasts.push({ m, t }) });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';

  await ctrl.runInspect();
  assert.equal(inspectBodies.length, 1);
  assert.equal('pathPrefixFrom' in inspectBodies[0], false);
  const remapHtml = doc.elements.get('mig-review-files').innerHTML;
  assert.match(remapHtml, /mig-files-card is-remap/);
  assert.match(remapHtml, /25 \/ 25 matched via remap/);
  assert.match(remapHtml, /<code>\/data\/media\/music<\/code>\s*->\s*<code>\/music<\/code>/);
  assert.match(remapHtml, /id="mig-files-apply-remap-btn"/);
  assert.match(remapHtml, /data-prefix-from="\/data\/media\/music"/);
  assert.match(remapHtml, /data-prefix-to=""/);

  const remapBtn = doc.elements.get('mig-files-apply-remap-btn');
  remapBtn.setAttribute('data-prefix-from', '/data/media/music');
  remapBtn.setAttribute('data-prefix-to', '');
  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '#mig-files-apply-remap-btn' ? remapBtn : null) },
  });
  assert.equal(remapBtn.disabled, true);
  assert.equal(ctrl.getState().pathPrefixFrom, '/data/media/music');
  assert.equal(ctrl.getState().pathPrefixTo, '');

  releaseRemapInspect();
  await new Promise((r) => setTimeout(r, 15));

  assert.equal(remapBtn.disabled, false);
  assert.equal(inspectBodies.length, 2);
  assert.equal(inspectBodies[1].pathPrefixFrom, '/data/media/music');
  assert.equal(inspectBodies[1].pathPrefixTo, '');
  assert.match(doc.elements.get('mig-review-files').innerHTML, /mig-files-card is-verified/);
  assert.match(toasts[0].m, /Music files verified in place/);

  await ctrl.runImport();
  assert.equal(runBodies.length, 1);
  assert.equal(runBodies[0].pathPrefixFrom, '/data/media/music');
  assert.equal(runBodies[0].pathPrefixTo, '');

  doc.elements.get('mig-db-path').value = '/other/navidrome.db';
  await ctrl.runInspect();
  assert.equal(inspectBodies.length, 3);
  assert.equal('pathPrefixFrom' in inspectBodies[2], false);
  assert.equal(ctrl.getState().pathPrefixFrom, '');
  assert.equal(ctrl.getState().pathPrefixTo, '');

  remapBtn.setAttribute('data-prefix-from', '/data/media/music');
  remapBtn.setAttribute('data-prefix-to', '');
  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '#mig-files-apply-remap-btn' ? remapBtn : null) },
  });
  releaseRemapInspect();
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(ctrl.getState().pathPrefixFrom, '/data/media/music');

  doc.elements.get('mig-change-file-btn').dispatch('click');
  assert.equal(ctrl.getState().pathPrefixFrom, '');
  assert.equal(ctrl.getState().pathPrefixTo, '');
});

test('renderMusicFilesPreflightMarkup renders multi-library folder_missing without 0 / 0 and remap_suggested via remap badge', () => {
  const M = loadMigration();
  const multiMissingHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'folder_missing',
      octoMusicFolder: '/music',
      octoFolderExists: false,
      octoFolderEmpty: true,
      octoFolderReadOnly: false,
      sampledCount: 0,
      foundCount: 0,
      foundViaRemapCount: 0,
      suggestedPrefixFrom: null,
      suggestedPrefixTo: null,
      libraries: [
        { name: 'FLAC Archive', sourcePath: '/srv/flac', sampled: 0, found: 0, status: 'folder_missing' },
        { name: 'Soundtracks', sourcePath: '/srv/ost', sampled: 0, found: 0, status: 'folder_missing' },
      ],
      summary: 'Octo music folder /music does not exist.',
      guidance: ['Mount your music folder at /music.'],
      doNotDeleteSourceWarning: true,
    },
    { sourceName: 'Navidrome', isServer: true, recheckBtnId: 'mig-files-recheck-btn' },
  );
  assert.match(multiMissingHtml, /mig-files-libs/);
  assert.match(multiMissingHtml, /<span class="mig-badge bad mig-files-lib-badge">folder missing<\/span>/);
  assert.doesNotMatch(multiMissingHtml, /0 \/ 0/);
  assert.doesNotMatch(multiMissingHtml, /not visible/);

  const multiRemapHtml = M.renderMusicFilesPreflightMarkup(
    {
      status: 'remap_suggested',
      octoMusicFolder: '/music',
      octoFolderExists: true,
      octoFolderEmpty: false,
      octoFolderReadOnly: false,
      sampledCount: 25,
      foundCount: 25,
      foundViaRemapCount: 25,
      suggestedPrefixFrom: '/data/media',
      suggestedPrefixTo: '',
      libraries: [
        { name: 'Main Music', sourcePath: '/data/media/main', sampled: 15, found: 15, status: 'remap_suggested' },
        { name: 'Vinyl Rips', sourcePath: '/data/media/vinyl', sampled: 10, found: 10, status: 'remap_suggested' },
      ],
      summary: 'Found all 25 sampled tracks after remapping /data/media.',
      guidance: ['Apply path mapping.'],
      doNotDeleteSourceWarning: false,
    },
    { sourceName: 'Navidrome', isServer: true, recheckBtnId: 'mig-files-recheck-btn', applyRemapBtnId: 'mig-files-apply-remap-btn' },
  );
  assert.match(multiRemapHtml, /25 \/ 25 matched via remap/);
  assert.match(multiRemapHtml, /<span class="mig-badge info mig-files-lib-badge">15 \/ 15 via remap<\/span>/);
  assert.match(multiRemapHtml, /<span class="mig-badge info mig-files-lib-badge">10 \/ 10 via remap<\/span>/);
});

test('Manual reconcile button toast surfaces aliasesBound alone, both upgraded and aliasesBound, upgraded alone, and up to date', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of [
    'move-to-octo-hub', 'mig-navidrome-card', 'mig-back-to-hub-btn', 'umig-error',
    'umig-pill-1', 'umig-pill-2', 'umig-pill-3', 'umig-pill-4',
    'umig-step-1', 'umig-step-2', 'umig-step-3', 'umig-step-4',
    'umig-source-groups', 'umig-hybrid-strip', 'umig-hybrid-meta',
    'umig-hybrid-owned-bar', 'umig-hybrid-stream-bar', 'umig-reconcile-btn',
  ]) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }

  const responses = [
    {
      upgraded: 0,
      aliasesBound: 14,
      annotationsRekeyed: 8,
      playlistsRekeyed: 3,
      hybrid: { ownedCount: 0, streamingCount: 0, totalTracked: 0, pendingFavorites: 0 },
    },
    {
      upgraded: 3,
      aliasesBound: 5,
      annotationsRekeyed: 2,
      playlistsRekeyed: 1,
      hybrid: { ownedCount: 3, streamingCount: 2, totalTracked: 5, pendingFavorites: 0 },
    },
    {
      upgraded: 1,
      aliasesBound: 0,
      annotationsRekeyed: 0,
      playlistsRekeyed: 0,
      hybrid: { ownedCount: 4, streamingCount: 1, totalTracked: 5, pendingFavorites: 0 },
    },
    {
      upgraded: 0,
      aliasesBound: 0,
      annotationsRekeyed: 0,
      playlistsRekeyed: 0,
      hybrid: { ownedCount: 4, streamingCount: 1, totalTracked: 5, pendingFavorites: 0 },
    },
  ];
  let idx = 0;
  const toasts = [];
  const api = async (url) => {
    if (url === '/api/admin/migration/sources') {
      return { ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users: ['brandon'] }) };
    }
    if (url === '/api/admin/migration/progress') {
      return { ok: true, json: async () => ({ hybrid: { ownedCount: 0, streamingCount: 0, totalTracked: 0, pendingFavorites: 0 }, jobs: [] }) };
    }
    if (url === '/api/admin/migration/reconcile') {
      const payload = responses[idx];
      idx += 1;
      return { ok: true, json: async () => payload };
    }
    throw new Error(`unexpected url ${url}`);
  };

  M.mount({ document: doc, api, toast: (m, opts) => toasts.push({ m, opts }) });
  await new Promise((r) => setTimeout(r, 10));

  const btn = doc.elements.get('umig-reconcile-btn');
  for (let i = 0; i < responses.length; i += 1) {
    btn.dispatch('click');
    await new Promise((r) => setTimeout(r, 10));
  }

  assert.equal(toasts.length, 4);
  assert.match(toasts[0].m, /Bound 14 migrated library items to local files\./);
  assert.doesNotMatch(toasts[0].m, /already up to date/);
  assert.match(toasts[1].m, /Upgraded 3 streaming tracks to owned local files and bound 5 migrated library items\./);
  assert.match(toasts[2].m, /Upgraded 1 streaming track to owned local files\./);
  assert.equal(toasts[3].m, 'Checked library: all landed files are already up to date.');
});

test('a switched import says one step is left, offers no player, and hands Restart to the Library scan page', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of ['mig-run-progress', 'mig-done-banner', 'mig-done-headline', 'mig-done-cta-row', 'mig-done-handoff']) {
    doc.elements.set(id, makeFakeElement(id));
  }
  const calls = [];
  const switches = [];
  const api = async (url, init = {}) => {
    calls.push(`${init.method || 'GET'} ${url}`);
    if (url === '/api/admin/migration/run') {
      return { ok: true, status: 200, json: async () => ({ preSnapshotTaken: true, usersCreated: 1, annotationsImported: 1395, playlistsImported: 3, switchedToOctoMode: true }) };
    }
    return { ok: true, status: 200, json: async () => ({}) };
  };
  const ctrl = M.mount({ document: doc, api, toast: () => {}, onSwitchRequested: (ev) => switches.push(ev) });
  doc.elements.get('mig-db-path').value = '/navidrome-data/navidrome.db';
  await ctrl.runImport();

  const cta = doc.elements.get('mig-done-cta-row').innerHTML;
  assert.equal(doc.elements.get('mig-done-headline').textContent, 'Imported. One step left');
  assert.ok(doc.elements.get('mig-done-banner').classList.contains('is-next'));
  assert.match(cta, /class="mig-next-track"/);
  assert.match(cta, /class="is-next" aria-current="step"><span class="mig-next-num">2<\/span><span>Restart<\/span>/);
  assert.match(cta, /btn btn-primary mig-next-cta" id="mig-restart-now-btn"/);
  assert.equal((cta.match(/btn-primary/g) || []).length, 1);
  assert.doesNotMatch(cta, /Open Web Player/);
  assert.match(doc.elements.get('mig-done-badges').innerHTML, /Restart to switch to Octo/);

  doc.elements.get('navidrome-migration-section').dispatch('click', {
    target: { closest: (sel) => (sel === '#mig-restart-now-btn' ? {} : null) },
  });
  assert.equal(JSON.stringify(switches), '[{"flow":"navidrome"}]');
  assert.ok(!calls.some((c) => c.includes('/api/admin/restart')), 'the page itself never restarts Octo');

  ctrl.markSwitched();
  assert.equal(doc.elements.get('mig-done-headline').textContent, 'Octo is live');
  assert.ok(!doc.elements.get('mig-done-banner').classList.contains('is-next'));
  assert.match(doc.elements.get('mig-done-cta-row').innerHTML, /Open Web Player/);
  assert.doesNotMatch(doc.elements.get('mig-done-cta-row').innerHTML, /mig-restart-now-btn/);
  assert.equal(doc.elements.get('mig-done-handoff').hidden, true);
});

const PASSWORD_OUTCOMES = [
  { username: 'golden', status: 'carried', underOctoMinimum: false, octoAccountExists: false, replacesOctoPassword: false },
  {
    username: 'alex',
    status: 'notCarried',
    reason: 'Navidrome locks its passwords with its own key (PasswordEncryptionKey, or ND_PASSWORDENCRYPTIONKEY), and none was entered.',
    underOctoMinimum: false,
    octoAccountExists: false,
    replacesOctoPassword: false,
  },
  { username: 'sam', status: 'carried', underOctoMinimum: false, octoAccountExists: true, replacesOctoPassword: true },
  { username: 'shorty', status: 'carried', underOctoMinimum: true, octoAccountExists: false, replacesOctoPassword: false },
];

test('password outcomes name each person who needs a password and say everyone else keeps theirs', () => {
  const M = loadMigration();
  const html = M.renderPasswordOutcomesMarkup(PASSWORD_OUTCOMES);
  assert.match(html, /Octo can&#39;t carry the Navidrome password for alex\. Set one for them here before switching, so nobody is locked out\./);
  assert.match(html, /Everyone else keeps their Navidrome password and signs in to Octo with the same name and password they use now\./);
  assert.match(html, /<label class="mig-label" for="mig-pw-set-1">Set a password for alex<\/label>/);
  assert.match(html, /id="mig-pw-set-1" type="password" autocomplete="new-password"/);
  assert.match(html, /PasswordEncryptionKey, or ND_PASSWORDENCRYPTIONKEY/);
  assert.match(html, /sam already has an Octo password\. The move changes it to their Navidrome password/);
  assert.match(html, /id="mig-pw-keep-2"/);
  assert.match(html, /Keep their Octo password instead/);
  assert.match(html, /shorter than the 8 characters Octo asks for new passwords: shorty\./);
  assert.doesNotMatch(html, /mig-pw-set-0|mig-pw-set-3/, 'people whose password carries get no field');
  assert.doesNotMatch(html, /—|Subsonic|favourite/);

  const allCarried = M.renderPasswordOutcomesMarkup([PASSWORD_OUTCOMES[0]]);
  assert.match(allCarried, /Everyone keeps their Navidrome password: they sign in to Octo with the same name and password they use now\./);
  assert.doesNotMatch(allCarried, /mig-pw-list/);
  assert.equal(M.renderPasswordOutcomesMarkup(undefined), '');
});

test('Navidrome review refuses to import while a username is one Octo cannot use, and names them', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  const runs = [];
  const api = async (url, init) => {
    if (url === '/api/admin/migration/run') {
      runs.push(JSON.parse(init.body));
      return { ok: true, status: 200, json: async () => ({}) };
    }
    return {
      ok: true,
      status: 200,
      json: async () => ({
        dbPath: '/navidrome/navidrome.db',
        schemaVersion: 20261127164354,
        counts: { users: 2 },
        passwordOutcomes: [PASSWORD_OUTCOMES[0]],
        unusableUsernames: [
          { username: 'sam@home.lan', reason: 'Username may only contain letters, numbers, periods, underscores, and hyphens.' },
        ],
        warnings: ['Octo can\'t make an account named "sam@home.lan": Username may only contain letters, numbers, periods, underscores, and hyphens.'],
        rollbackNotes: [],
      }),
    };
  };
  const ctrl = M.mount({ document: doc, api, toast: () => {} });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';
  await ctrl.runInspect();
  assert.match(doc.elements.get('mig-review-warn-list').innerHTML, /sam@home\.lan/);
  assert.equal(await ctrl.runImport(), null);
  assert.equal(runs.length, 0);
  assert.match(doc.elements.get('mig-error').textContent, /Octo can't make an account for "sam@home\.lan"\. Rename them on Navidrome's Users page/);
});

test('findPasswordGaps blocks a switch that would lock someone out and checks new password length', () => {
  const M = loadMigration();
  assert.deepEqual([...M.findPasswordGaps(PASSWORD_OUTCOMES, {}, true).missing], ['alex']);
  assert.deepEqual([...M.findPasswordGaps(PASSWORD_OUTCOMES, {}, false).missing], []);
  assert.deepEqual([...M.findPasswordGaps(PASSWORD_OUTCOMES, { alex: 'picked-for-alex' }, true).missing], []);
  assert.deepEqual([...M.findPasswordGaps(PASSWORD_OUTCOMES, { alex: 'short' }, true).tooShort], ['alex']);
  assert.deepEqual([...M.findPasswordGaps(undefined, {}, true).missing], []);
});

test('Navidrome review sets a password for each person who needs one before the switch runs', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of ['mig-review-passwords', 'mig-pw-set-1', 'mig-pw-keep-2']) {
    doc.elements.set(id, makeFakeElement(id));
  }
  const runs = [];
  const api = async (url, init) => {
    const body = JSON.parse(init.body);
    if (url === '/api/admin/migration/inspect') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          dbPath: '/navidrome/navidrome.db',
          schemaVersion: 20261127164354,
          supported: true,
          counts: { users: 4, libraries: 1, userLibraryGrants: 4 },
          customPasswordKeyRequired: true,
          passwordKeyVerified: false,
          usersNeedingPasswordReset: ['alex'],
          passwordOutcomes: PASSWORD_OUTCOMES,
          needsLastFmKeys: false,
          warnings: [],
          rollbackNotes: [],
        }),
      };
    }
    if (url === '/api/admin/migration/run') {
      runs.push(body);
      return {
        ok: true,
        status: 200,
        json: async () => ({
          dbPath: '/navidrome/navidrome.db',
          preSnapshotTaken: true,
          usersCreated: 3,
          usersUpdated: 1,
          usersNeedingPasswordReset: [],
          passwordOutcomes: [
            PASSWORD_OUTCOMES[0],
            { ...PASSWORD_OUTCOMES[1], status: 'setHere', reason: undefined },
            { ...PASSWORD_OUTCOMES[2], status: 'keepsOctoPassword', replacesOctoPassword: false },
            PASSWORD_OUTCOMES[3],
          ],
          lastFmUsersToRelink: [],
          switchedToOctoMode: true,
          rollbackNotes: [],
        }),
      };
    }
    throw new Error(`unexpected url ${url}`);
  };
  const ctrl = M.mount({ document: doc, api, toast: () => {} });
  doc.elements.get('mig-db-path').value = '/navidrome/navidrome.db';
  await ctrl.runInspect();

  const slot = doc.elements.get('mig-review-passwords');
  assert.equal(slot.hidden, false);
  assert.match(slot.innerHTML, /Set a password for alex/);

  assert.equal(await ctrl.runImport(), null);
  assert.equal(runs.length, 0, 'the switch never runs while alex would be locked out');
  assert.match(doc.elements.get('mig-error').textContent, /Set a password for alex before switching/);
  assert.match(doc.elements.get('mig-error').textContent, /turn off the switch below/);

  doc.elements.get('mig-pw-set-1').value = 'short';
  assert.equal(await ctrl.runImport(), null);
  assert.equal(runs.length, 0);
  assert.match(doc.elements.get('mig-error').textContent, /at least 8 characters\. Check the one for alex\./);

  doc.elements.get('mig-pw-set-1').value = 'picked-for-alex';
  doc.elements.get('mig-pw-keep-2').checked = true;
  await ctrl.runInspect();
  assert.equal(doc.elements.get('mig-pw-set-1').value, 'picked-for-alex', 'a re-check keeps what was typed');

  const report = await ctrl.runImport();
  assert.ok(report);
  assert.equal(runs.length, 1);
  assert.deepEqual({ ...runs[0].passwords }, { alex: 'picked-for-alex' });
  assert.deepEqual([...runs[0].keepOctoPasswords], ['sam']);
  assert.equal(runs[0].switchToOctoMode, true);
  assert.match(doc.elements.get('mig-done-notes-list').innerHTML, /Tell alex the new password you set/);

  doc.elements.get('mig-switch-mode').checked = false;
  doc.elements.get('mig-pw-set-1').value = '';
  doc.elements.get('mig-pw-keep-2').checked = false;
  await ctrl.runInspect();
  assert.ok(await ctrl.runImport(), 'an import without the switch may leave alex for later');
  assert.equal(runs[1].switchToOctoMode, false);
  assert.equal(runs[1].passwords, undefined);
});

test('the done page says what stays in Octo, who is not an admin and what does not come across', () => {
  const M = loadMigration();
  assert.deepEqual([...M.reportFollowUps({})], []);
  const notes = [...M.reportFollowUps({
    playlistsKept: ['Gym', 'Tea'],
    adminsToCheck: ['mara'],
    notCarried: ["Octo couldn't read 1 of 18 playlists in this database, so they don't come across."],
  })];
  assert.deepEqual(notes, [
    '2 playlists were changed or deleted in Octo since the last import, so they stay as they are in Octo: Gym, Tea.',
    'mara is an admin in Navidrome but not in Octo. Change that on the Users page if you want it.',
    "Octo couldn't read 1 of 18 playlists in this database, so they don't come across.",
  ]);
  assert.match(
    M.reportFollowUps({ playlistsKept: ['Gym'] })[0],
    /^1 playlist was changed or deleted in Octo since the last import, so it stays as it is in Octo: Gym\.$/
  );
});

test('songs without a match are counted, named, escaped and offered as a list', () => {
  const M = loadMigration();
  assert.equal(M.renderUnmatchedMarkup(undefined), '');
  assert.equal(M.renderUnmatchedMarkup({ songCount: 0, songs: [] }), '');
  const markup = M.renderUnmatchedMarkup({
    songCount: 52,
    wantedCount: 3,
    missingThereCount: 11,
    songs: [
      { artist: 'Harbor Ghosts', title: '<b>Deleted</b> Later', path: 'Harbor Ghosts/04.mp3', wanted: true },
      { artist: '', title: '', path: 'loose.mp3' },
    ],
  });
  assert.match(markup, /52 Navidrome songs have no match in Octo/);
  assert.match(markup, /Navidrome had lost the files of 11 of them too\./);
  assert.match(markup, /3 are starred, rated, played or in a playlist\./);
  assert.match(markup, /Harbor Ghosts - &lt;b&gt;Deleted&lt;\/b&gt; Later/);
  assert.match(markup, /50 more in the list you can download\./);
  assert.match(markup, /href="\/api\/admin\/migration\/unmatched\.csv"/);
  assert.match(
    M.renderUnmatchedMarkup({ songCount: 1, missingThereCount: 1, wantedCount: 1, songs: [] }),
    /1 Navidrome song has no match in Octo[\s\S]*Navidrome had lost its file too\./
  );
});

const PEOPLE = [
  { name: 'Anna', playlists: 3, favorites: 12, played: 240, targetUsername: 'anna' },
  { name: 'Ben <b>', playlists: 1, favorites: 1, played: 1, targetUsername: null },
  { name: 'Cleo', playlists: 0, favorites: 0, played: 0, targetUsername: null },
];

test('the person picker gives each person a row, their own account first, and the rest a choice', () => {
  const M = loadMigration();
  const accounts = ['owner', 'anna'];
  const choices = { ...M.defaultPeopleChoices(PEOPLE, accounts, 'owner') };
  assert.deepEqual(choices, { Anna: 'anna', 'Ben <b>': 'owner', Cleo: '' });
  assert.deepEqual({ ...M.defaultPeopleChoices(PEOPLE, ['anna'], 'anna') }, { Anna: 'anna', 'Ben <b>': '', Cleo: '' });
  const markup = M.renderPeoplePickerMarkup({ people: PEOPLE, accounts, choices, sourceName: 'Plex', iconId: 'b-mig-plex' });
  assert.equal(markup.match(/data-umig-person="/g).length, 3);
  assert.equal(markup.match(/Don't bring over/g).length, 3);
  assert.match(markup, /Who gets whose music/);
  assert.match(markup, /3 playlists, 12 favorites, 240 songs played/);
  assert.match(markup, /1 playlist, 1 favorite, 1 song played/);
  assert.match(markup, /Ben &lt;b&gt;/);
  assert.match(markup, /2 of 3 people come over\. Cleo stays only in Plex\./);
});

test('the person picker says when nobody is chosen and when two people share an account', () => {
  const M = loadMigration();
  const nobody = M.peopleChoiceNote(PEOPLE, {}, 'Plex');
  assert.equal(nobody.warn, true);
  assert.match(nobody.text, /Pick an Octo account for at least one person/);
  const shared = M.peopleChoiceNote(PEOPLE, { Anna: 'anna', 'Ben <b>': 'anna', Cleo: 'owner' }, 'Plex');
  assert.equal(shared.warn, false);
  assert.equal(shared.text, 'All 3 people come over. Anna and Ben <b> both go to anna, so their music joins there.');
});

test('the person picker says where to add an account while more people stay than accounts are free', () => {
  const M = loadMigration();
  const hint = (accounts, choices) =>
    M.renderPeoplePickerMarkup({ people: PEOPLE, accounts, choices, sourceName: 'Plex', iconId: 'i' }).match(/id="umig-people-more"( hidden)?/)[1] === undefined;
  assert.equal(hint(['anna'], { Anna: 'anna' }), true);
  assert.equal(hint(['anna', 'ben', 'cleo'], { Anna: 'anna' }), false);
  assert.equal(hint(['anna'], { Anna: 'anna', 'Ben <b>': 'anna', Cleo: 'anna' }), false);
});

test('an account added on the Users page joins the person picker, and earlier choices stay', async () => {
  const M = loadMigration();
  const doc = makeFakeDoc();
  for (const id of ['move-to-octo-hub', 'umig-step-1', 'umig-step-2', 'umig-step-3', 'umig-step-4', 'umig-source-groups', 'umig-people']) {
    const el = makeFakeElement(id);
    el.style = {};
    doc.elements.set(id, el);
  }
  let users = ['anna', 'owner'];
  const api = async (url) => {
    if (url === '/api/admin/migration/sources') {
      return { ok: true, json: async () => ({ sources: M.DEFAULT_SOURCES, detectedPaths: [], users }) };
    }
    if (url === '/api/admin/migration/universal/inspect') {
      return { ok: true, json: async () => ({ sessionId: 's', sourceLabel: 'Plex', matchSummary: { total: 1, matchedTotal: 1 }, playlists: [], sourceUsers: [], warnings: [], people: PEOPLE }) };
    }
    return { ok: true, json: async () => ({}) };
  };
  const ctrl = M.mount({ document: doc, api, toast: () => {} });
  await new Promise((r) => setTimeout(r, 10));
  ctrl.hub.openSourceStep2(M.DEFAULT_SOURCES.find((s) => s.kind === 'plex'));
  await ctrl.hub.runUniversalInspect();
  const before = { ...ctrl.hub.getHubState().peopleChoices };
  assert.equal(before.Anna, 'anna');
  assert.equal(before.Cleo, '');

  users = ['anna', 'owner', 'cleo'];
  await ctrl.hub.refresh();
  assert.match(doc.elements.get('umig-people').outerHTML, /<option value="cleo" selected>/);
  assert.deepEqual({ ...ctrl.hub.getHubState().peopleChoices }, { ...before, Cleo: 'cleo' });
});

test('the result says what else came across', () => {
  const M = loadMigration();
  assert.equal(M.alsoCameAcross({}), '');
  assert.equal(
    M.alsoCameAcross({ bookmarksImported: 1, playQueuesImported: 2, songsDated: 120, albumsDated: 1 }),
    'Also came across: 1 bookmark, 2 play queues and the dates you added 120 songs and 1 album.'
  );
});
