// The admin's Octo-mode wiring in admin.js: the session applies the panes before any pane loads,
// hidden loaders stay quiet, the caps load with Users, cards and the trash link open the player,
// and the restart banner names a mode waiting on a restart.
//   node --test octo/wwwroot/admin/tests/manage_wiring.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const adminSource = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const serverModeSource = readFileSync(new URL('../server-mode.js', import.meta.url), 'utf8');

function sliceBlock(source, from, to) {
  const start = source.indexOf(from);
  assert.ok(start >= 0, `${from} is in admin.js`);
  const end = source.indexOf(to, start);
  assert.ok(end > start, `${from} ends`);
  return source.slice(start, end + to.length);
}

function serverMode() {
  const sandbox = { window: {} };
  vm.createContext(sandbox);
  vm.runInContext(serverModeSource, sandbox);
  return sandbox.window.OctoServerMode;
}

const flush = () => new Promise(resolve => setImmediate(resolve));

test('the session applies the panes and links before the gate or the signed-in page', async () => {
  const world = body => {
    const order = [];
    const context = {
      fetch: async () => ({ json: async () => body }),
      syncServerModeCopy: () => {},
      document: { getElementById: () => ({ hidden: true }) },
      showSignedIn: () => order.push('signed-in'),
      signInGate: async () => { order.push('gate'); },
      window: {
        OctoServerMode: {
          applyManagePanes: (doc, mode) => order.push(`panes:${mode}`),
          applyManageLinks: (doc, url) => order.push(`links:${url}`),
        },
      },
    };
    vm.createContext(context);
    vm.runInContext([
      "let startupMode = null;\nlet managePlayerUrl = '/player/';",
      sliceBlock(adminSource, 'async function ensureSignedIn(', '\n}\n'),
      'globalThis.run = ensureSignedIn; globalThis.mode = () => startupMode;',
    ].join('\n'), context);
    return { context, order };
  };

  const out = world({ startupMode: 'octo', playerUrl: 'http://192.168.1.5:5275/player/', signedIn: false, signInOff: false });
  await out.context.run();
  assert.deepEqual([...out.order], ['panes:octo', 'links:http://192.168.1.5:5275/player/', 'gate']);
  assert.equal(out.context.mode(), 'octo');

  const signedIn = world({ startupMode: 'octo', signedIn: true, user: 'brandon' });
  await signedIn.context.run();
  assert.deepEqual([...signedIn.order], ['panes:octo', 'links:/player/', 'signed-in']);

  const older = world({ signedIn: true, user: 'brandon' });
  await older.context.run();
  assert.deepEqual([...older.order], ['panes:null', 'links:/player/', 'signed-in']);
  assert.equal(older.context.mode(), null);
});

function deepLinkWorld(mode, hash) {
  const calls = [];
  const location = { hash };
  const context = {
    location,
    history: { replaceState(state, title, url) { location.hash = url; } },
    document: {
      querySelector: selector => (/data-pane="(lossy|health|users|smartplaylists)"/.test(selector)
        ? { classList: { contains: () => false } }
        : null),
      getElementById: id => { calls.push(`el:${id}`); return null; },
    },
    navItems: [],
    panes: [],
    window: { matchMedia: () => ({ matches: false }), scrollTo() {}, OctoServerMode: serverMode() },
    findEl: id => { calls.push(`find:${id}`); return null; },
    loadUpgrades: () => { calls.push('upgrades'); },
    loadUsers: () => { calls.push('users'); },
    ensureSmartPlaylistsController: () => ({
      refresh: () => { calls.push('sp-refresh'); },
      refreshCaps: () => { calls.push('sp-caps'); },
    }),
  };
  vm.createContext(context);
  vm.runInContext([
    `let startupMode = ${JSON.stringify(mode)};`,
    sliceBlock(adminSource, 'const paneRoutes', '\n};\n'),
    sliceBlock(adminSource, 'function manageHidden(', '\n}\n'),
    sliceBlock(adminSource, 'async function loadHealth(', '\n}\n'),
    sliceBlock(adminSource, 'async function loadLossy(', '\n}\n'),
    sliceBlock(adminSource, 'async function loadTrash(', '\n}\n'),
    sliceBlock(adminSource, 'async function loadSmartPlaylists(', '\n}\n'),
    sliceBlock(adminSource, 'async function loadUsersCaps(', '\n}\n'),
    sliceBlock(adminSource, 'function activateTab(', '\n}\n'),
    sliceBlock(adminSource, '// ── Tabs', '// ── end Tabs'),
    'globalThis.loaders = { loadTrash };',
  ].join('\n'), context);
  return { context, calls };
}

test('a deep link in Octo mode fires no hidden loader, and the caps load with Users', async () => {
  const cases = [
    ['octo', '#lossy', ['upgrades']],
    ['octo', '#health', []],
    ['octo', '#smartplaylists', []],
    ['octo', '#users', ['users', 'sp-caps']],
    ['navidrome', '#lossy', ['el:lossy-list']],
    ['navidrome', '#health', ['el:health-body']],
    ['navidrome', '#smartplaylists', ['sp-refresh']],
    ['navidrome', '#users', ['users']],
  ];
  for (const [mode, hash, expected] of cases) {
    const world = deepLinkWorld(mode, hash);
    world.context.followHash();
    await flush();
    assert.deepEqual([...world.calls], expected, `${mode} ${hash}`);
  }
  const octoTrash = deepLinkWorld('octo', '');
  await octoTrash.context.loaders.loadTrash();
  assert.deepEqual([...octoTrash.calls], []);
  // Navidrome mode reads the list and its summary line.
  const navidromeTrash = deepLinkWorld('navidrome', '');
  await navidromeTrash.context.loaders.loadTrash();
  assert.deepEqual([...navidromeTrash.calls], ['find:trash-list', 'find:trash-summary']);
});

function bannerWorld(status, pending, savedMode = null) {
  const banner = { hidden: true, innerHTML: '' };
  const button = { classList: { on: null, toggle(name, on) { this.on = on; } }, click() {} };
  const context = {
    lastStatus: status,
    currentSettings: {
      _meta: { RestartPending: pending },
      ...(savedMode ? { Server: { Mode: savedMode } } : {}),
    },
    settingLabel: key => ({ 'Server:Mode': 'Server mode', 'Library:DownloadPath': 'Download folder' }[key] || key),
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    document: {
      getElementById: id => ({
        'restart-pending': banner,
        'restart-btn': button,
        'restart-pending-now': { addEventListener() {} },
      }[id] || null),
    },
  };
  vm.createContext(context);
  vm.runInContext(sliceBlock(adminSource, 'function renderRestartPending(', '\n}\n'), context);
  context.renderRestartPending();
  return { banner, button };
}

test('the restart banner names a mode waiting on a restart in words', () => {
  const words = "Restart to finish moving to Octo's own library.";
  const alone = bannerWorld({ startupMode: 'navidrome', pendingMode: words }, ['Server:Mode']);
  assert.equal(alone.banner.hidden, false);
  assert.match(alone.banner.innerHTML, /<strong>Restart to finish moving to Octo&#39;s own library\.<\/strong>/);
  assert.doesNotMatch(alone.banner.innerHTML, /Restart Octo to apply|Server mode/);
  assert.equal(alone.button.classList.on, true);

  const both = bannerWorld({ startupMode: 'navidrome', pendingMode: words }, ['Server:Mode', 'Library:DownloadPath']);
  assert.match(both.banner.innerHTML, /<strong>Also waiting on a restart:<\/strong> Download folder\./);

  const settled = bannerWorld({ startupMode: 'navidrome', pendingMode: null }, ['Server:Mode']);
  assert.equal(settled.banner.hidden, true, 'the mode was switched back before any restart');
  assert.equal(settled.button.classList.on, false);

  const noStatus = bannerWorld(null, ['Server:Mode']);
  assert.match(noStatus.banner.innerHTML, /<strong>Restart Octo to apply:<\/strong> Server mode\./);
});

test('the restart banner names a saved mode at once, before the status catches up', () => {
  // Saved Octo a moment ago; the last status still says nothing waits.
  const stale = bannerWorld({ startupMode: 'navidrome', pendingMode: null }, ['Server:Mode'], 'Octo');
  assert.equal(stale.banner.hidden, false);
  assert.match(stale.banner.innerHTML, /<strong>Restart to finish moving to Octo&#39;s own library\.<\/strong>/);
  assert.doesNotMatch(stale.banner.innerHTML, /Server mode/);
  assert.equal(stale.button.classList.on, true);

  const back = bannerWorld({ startupMode: 'octo', pendingMode: null }, ['Server:Mode'], 'Navidrome');
  assert.match(back.banner.innerHTML, /<strong>Restart to finish moving back to Navidrome\.<\/strong>/);

  // Switched back before any restart; the last status still carries the old words.
  const undone = bannerWorld(
    { startupMode: 'navidrome', pendingMode: "Restart to finish moving to Octo's own library." },
    [],
    'Navidrome',
  );
  assert.equal(undone.banner.hidden, true);
  assert.equal(undone.button.classList.on, false);
});

test('the banner says the same words the server says', () => {
  const rust = readFileSync(new URL('../../../crates/octo/src/controllers/admin/system.rs', import.meta.url), 'utf8');
  const banner = sliceBlock(adminSource, 'function renderRestartPending(', '\n}\n');
  for (const words of ["Restart to finish moving to Octo's own library.", 'Restart to finish moving back to Navidrome.']) {
    assert.ok(rust.includes(`"${words}"`), `system.rs says ${words}`);
    assert.ok(banner.includes(words), `admin.js says ${words}`);
  }
});

test('saving the mode or finishing a move brings the banner current at once', async () => {
  const indexHtml = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.match(indexHtml, /<form data-section="server-mode" id="server-mode-form"/);
  const wiring = sliceBlock(adminSource, "\ndocument.querySelectorAll('form[data-section]').forEach(form => {\n  ensureSaveBar(form);", '\n});\n');
  assert.match(wiring, /form\.addEventListener\('submit', event => \{\n    event\.preventDefault\(\);\n    saveForm\(form\);\n  \}\);/);
  assert.match(
    sliceBlock(adminSource, 'async function saveFormRun(', '\n}\n'),
    /\n    renderRestartPending\(\);\n    refreshStatus\(\);\n/,
  );
  assert.match(
    sliceBlock(adminSource, 'onModeSwitched: (mode) => {', '\n    },\n'),
    /refreshAfterModeSwitch\(mode\);/,
  );

  const seen = [];
  const context = {
    currentSettings: { Server: { Mode: 'Navidrome' }, _meta: { RestartPending: [] } },
    api: async url => {
      seen.push(`api:${url}`);
      return { ok: true, json: async () => ({ Server: { Mode: 'Octo' }, _meta: { RestartPending: ['Server:Mode'] } }) };
    },
    refreshStatus: async () => { seen.push('status'); },
  };
  context.renderRestartPending = () => seen.push(`render:${context.currentSettings.Server.Mode}:${context.currentSettings._meta.RestartPending.length}`);
  vm.createContext(context);
  vm.runInContext([
    sliceBlock(adminSource, 'async function refreshAfterModeSwitch(', '\n}\n'),
    'globalThis.run = refreshAfterModeSwitch;',
  ].join('\n'), context);
  await context.run('Octo');
  assert.deepEqual([...seen], ['render:Octo:0', 'api:/api/admin/settings', 'render:Octo:1', 'status']);
});

test('activity cards and the trash link open the web player in Octo mode', () => {
  const activityWorld = (mode, page) => {
    const calls = [];
    let handler = null;
    const context = {
      startupMode: mode,
      activityCards: { addEventListener: (type, fn) => { handler = fn; } },
      activityDismissed: new Map(),
      activityRemove: key => calls.push(`remove:${key}`),
      openTab: name => calls.push(`tab:${name}`),
      openPlayerAt: route => calls.push(`player:${route}`),
      document: { querySelector: () => ({}) },
      window: { OctoServerMode: serverMode() },
    };
    vm.createContext(context);
    const tabs = sliceBlock(adminSource, '// ── Tabs', '\nfunction openTab(');
    vm.runInContext([
      sliceBlock(adminSource, 'const paneRoutes', '\n};\n'),
      tabs.slice(0, tabs.lastIndexOf('\nfunction openTab(')),
      sliceBlock(adminSource, "activityCards?.addEventListener('click', e => {", '\n});\n'),
    ].join('\n'), context);
    const card = { dataset: { actKey: 'k1', itemId: 'i1' } };
    handler({
      target: {
        closest: selector => ({ '[data-act-close]': null, '.act': card, '[data-act-open]': { dataset: { actOpen: page } } }[selector]),
      },
    });
    return calls;
  };
  assert.deepEqual([...activityWorld('octo', 'lossy')], ['player:#/attention/better-copy', 'remove:k1']);
  assert.deepEqual([...activityWorld('octo', 'health')], ['player:#/attention', 'remove:k1']);
  assert.deepEqual([...activityWorld('octo', 'tags')], ['tab:tags', 'remove:k1']);
  assert.deepEqual([...activityWorld('navidrome', 'lossy')], ['tab:lossy', 'remove:k1']);

  const indexHtml = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const healthStart = indexHtml.indexOf('<section data-pane="health">');
  const health = indexHtml.slice(healthStart, indexHtml.indexOf('</section>', healthStart));
  assert.match(health, /id="trash-card"/);
  assert.match(health, /id="trash-manage-card" hidden>[\s\S]*?<a class="btn btn-primary" data-manage-open="#\/trash" href="\/player\/#\/trash"/);
  assert.match(health, /id="health-foot"[^>]*>[\s\S]*?href="#health\/recently-removed"/);
  const M = serverMode();
  assert.deepEqual(JSON.parse(JSON.stringify(M.MANAGE_PANES.trash)), { hide: ['trash-card'], show: ['trash-manage-card'] });
  assert.ok(M.MANAGE_PANES.health.hide.includes('health-foot'), 'the Navidrome-mode Recently removed line hides in Octo mode');
  const trashLink = mode => {
    const attrs = new Map([['data-manage-open', '#/trash']]);
    const link = { getAttribute: name => attrs.get(name) ?? null, setAttribute: (name, value) => attrs.set(name, value) };
    const cards = new Map(['trash-card', 'trash-manage-card', 'health-foot'].map(id => {
      const flags = new Set();
      return [id, { hidden: id === 'trash-manage-card', setAttribute: name => flags.add(name), removeAttribute: name => flags.delete(name), flags }];
    }));
    const doc = { getElementById: id => cards.get(id) ?? null, querySelectorAll: () => [link] };
    M.applyManagePanes(doc, mode);
    M.applyManageLinks(doc, 'http://192.168.1.5:5275/player/');
    return {
      listHidden: cards.get('trash-card').flags.has('data-manage-hidden'),
      playerCardShown: !cards.get('trash-manage-card').hidden,
      footHidden: cards.get('health-foot').flags.has('data-manage-hidden'),
      href: attrs.get('href'),
    };
  };
  assert.deepEqual(trashLink('Octo'), { listHidden: true, playerCardShown: true, footHidden: true, href: 'http://192.168.1.5:5275/player/#/trash' });
  assert.deepEqual({ ...trashLink('Navidrome'), href: null }, { listHidden: false, playerCardShown: false, footHidden: false, href: null });
});

test('the player opens at the address the server names, in a new tab', () => {
  const opened = [];
  const context = {
    window: { OctoServerMode: serverMode(), open: (...args) => opened.push(args) },
  };
  vm.createContext(context);
  vm.runInContext([
    "let managePlayerUrl = 'http://192.168.1.5:5275/player/';",
    sliceBlock(adminSource, 'function openPlayerAt(', '\n}\n'),
    'globalThis.openPlayerAt = openPlayerAt;',
  ].join('\n'), context);
  context.openPlayerAt('#/trash');
  assert.deepEqual(JSON.parse(JSON.stringify(opened)), [['http://192.168.1.5:5275/player/#/trash', '_blank', 'noopener']]);
});

test('the status keeps the panes, links and banner current, and cards say where they open', () => {
  const tail = sliceBlock(adminSource, '    lastStatus = data;', '    if (data.serverMode) {');
  assert.match(tail, /applyManagePanes\?\.\(document, startupMode\)/);
  assert.match(tail, /managePlayerUrl = data\.playerUrl/);
  assert.match(tail, /applyManageLinks\?\.\(document, managePlayerUrl\)/);
  assert.match(tail, /typeof renderRestartPending === 'function'/);
  const card = sliceBlock(adminSource, 'function activityCardHtml(', '\n}\n');
  assert.match(card, /Open it in the web player\./);
  assert.match(adminSource, /name === 'users' && typeof loadUsersCaps === 'function'/);
  assert.match(
    sliceBlock(adminSource, 'function syncLibraryActionsNotice(', '\n}\n'),
    /getElementById\('library-actions-warn-trash'\);\n  if \(trash && typeof manageHidden === 'function' && manageHidden\('libraryactions'\)\) \{\n    trash\.textContent = '[^']*only deleted when you empty the trash\.';/,
  );
});
