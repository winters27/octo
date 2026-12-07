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
  const sandbox = { window: {}, globalThis: {} };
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
    switchToOctoMode: false,
  });
  assert.equal(full.passwordKey, 'custom-key');
  assert.equal(full.adminUsername, 'alice');
  assert.equal(full.lastFmApiKey, 'lfm-k');
  assert.equal(full.lastFmSecret, 'lfm-s');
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
  assert.match(reportKpis[1].sub, /1,350 legacy ID aliases/);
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
  assert.match(indexHtml, /id="mig-step-inspect"/);
  assert.match(indexHtml, /id="mig-step-review"/);
  assert.match(indexHtml, /id="mig-step-done"/);
});
