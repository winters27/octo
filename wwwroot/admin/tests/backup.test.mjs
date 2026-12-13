// Backup & restore pane (backup.js, backup.css, index.html, admin.js):
// renderers, passphrase validation, download filename parsing, mounted flows,
// 403 re-authentication retry, and XSS escaping.
//
//   node --test octo/wwwroot/admin/tests/backup.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../backup.js');
const css = read('../backup.css');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const B = sandbox.window.OctoBackup;

test('passphrase validation enforces minimum length and matching confirmation', () => {
  assert.equal(B.validatePassphrasePair('', '').ok, false);
  assert.equal(B.validatePassphrasePair('short', 'short').ok, false);
  assert.match(B.validatePassphrasePair('1234567', '1234567').message, /1 more character/);
  assert.equal(B.validatePassphrasePair('correct-horse', '').ok, false);
  assert.equal(B.validatePassphrasePair('correct-horse', 'wrong-horse').ok, false);
  assert.equal(B.validatePassphrasePair('correct-horse', 'correct-horse').ok, true);
});

test('download filename parser handles quoted, unquoted, missing, and path-traversal headers', () => {
  assert.equal(
    B.parseDownloadFilename('attachment; filename="octo-backup-2026-12-06-180000.octobkp"'),
    'octo-backup-2026-12-06-180000.octobkp'
  );
  assert.equal(
    B.parseDownloadFilename('attachment; filename=octo-backup.octobkp'),
    'octo-backup.octobkp'
  );
  assert.equal(B.parseDownloadFilename('attachment; filename="../evil.octobkp"'), 'octo-backup.octobkp');
  assert.equal(B.parseDownloadFilename(null), 'octo-backup.octobkp');
});

test('banners render restored, rolled back, staged, and error states with escaping', () => {
  const html = B.renderBanners({
    lastRestoreResult: {
      ok: true,
      appliedUtc: '2026-12-06T18:00:00Z',
      beforeRestoreDir: 'before-restore-<bad>',
      restoredDatabases: 2,
      restoredFiles: 1,
      envOverriddenKeys: ['Library:Path'],
    },
    stagedRestore: {
      stagedUtc: '2026-12-06T19:00:00Z',
      backupCreatedUtc: '2026-12-05T12:00:00Z',
      octoVersion: '2026.12.06',
      databaseCount: 1,
      fileCount: 3,
      totalBytes: 4096,
    },
    lastError: 'Disk full on <mount>',
  });
  assert.match(html, /Backup restored/);
  assert.match(html, /2 databases and 1 file/);
  assert.match(html, /before-restore-&lt;bad&gt;/);
  assert.doesNotMatch(html, /before-restore-<bad>/);
  assert.match(html, /Library:Path/);
  assert.match(html, /Restore staged for next restart/);
  assert.match(html, /data-backup-action="restart-to-apply"/);
  assert.match(html, /data-backup-action="cancel-staged"/);
  assert.match(html, /Disk full on &lt;mount&gt;/);

  const rollbackHtml = B.renderBanners({
    lastRestoreResult: { ok: false, appliedUtc: '2026-12-06T18:00:00Z', error: 'Swap failed' },
  });
  assert.match(rollbackHtml, /Restore rolled back/);
  assert.match(rollbackHtml, /Swap failed/);
});

test('sidebar badge and global banner reflect staged restore and failures', () => {
  assert.equal(B.badgeText({ snapshots: [] }), '');
  assert.equal(B.badgeText({ stagedRestore: { databaseCount: 1 } }), '1');
  assert.equal(B.badgeText({ lastRestoreResult: { ok: false } }), '!');
  assert.equal(B.badgeText({ lastError: 'boom' }), '!');
  assert.match(B.renderGlobalBanner({ stagedRestore: { databaseCount: 1 } }), /backup restore is staged/i);
  assert.match(
    B.renderGlobalBanner({ lastRestoreResult: { ok: true, restoredDatabases: 1, restoredFiles: 2 } }),
    /Backup restored/
  );
  assert.equal(B.renderGlobalBanner({ snapshots: [] }), '');
});

test('preview renders facts, env-var warning, collapsible items, and escapes paths', () => {
  const html = B.renderPreview({
    formatVersion: 1,
    octoVersion: '2026.12.06',
    createdUtc: '2026-12-06T10:00:00Z',
    databaseCount: 1,
    fileCount: 2,
    totalBytes: 1536 * 1024,
    hasFamilyKey: true,
    databases: [{ name: 'library', filename: 'library.db', sizeBytes: 1024 * 1024, schemaVersion: 1 }],
    files: ['settings.json', 'octo-playlists/<b>.json'],
    currentEnvOverriddenKeys: ['Server:Port'],
  }, { hasStaged: true });

  assert.match(html, /Verified backup/);
  assert.match(html, /1\.50 MB/);
  assert.match(html, /Included/);
  assert.match(html, /Server:Port/);
  assert.match(html, /octo-playlists\/&lt;b&gt;\.json/);
  assert.doesNotMatch(html, /<b>/);
  assert.match(html, /Replace staged restore/);
});

test('a backup from an older Octo says what it left out, and a new one does not', () => {
  const preview = { formatVersion: 1, octoVersion: '2026.12.13', files: ['settings.json'], databases: [] };
  assert.match(B.renderPreview({ ...preview, olderAndPartial: true }), /left out imported lists.*stay as they are/);
  assert.doesNotMatch(B.renderPreview({ ...preview, olderAndPartial: false }), /older Octo/);
});

test('the page says what a backup holds, what it leaves out, and that snapshots are databases only', () => {
  const pane = indexHtml.slice(indexHtml.indexOf('<section data-pane="backup">'), indexHtml.indexOf('<section data-pane="crashes">'));
  assert.doesNotMatch(pane, /Everything Octo owns/);
  assert.match(pane, /imported lists and the songs still waiting to download/);
  assert.match(pane, /Not in the backup[\s\S]*Your music files[\s\S]*Navidrome's own data[\s\S]*Transition profiles/);
  assert.match(pane, /Snapshots hold the databases only/);
  assert.doesNotMatch(pane, /before any database/);
});

test('snapshots renderer shows empty hint and snapshot rows with reason labels', () => {
  assert.match(B.renderSnapshots({ snapshots: [] }), /No snapshots saved yet/);
  const html = B.renderSnapshots({
    snapshots: [
      { id: '2026-12-06-180000', createdUtc: '2026-12-06T18:00:00Z', reason: 'post-migration', databaseCount: 1, totalBytes: 2048 },
      { id: '2026-12-05-180000', createdUtc: '2026-12-05T18:00:00Z', reason: 'manual', databaseCount: 0, totalBytes: 0 },
    ],
  });
  assert.match(html, /After update/);
  assert.match(html, /Manual/);
  assert.match(html, /2\.00 KB/);
  assert.match(html, /0 databases \(empty\)/);
});

function makeEl(extra = {}) {
  const listeners = {};
  const classes = new Set();
  return {
    value: '',
    type: 'text',
    hidden: false,
    disabled: false,
    innerHTML: '',
    textContent: '',
    className: '',
    dataset: {},
    options: [],
    classList: {
      add: c => classes.add(c),
      remove: c => classes.delete(c),
      has: c => classes.has(c),
    },
    attributes: {},
    setAttribute(k, v) { this.attributes[k] = v; },
    addEventListener(kind, fn) { (listeners[kind] ||= []).push(fn); },
    insertBefore(opt) { this.options.push(opt); },
    ownerDocument: {
      createElement: () => ({ value: '', textContent: '' }),
    },
    fire(kind, event = {}) {
      for (const fn of listeners[kind] || []) fn(event);
    },
    ...extra,
  };
}

function createFakePage() {
  const byId = {
    'backup-banners': makeEl({ hidden: true }),
    'backup-global-banner': makeEl({ hidden: true }),
    'backup-snapshots-list': makeEl(),
    'backup-snapshot-now': makeEl(),
    'backup-snapshot-msg': makeEl({ hidden: true }),
    'backup-dl-pass': makeEl({ type: 'password' }),
    'backup-dl-confirm': makeEl({ type: 'password' }),
    'backup-dl-pass-toggle': makeEl(),
    'backup-dl-confirm-toggle': makeEl(),
    'backup-dl-hint': makeEl(),
    'backup-dl-submit': makeEl({ disabled: true }),
    'backup-dl-msg': makeEl({ hidden: true }),
    'backup-download-form': makeEl(),
    'backup-file-zone': makeEl(),
    'backup-file-input': makeEl(),
    'backup-file-name': makeEl(),
    'backup-file-sub': makeEl(),
    'backup-file-clear': makeEl({ hidden: true }),
    'backup-restore-pass': makeEl({ type: 'password' }),
    'backup-restore-pass-toggle': makeEl(),
    'backup-restore-inspect': makeEl({ disabled: true }),
    'backup-restore-msg': makeEl({ hidden: true }),
    'backup-restore-preview': makeEl({ hidden: true }),
    'backup-restore-form': makeEl(),
    'backup-refresh': makeEl(),
    'f-backup-snapshot-interval': makeEl({ options: [{ value: '24' }] }),
    'f-backup-keep-snapshots': makeEl({ options: [{ value: '7' }] }),
  };
  const badge = makeEl();
  const pane = makeEl();
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: sel => {
      if (sel === '[data-backup-badge]') return badge;
      if (sel === 'section[data-pane="backup"]') return pane;
      return null;
    },
  };
  return { byId, badge, pane, document };
}

class FakeFormData {
  constructor() { this.entries = []; }
  append(k, v, name) { this.entries.push([k, v, name]); }
}

test('mounted controller retries download after 403 reauth_required and clears passphrases', async () => {
  const page = createFakePage();
  const calls = [];
  const saved = [];
  let reauthCalls = 0;

  const ctrl = B.mount({
    document: page.document,
    FormData: FakeFormData,
    saveBlob: (blob, filename) => saved.push({ blob, filename }),
    reauthenticate: async () => { reauthCalls += 1; return true; },
    api: async (url, options) => {
      calls.push({ url, options });
      if (calls.length === 1) {
        const body = { code: 'reauth_required', error: 'Sign in again.' };
        return {
          ok: false,
          status: 403,
          clone: () => ({ json: async () => body }),
          json: async () => body,
        };
      }
      return {
        ok: true,
        status: 200,
        headers: { get: name => (name === 'Content-Disposition' ? 'attachment; filename="octo-backup-2026.octobkp"' : null) },
        blob: async () => ({ size: 12345 }),
      };
    },
  });

  page.byId['backup-dl-pass'].value = 'my-secret-pass';
  page.byId['backup-dl-confirm'].value = 'my-secret-pass';
  await ctrl.handleDownload({ preventDefault() {} });

  assert.equal(reauthCalls, 1);
  assert.equal(calls.length, 2);
  assert.equal(saved.length, 1);
  assert.equal(saved[0].filename, 'octo-backup-2026.octobkp');
  assert.equal(page.byId['backup-dl-pass'].value, '');
  assert.equal(page.byId['backup-dl-confirm'].value, '');
  assert.match(page.byId['backup-dl-msg'].textContent, /Downloaded octo-backup-2026\.octobkp/);
});

test('mounted controller inspects, stages, cancels, dismisses, and takes snapshots', async () => {
  const page = createFakePage();
  const routes = [];
  let confirmCalls = 0;

  let currentStatus = {
    snapshotEnabled: true,
    snapshotIntervalHours: 48,
    keepSnapshots: 14,
    busy: false,
    snapshots: [],
    stagedRestore: null,
    lastRestoreResult: { ok: true, appliedUtc: '2026-12-06T12:00:00Z', restoredDatabases: 1, restoredFiles: 2 },
    lastError: null,
  };

  const ctrl = B.mount({
    document: page.document,
    FormData: FakeFormData,
    saveBlob() {},
    confirm: async () => { confirmCalls += 1; return true; },
    api: async (url, options = {}) => {
      routes.push(`${options.method || 'GET'} ${url}`);
      if (url === '/api/admin/backup/status') {
        return { ok: true, status: 200, json: async () => currentStatus };
      }
      if (url === '/api/admin/backup/restore/preview') {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            formatVersion: 1,
            octoVersion: '2026.12.06',
            createdUtc: '2026-12-06T09:00:00Z',
            databaseCount: 1,
            fileCount: 1,
            totalBytes: 5000,
            hasFamilyKey: false,
            databases: [{ name: 'library', filename: 'library.db', sizeBytes: 4000, schemaVersion: 1 }],
            files: ['settings.json'],
            currentEnvOverriddenKeys: [],
          }),
        };
      }
      if (url === '/api/admin/backup/restore/stage') {
        currentStatus = {
          ...currentStatus,
          stagedRestore: {
            stagedUtc: '2026-12-06T13:00:00Z',
            backupCreatedUtc: '2026-12-06T09:00:00Z',
            octoVersion: '2026.12.06',
            databaseCount: 1,
            fileCount: 1,
            totalBytes: 5000,
          },
        };
        return { ok: true, status: 200, json: async () => ({ staged: currentStatus.stagedRestore }) };
      }
      if (url === '/api/admin/backup/restore/cancel') {
        currentStatus = { ...currentStatus, stagedRestore: null };
        return { ok: true, status: 200, json: async () => ({ cancelled: true }) };
      }
      if (url === '/api/admin/backup/dismiss-notice') {
        currentStatus = { ...currentStatus, lastRestoreResult: null };
        return { ok: true, status: 200, json: async () => ({ dismissed: true }) };
      }
      if (url === '/api/admin/backup/snapshot') {
        return { ok: true, status: 200, json: async () => ({ snapshot: { id: '2026-12-06-140000', totalBytes: 2048 } }) };
      }
      assert.fail(`unexpected route ${url}`);
    },
  });

  await ctrl.refresh();
  assert.ok(page.byId['f-backup-snapshot-interval'].options.some(o => o.value === '48'));
  assert.ok(page.byId['f-backup-keep-snapshots'].options.some(o => o.value === '14'));

  ctrl.setFile({ name: 'test.octobkp', size: 1024 });
  page.byId['backup-restore-pass'].value = 'secret-passphrase';
  await ctrl.handleInspect({ preventDefault() {} });
  assert.equal(page.byId['backup-restore-preview'].hidden, false);
  assert.match(page.byId['backup-restore-preview'].innerHTML, /Verified backup/);

  await ctrl.handleStage();
  assert.equal(confirmCalls, 0);
  assert.equal(page.byId['backup-restore-pass'].value, '');
  assert.equal(page.badge.textContent, '1');
  assert.equal(page.byId['backup-global-banner'].hidden, false);

  page.pane.classList.add('active');
  page.pane.classList.contains = c => page.pane.classList.has(c);
  ctrl.syncGlobalBanner();
  assert.equal(page.byId['backup-global-banner'].hidden, true);
  page.pane.classList.remove('active');
  ctrl.syncGlobalBanner();
  assert.equal(page.byId['backup-global-banner'].hidden, false);

  await ctrl.handleCancelStaged();
  assert.equal(page.badge.textContent, '');

  await ctrl.handleDismissNotice();
  assert.equal(page.byId['backup-banners'].hidden, true);

  await ctrl.handleTakeSnapshot();
  assert.match(page.byId['backup-snapshot-msg'].textContent, /2026-12-06-140000/);
  assert.ok(routes.includes('POST /api/admin/backup/snapshot'));
});

test('admin HTML, CSS, and admin.js wire the Backup & restore tab cleanly', () => {
  assert.match(indexHtml, /href="\/admin\/backup\.css"/);
  assert.match(indexHtml, /src="\/admin\/backup\.js"/);
  assert.match(indexHtml, /data-tab="backup"/);
  assert.match(indexHtml, /data-pane="backup"/);
  assert.match(indexHtml, /form data-section="backup"/);
  assert.match(indexHtml, /name="Backup\.SnapshotEnabled"/);
  assert.match(indexHtml, /name="Backup\.SnapshotIntervalHours"/);
  assert.match(indexHtml, /name="Backup\.KeepSnapshots"/);
  assert.match(adminJs, /name === 'backup' && typeof loadBackup === 'function'/);
  assert.match(adminJs, /form\.dataset\.section === 'backup'/);
  assert.match(css, /\.backup-banner/);
  assert.match(css, /\.backup-preview/);
});
