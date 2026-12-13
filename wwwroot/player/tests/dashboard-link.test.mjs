// The web player's links to the server dashboard: same-origin /admin when the dashboard shares
// Octo's port, the page's own host at the dashboard's port when it has one of its own.
//   node --test wwwroot/player/tests/dashboard-link.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const appSrc = read('../app.js');
const indexHtml = read('../index.html');

function loadApp() {
  const sandbox = { window: {}, URL, TextEncoder, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  vm.runInContext(appSrc, sandbox, { filename: 'app.js' });
  return sandbox.window.OctoWebPlayer;
}

function appFunction(name) {
  const rawStart = appSrc.indexOf(`function ${name}(`);
  assert.ok(rawStart >= 0, `app.js has ${name}`);
  const start = appSrc.slice(Math.max(0, rawStart - 6), rawStart) === 'async ' ? rawStart - 6 : rawStart;
  let i = appSrc.indexOf('(', start);
  let depth = 0;
  for (; i < appSrc.length; i += 1) {
    if (appSrc[i] === '(') depth += 1;
    else if (appSrc[i] === ')' && --depth === 0) break;
  }
  i = appSrc.indexOf('{', i);
  depth = 0;
  for (let j = i; j < appSrc.length; j += 1) {
    if (appSrc[j] === '{') depth += 1;
    else if (appSrc[j] === '}' && --depth === 0) return appSrc.slice(start, j + 1);
  }
  throw new Error(`${name} does not close`);
}

const LINK_CASES = [
  [null, 'octo.lan', '/admin', '/admin'],
  [null, 'octo.lan', '/admin#migration', '/admin#migration'],
  [undefined, 'octo.lan', '/admin/', '/admin/'],
  [5275, 'octo.lan', '/admin', 'http://octo.lan:5275/admin'],
  [5275, '192.168.1.5', '/admin#migration', 'http://192.168.1.5:5275/admin#migration'],
  [5275, '[::1]', '/admin/#subsonic/public-address', 'http://[::1]:5275/admin/#subsonic/public-address'],
  [5275, 'music.example.com', '/admin/', 'http://music.example.com:5275/admin/'],
  [5275, '', '/admin', '/admin'],
  [5275, undefined, '/admin', '/admin'],
  [5275, 'evil.example/x', '/admin', '/admin'],
  [5275, 'user@evil.example', '/admin', '/admin'],
  [5275, 'octo.lan?x', '/admin', '/admin'],
  [0, 'octo.lan', '/admin', '/admin'],
  [70000, 'octo.lan', '/admin', '/admin'],
  [52.5, 'octo.lan', '/admin', '/admin'],
  ['nope', 'octo.lan', '/admin', '/admin'],
  [5275, 'octo.lan', 'admin', 'admin'],
];

test('dashboardHref keeps /admin on a shared port and names the page host at the dashboard port on a split one', () => {
  const App = loadApp();
  for (const [port, host, path, expected] of LINK_CASES) {
    assert.equal(App.dashboardHref(port, host, path), expected, `${port} ${host} ${path}`);
  }
  assert.equal(App.dashboardHref(null, 'octo.lan'), '/admin');
  assert.equal(App.dashboardHref(5275, 'octo.lan'), 'http://octo.lan:5275/admin');
});

// hydrateUserProfile with its dashboard read, over a stand-in client and the two links
// index.html draws.
function hydrateWorld({ profile, answer, hostname = 'octo.lan' }) {
  const calls = [];
  const adminLink = { hidden: true, href: '/admin' };
  const topbarAdmin = { hidden: true, href: '/admin' };
  const els = new Map([
    ['sidebar-admin-link', adminLink],
    ['btn-topbar-admin', topbarAdmin],
  ]);
  const ui = { userProfile: null, dashboardPort: null };
  const scope = {
    ui,
    location: { hostname },
    $: id => els.get(id) || null,
    prefs: null,
    client: {
      getSession: () => ({ username: 'brandon' }),
      getUser: async () => profile,
      call: async (endpoint, params, session, opts) => {
        calls.push({ endpoint, params, session, opts });
        if (answer instanceof Error) throw answer;
        return answer;
      },
    },
  };
  const context = vm.createContext({ ...scope });
  const names = ['dashboardHref', 'readDashboardPort', 'adminHref', 'applyExtensions', 'hydrateUserProfile'];
  vm.runInContext(`${names.map(appFunction).join('\n')}\nthis.fns = { ${names.join(', ')} };`, context);
  return { ...context.fns, ui, adminLink, topbarAdmin, calls };
}

test('an admin on a split install gets links to the dashboard at its own port', async () => {
  const world = hydrateWorld({
    profile: { adminRole: true },
    answer: { status: 'ok', dashboardAddress: { split: true, port: 5275 } },
  });
  await world.hydrateUserProfile();
  assert.equal(world.calls.length, 1);
  assert.equal(world.calls[0].endpoint, 'getDashboardAddress');
  assert.equal(world.ui.dashboardPort, 5275);
  assert.equal(world.adminLink.hidden, false);
  assert.equal(world.adminLink.href, 'http://octo.lan:5275/admin');
  assert.equal(world.topbarAdmin.href, 'http://octo.lan:5275/admin');
  assert.equal(world.adminHref('/admin#migration'), 'http://octo.lan:5275/admin#migration');
});

test('a shared install, a listener, an older server and a failed read all keep /admin', async () => {
  const shared = hydrateWorld({
    profile: { adminRole: true },
    answer: { status: 'ok', dashboardAddress: { split: false, port: null } },
  });
  await shared.hydrateUserProfile();
  assert.equal(shared.ui.dashboardPort, null);
  assert.equal(shared.adminLink.href, '/admin');
  assert.equal(shared.adminHref('/admin#migration'), '/admin#migration');

  const listener = hydrateWorld({ profile: { adminRole: false }, answer: { dashboardAddress: { split: true, port: 5275 } } });
  await listener.hydrateUserProfile();
  assert.equal(listener.calls.length, 0, 'a listener never asks where the dashboard is');
  assert.equal(listener.adminLink.hidden, true);
  assert.equal(listener.adminLink.href, '/admin');

  const older = hydrateWorld({ profile: { adminRole: true }, answer: { status: 'ok' } });
  await older.hydrateUserProfile();
  assert.equal(older.adminLink.href, '/admin');

  const refused = hydrateWorld({ profile: { adminRole: true }, answer: Object.assign(new Error('nope'), { code: 50 }) });
  await refused.hydrateUserProfile();
  assert.equal(refused.ui.dashboardPort, null);
  assert.equal(refused.adminLink.href, '/admin');
});

test('every dashboard link app.js draws goes through adminHref', () => {
  assert.doesNotMatch(appSrc, /href="\/admin/, 'no template writes a bare /admin link');
  assert.doesNotMatch(appSrc, /href:\s*'\/admin/, 'no element writes a bare /admin link');
  assert.doesNotMatch(appSrc, /location\.href\s*=\s*'\/admin/, 'the command palette goes through adminHref');
  assert.equal(appSrc.split("adminHref('/admin#migration')").length - 1, 3, 'the three Move to Octo links');
  assert.equal(appSrc.split('esc(adminHref())').length - 1, 3, 'the two Open admin cards and the mobile menu');
  assert.match(appSrc, /window\.location\.href = adminHref\(\);/);
  assert.match(appFunction('hydrateUserProfile'), /for \(const link of \[adminLink, topbarAdmin\]\) \{\s*if \(link\) link\.href = adminHref\(\);/);
  assert.match(appFunction('signOutUser'), /ui\.dashboardPort = null;/);
  assert.match(indexHtml, /id="btn-topbar-admin" href="\/admin"/);
  assert.match(indexHtml, /id="sidebar-admin-link" href="\/admin"/);
});
