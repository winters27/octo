// The Family page's links to the server dashboard (Server dashboard, Set it on Music server):
// same-origin /admin/ when the dashboard shares Octo's port, the page's own host at the
// dashboard's port when the session names one. The builder matches the web player's.
//   node --test wwwroot/admin/tests/family_dashboard_link.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const commonSrc = read('../../family/common.js');
const familySrc = read('../../family/family.js');
const playerSrc = read('../../player/app.js');

function loadCommon() {
  const context = {
    fetch: () => Promise.resolve({ ok: false, text: async () => '' }),
    document: { body: { insertAdjacentHTML() {} } },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(commonSrc, context, { filename: 'family/common.js' });
  return context.OctoFamily;
}

function loadPlayer() {
  const sandbox = { window: {}, URL, TextEncoder, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  vm.runInContext(playerSrc, sandbox, { filename: 'player/app.js' });
  return sandbox.window.OctoWebPlayer;
}

function familyFunction(name) {
  const start = familySrc.indexOf(`function ${name}(`);
  assert.ok(start >= 0, `family.js has ${name}`);
  let depth = 0;
  for (let j = familySrc.indexOf('{', start); j < familySrc.length; j += 1) {
    if (familySrc[j] === '{') depth += 1;
    else if (familySrc[j] === '}' && --depth === 0) return familySrc.slice(start, j + 1);
  }
  throw new Error(`${name} does not close`);
}

const OUTSIDE = '/admin/#subsonic/public-address';
const CASES = [
  [null, 'octo.lan', '/admin/', '/admin/'],
  [null, 'octo.lan', OUTSIDE, OUTSIDE],
  [5275, 'octo.lan', '/admin/', 'http://octo.lan:5275/admin/'],
  [5275, '192.168.1.5', OUTSIDE, `http://192.168.1.5:5275${OUTSIDE}`],
  [5275, '[::1]', '/admin/', 'http://[::1]:5275/admin/'],
  [5275, '', '/admin/', '/admin/'],
  [5275, 'a/b', '/admin/', '/admin/'],
  [5275, 'a@b', '/admin/', '/admin/'],
  [0, 'octo.lan', '/admin/', '/admin/'],
  [65536, 'octo.lan', '/admin/', '/admin/'],
  ['x', 'octo.lan', '/admin/', '/admin/'],
  [5275, 'octo.lan', 'admin', 'admin'],
];

test('F.dashboardHref keeps the path on a shared port and names the page host at the dashboard port on a split one', () => {
  const F = loadCommon();
  for (const [port, host, path, expected] of CASES) {
    assert.equal(F.dashboardHref(port, host, path), expected, `${port} ${host} ${path}`);
  }
});

test('the Family page and the web player build the same dashboard address', () => {
  const F = loadCommon();
  const App = loadPlayer();
  for (const [port, host, path] of CASES) {
    assert.equal(F.dashboardHref(port, host, path), App.dashboardHref(port, host, path), `${port} ${host} ${path}`);
  }
});

test('the session port reaches Server dashboard and every Set it on Music server link', () => {
  const F = loadCommon();
  const run = (session, hostname) => {
    const context = vm.createContext({ F, session, location: { hostname } });
    vm.runInContext(`${familyFunction('dashboardLink')}\nthis.dashboardLink = dashboardLink;`, context);
    return context.dashboardLink;
  };
  const split = run({ owner: true, dashboardPort: 5275 }, 'octo.lan');
  assert.equal(split('/admin/'), 'http://octo.lan:5275/admin/');
  assert.equal(split(OUTSIDE), `http://octo.lan:5275${OUTSIDE}`);
  const shared = run({ owner: true, dashboardPort: null }, 'octo.lan');
  assert.equal(shared('/admin/'), '/admin/');
  assert.equal(shared(OUTSIDE), OUTSIDE);
  const older = run({ owner: true }, 'octo.lan');
  assert.equal(older('/admin/'), '/admin/');
  const signedOut = run(null, 'octo.lan');
  assert.equal(signedOut('/admin/'), '/admin/');

  assert.match(familySrc, /href: dashboardLink\('\/admin\/'\) \}, F\.icon\('out'\), el\('span', null, F\.t\('family\.frame\.dashboard'\)\)/);
  assert.equal(JSON.parse(read('../../i18n/family/en.json')).strings['family.frame.dashboard'], 'Server dashboard');
  assert.equal(familySrc.split('href: dashboardLink(OUTSIDE_ADDRESS)').length - 1, 4);
  assert.doesNotMatch(familySrc, /href: '\/admin/);
  assert.doesNotMatch(familySrc, /href: OUTSIDE_ADDRESS\b/);
});
