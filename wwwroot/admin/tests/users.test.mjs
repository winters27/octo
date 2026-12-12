// Users & API keys management page (users.js, users.css, index.html, admin.js):
// renderers, last-admin protection, password validation, API key lifecycle, and XSS escaping.
//
//   node --test octo/wwwroot/admin/tests/users.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../users.js');
const css = read('../users.css');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const U = sandbox.window.OctoUsers;

const adminUser = {
  id: 'u_admin1',
  username: 'brandon',
  displayName: 'Brandon Winters',
  email: 'brandon@example.com',
  isAdmin: true,
  disabled: false,
  apiKeyCount: 2,
  lastLoginUtc: '2026-12-06T18:00:00Z',
  roles: { ...U.DEFAULT_ROLES },
};

const listenerUser = {
  id: 'u_list1',
  username: 'alex',
  displayName: '',
  email: '',
  isAdmin: false,
  disabled: false,
  apiKeyCount: 1,
  lastLoginUtc: null,
  roles: { ...U.DEFAULT_ROLES, downloadRole: false },
};

const disabledAdmin = {
  ...adminUser,
  id: 'u_admin2',
  username: 'oldadmin',
  disabled: true,
  apiKeyCount: 0,
};

test('password validation and initials behave cleanly', () => {
  assert.equal(U.validatePasswordPair('short', 'short').ok, false);
  assert.equal(U.validatePasswordPair('validpass', 'mismatch').ok, false);
  assert.equal(U.validatePasswordPair('validpass', 'validpass').ok, true);
  assert.equal(U.initials(adminUser), 'BW');
  assert.equal(U.initials(listenerUser), 'AL');
});

test('last-active-admin detection ignores disabled admins', () => {
  const list = [adminUser, listenerUser, disabledAdmin];
  assert.equal(U.countActiveAdmins(list), 1);
  assert.equal(U.isLastActiveAdmin(adminUser, list), true);
  assert.equal(U.isLastActiveAdmin(listenerUser, list), false);
  assert.equal(U.isLastActiveAdmin(disabledAdmin, list), false);
  assert.equal(U.isLastActiveAdmin(adminUser, [adminUser, { ...disabledAdmin, disabled: false }]), false);
});

test('mode banner adapts to navidrome mode, empty octo mode, and active octo mode', () => {
  const nav = U.renderModeBanner({ serverMode: 'navidrome', users: [] });
  assert.match(nav.html, /Navidrome mode/);
  assert.equal(nav.warn, false);

  const emptyOcto = U.renderModeBanner({ serverMode: 'octo', users: [] });
  assert.match(emptyOcto.html, /No owner account yet/);
  assert.equal(emptyOcto.warn, true);

  const activeOcto = U.renderModeBanner({ serverMode: 'octo', users: [adminUser] });
  assert.equal(activeOcto.html, '');
});

test('stats and users list render accurately, lock last-admin delete, and escape untrusted text', () => {
  const statsHtml = U.renderStats([adminUser, listenerUser, disabledAdmin]);
  assert.match(statsHtml, />3</);
  assert.match(statsHtml, />1</);

  const listHtml = U.renderUsersList([
    { ...adminUser, displayName: 'Brandon <script>' },
    listenerUser,
  ]);
  assert.match(listHtml, /Brandon &lt;script&gt;/);
  assert.doesNotMatch(listHtml, /<script>/);
  assert.match(listHtml, /data-users-action="delete" data-user-id="u_admin1" disabled/);
  assert.match(listHtml, /Cannot delete the last active administrator/);
  assert.doesNotMatch(listHtml, /data-users-action="delete" data-user-id="u_list1" disabled/);

  assert.match(U.renderUsersList([]), /No Octo accounts yet/);
});

test('api keys list renders active and revoked keys with escaping', () => {
  assert.match(U.renderApiKeysList([]), /No API keys created/);
  const html = U.renderApiKeysList([
    { id: 'k1', label: 'Phone <1>', keyPrefix: 'octo_1234', createdUtc: '2026-12-06T10:00:00Z', lastUsedUtc: null, revokedUtc: null },
    { id: 'k2', label: 'Old key', keyPrefix: 'octo_9999', createdUtc: '2026-12-01T10:00:00Z', lastUsedUtc: null, revokedUtc: '2026-12-05T10:00:00Z' },
  ]);
  assert.match(html, /Phone &lt;1&gt;/);
  assert.match(html, /data-key-revoke="k1"/);
  assert.match(html, /Revoked/);
});

function makeEl(extra = {}) {
  const listeners = {};
  return {
    value: '',
    checked: false,
    type: 'text',
    hidden: false,
    disabled: false,
    innerHTML: '',
    textContent: '',
    className: '',
    dataset: {},
    attributes: {},
    setAttribute(k, v) { this.attributes[k] = v; },
    addEventListener(kind, fn) { (listeners[kind] ||= []).push(fn); },
    querySelector() { return null; },
    ...extra,
  };
}

function createFakePage() {
  const ids = [
    'users-mode-banner', 'users-stats', 'users-list-root', 'users-add-btn', 'users-refresh',
    'user-editor-modal', 'ue-form', 'ue-title', 'ue-username', 'ue-display-name', 'ue-email',
    'ue-pass', 'ue-pass-confirm', 'ue-pass-toggle', 'ue-pass-confirm-toggle', 'ue-pass-section',
    'ue-pass-hint', 'ue-is-admin', 'ue-admin-note', 'ue-disabled-row', 'ue-disabled', 'ue-error',
    'ue-cancel', 'ue-submit', 'ue-max-bitrate',
    'ue-role-stream', 'ue-role-download', 'ue-role-playlist', 'ue-role-share', 'ue-role-scrobble',
    'ue-role-cover', 'ue-role-jukebox', 'ue-role-podcast', 'ue-role-upload', 'ue-role-comment',
    'user-password-modal', 'up-form', 'up-title', 'up-pass', 'up-confirm', 'up-pass-toggle',
    'up-confirm-toggle', 'up-hint', 'up-error', 'up-cancel', 'up-submit',
    'user-keys-modal', 'uk-title', 'uk-form', 'uk-label', 'uk-error', 'uk-reveal', 'uk-list', 'uk-close',
  ];
  const byId = Object.fromEntries(ids.map(id => [id, makeEl()]));
  const app = { inert: false };
  const pane = makeEl();
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: sel => {
      if (sel === '.app') return app;
      if (sel === 'section[data-pane="users"]') return pane;
      return null;
    },
  };
  return { byId, app, pane, document };
}

test('mounted controller handles create, last-admin edit lock, password reset, delete, and API keys', async () => {
  const page = createFakePage();
  const calls = [];
  let users = [adminUser, listenerUser];
  let keys = [];

  const ctrl = U.mount({
    document: page.document,
    confirm: async () => true,
    api: async (url, options = {}) => {
      const method = options.method || 'GET';
      calls.push(`${method} ${url}`);
      if (method === 'GET' && url === '/api/admin/accounts') {
        return { ok: true, status: 200, json: async () => ({ serverMode: 'octo', needsBootstrap: false, users }) };
      }
      if (method === 'POST' && url === '/api/admin/accounts') {
        const body = JSON.parse(options.body);
        const created = { ...listenerUser, id: 'u_new', username: body.username, isAdmin: body.isAdmin };
        users = [...users, created];
        return { ok: true, status: 200, json: async () => ({ user: created }) };
      }
      if (method === 'POST' && url === '/api/admin/accounts/u_list1/password') {
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      if (method === 'DELETE' && url === '/api/admin/accounts/u_list1') {
        users = users.filter(u => u.id !== 'u_list1');
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      if (method === 'GET' && url === '/api/admin/accounts/u_admin1/api-keys') {
        return { ok: true, status: 200, json: async () => ({ apiKeys: keys }) };
      }
      if (method === 'POST' && url === '/api/admin/accounts/u_admin1/api-keys') {
        const created = { id: 'k_new', label: 'Phone', keyPrefix: 'octo_abcd', createdUtc: '2026-12-06T20:00:00Z', rawKey: 'octo_abcd_secret_raw' };
        keys = [created];
        return { ok: true, status: 200, json: async () => ({ apiKey: created }) };
      }
      if (method === 'DELETE' && url === '/api/admin/accounts/u_admin1/api-keys/k_new') {
        keys = [{ ...keys[0], revokedUtc: '2026-12-06T20:05:00Z' }];
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      assert.fail(`unexpected ${method} ${url}`);
    },
  });

  await ctrl.refresh();
  assert.match(page.byId['users-list-root'].innerHTML, /brandon/);

  // Last active admin edit locks admin & disabled switches.
  ctrl.openEditModal('u_admin1');
  assert.equal(page.byId['ue-is-admin'].disabled, true);
  assert.equal(page.byId['ue-disabled'].disabled, true);

  // Refuses deleting last active admin.
  await ctrl.handleDeleteUser('u_admin1');
  assert.ok(!calls.includes('DELETE /api/admin/accounts/u_admin1'));

  // Create user flow.
  ctrl.openCreateModal();
  page.byId['ue-username'].value = 'sam';
  page.byId['ue-pass'].value = 'super-secret-pass';
  page.byId['ue-pass-confirm'].value = 'super-secret-pass';
  await ctrl.handleEditorSubmit({ preventDefault() {} });
  assert.ok(calls.includes('POST /api/admin/accounts'));

  // Reset password flow.
  ctrl.openPasswordModal('u_list1');
  page.byId['up-pass'].value = 'new-secret-pass';
  page.byId['up-confirm'].value = 'new-secret-pass';
  await ctrl.handlePasswordSubmit({ preventDefault() {} });
  assert.ok(calls.includes('POST /api/admin/accounts/u_list1/password'));

  // Delete non-admin listener.
  await ctrl.handleDeleteUser('u_list1');
  assert.ok(calls.includes('DELETE /api/admin/accounts/u_list1'));

  // API keys create (reveals rawKey once) and revoke.
  await ctrl.openKeysModal('u_admin1');
  page.byId['uk-label'].value = 'Phone';
  await ctrl.handleCreateApiKey({ preventDefault() {} });
  assert.equal(page.byId['uk-reveal'].hidden, false);
  assert.match(page.byId['uk-reveal'].innerHTML, /octo_abcd_secret_raw/);

  await ctrl.handleRevokeApiKey('k_new');
  assert.ok(calls.includes('DELETE /api/admin/accounts/u_admin1/api-keys/k_new'));
});

test('admin HTML, CSS, and admin.js wire Users tab and first-run owner bootstrap cleanly', () => {
  assert.match(indexHtml, /href="\/admin\/users\.css"/);
  assert.match(indexHtml, /src="\/admin\/users\.js"/);
  assert.match(indexHtml, /data-tab="users"/);
  assert.match(indexHtml, /data-pane="users"/);
  assert.match(indexHtml, /id="gate-bootstrap"/);
  assert.match(indexHtml, /id="user-editor-modal"/);
  assert.match(indexHtml, /id="user-keys-modal"/);
  assert.match(adminJs, /name === 'users' && typeof loadUsers === 'function'/);
  assert.match(adminJs, /\/api\/admin\/accounts\/bootstrap/);
  assert.match(css, /\.users-row/);
  assert.match(css, /\.users-key-reveal/);
});
