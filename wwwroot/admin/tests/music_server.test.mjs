// Music server page (card 1-e): Test connection, the admin line, Away from home, the proxy fold and Detect.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const adminJs = fs.readFileSync(path.join(here, '..', 'admin.js'), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = fs.readFileSync(path.join(here, '..', 'index.html'), 'utf8').replace(/\r\n/g, '\n');
const fixture = name => JSON.parse(fs.readFileSync(path.join(here, 'fixtures', 'contract', name), 'utf8'));

function block(name) {
  const start = adminJs.indexOf(`// ── ${name}\n`);
  const end = adminJs.indexOf(`// ── end ${name}`);
  assert.ok(start >= 0 && end > start, `the ${name} block exists`);
  return adminJs.slice(start, end);
}

function pane(name) {
  const at = indexHtml.indexOf(`<section data-pane="${name}"`);
  assert.ok(at >= 0, `pane ${name}`);
  const next = indexHtml.indexOf('<section data-pane=', at + 10);
  return indexHtml.slice(at, next < 0 ? undefined : next);
}

const el = (props = {}) => Object.assign({
  hidden: false, value: '', textContent: '', innerHTML: '', className: '', dataset: {}, disabled: false, open: false, listeners: {},
  addEventListener(type, fn) { this.listeners[type] = fn; },
}, props);

// Values built inside the vm have another Object prototype; a JSON round trip makes them comparable.
const plain = value => JSON.parse(JSON.stringify(value));

function reply(status, body) {
  return { ok: status < 400, status, json: async () => body, clone() { return this; } };
}

// A page with the Errors and Folds blocks of admin.js, the Music server block, and fakes for the rest.
function world(elements = {}) {
  const els = new Map(Object.entries(elements));
  const calls = { api: [], status: [], checks: [] };
  const ctx = vm.createContext({
    console: { warn() {}, log() {} },
    document: { getElementById: id => els.get(id) ?? null, addEventListener() {} },
    currentSettings: null,
    esc: s => String(s),
    saveStatus: (form, message, kind) => calls.status.push([message, kind]),
    renderTestChecks: (listId, answer) => calls.checks.push([listId, answer]),
  });
  vm.runInContext(block('Errors'), ctx);
  vm.runInContext(block('Folds'), ctx);
  vm.runInContext(block('Music server'), ctx);
  ctx.answer = null;
  ctx.api = async (url, options) => {
    calls.api.push({ url, options });
    const next = ctx.answer;
    if (next instanceof Error) throw next;
    return next;
  };
  return { ctx, calls, els };
}

test('the Connection form, its test row, the admin spot and the Away from home form sit on the Music server page', () => {
  const page = pane('subsonic');
  const connection = page.slice(page.indexOf('<form data-section="subsonic"'), page.indexOf('</form>', page.indexOf('<form data-section="subsonic"')));
  assert.match(connection, /^<form data-section="subsonic" class="set-card" id="subsonic-connection-form">/);
  assert.match(connection, /<div class="set-row stack" id="navidrome-test-row" hidden>\s*<ul class="test-checks" id="navidrome-test-list" role="status" aria-live="polite"><\/ul>\s*<\/div>/);
  assert.match(connection, /<div class="set-row stack" data-spot="navidrome-admin">/);
  assert.match(connection, /Navidrome admin account/);
  assert.match(connection, /Lets Octo find your music folder, ask Navidrome to rescan, and run library actions\./);
  assert.doesNotMatch(connection, /set-opt/);
  assert.match(connection, /id="navidrome-admin-line" hidden/);
  assert.match(page, /Where Navidrome is, and an admin account for the jobs that need one\./);
  assert.match(page, /If Navidrome runs in Octo's docker-compose, use http:\/\/navidrome:4533\./);
  assert.match(page, /<h3 class="set-title">Away from home<\/h3>/);
  assert.match(page, /<form data-section="server" class="set-card" id="public-address" data-spot="public-address">/);
  assert.match(page, /name="Server\.PublicUrl"/);
  assert.doesNotMatch(pane('status'), /Server\.PublicUrl/);
  assert.ok(page.indexOf('id="subsonic-connection-form"') < page.indexOf('id="public-address"'));
  assert.ok(page.indexOf('id="public-address"') < page.indexOf('id="proxy-fold"'));
});

test('the reverse proxy section is a closed fold holding the proxy form', () => {
  const page = pane('subsonic');
  const start = page.indexOf('<details class="set-section set-fold" id="proxy-fold">');
  assert.ok(start >= 0 && !page.slice(start, start + 70).includes(' open'));
  const fold = page.slice(start, page.indexOf('</details>', start));
  assert.match(fold, /<span class="set-fold-t">Advanced: reverse proxy<\/span>/);
  assert.match(fold, /<span class="set-fold-d">Only when a proxy or tunnel sits in front of Octo\.<\/span>/);
  assert.match(fold, /If a reverse proxy or tunnel sits in front of Octo, list its address so Octo sees who is really asking\./);
  assert.match(fold, /id="trusted-proxies-form"/);
});

test('the save bar of the Connection form has Test connection, and no other form of the page does', () => {
  const source = adminJs.slice(adminJs.indexOf('function ensureSaveBar(form) {'), adminJs.indexOf('function ensureSaveBar(form) {') + 2500);
  const run = id => {
    let added = null;
    const ctx = vm.createContext({
      currentSettings: {},
      icon: () => '',
      document: { createElement: () => ({ querySelector: () => ({ addEventListener() {}, focus() {} }), set innerHTML(v) { added = v; } }) },
      revertForm() {},
    });
    vm.runInContext(source.slice(0, source.indexOf('\n}\n') + 3), ctx);
    ctx.ensureSaveBar({ id, querySelector: () => null, appendChild() {} });
    return added;
  };
  assert.match(run('subsonic-connection-form'), /id="navidrome-test-connection"[^]*Test connection/);
  assert.doesNotMatch(run('trusted-proxies-form'), /navidrome-test-connection/);
  assert.doesNotMatch(run('lidarr-connection-form'), /navidrome-test-connection/);
});

test('Test connection posts what is typed, draws the whole answer and says nothing on a pass', async () => {
  const button = el();
  const { ctx, calls } = world({
    'subsonic-connection-form': el(),
    'f-subsonic-url': el({ value: 'http://navidrome:4533' }),
    'f-admin-user': el({ value: 'admin' }),
    'f-admin-pass': el({ value: '••••••••' }),
  });
  const pass = fixture('navidrome-test.json');
  ctx.answer = reply(200, pass);
  let disabledWhileRunning = null;
  const inner = ctx.api;
  ctx.api = async (url, options) => { disabledWhileRunning = button.disabled; return inner(url, options); };
  await ctx.testNavidromeConnection(button);
  assert.equal(calls.api[0].url, '/api/admin/navidrome/test');
  assert.equal(calls.api[0].options.method, 'POST');
  assert.deepEqual(JSON.parse(calls.api[0].options.body), { url: 'http://navidrome:4533', adminUsername: 'admin', adminPassword: '••••••••' });
  assert.equal(disabledWhileRunning, true);
  assert.equal(button.disabled, false);
  assert.deepEqual(plain(calls.checks), [['navidrome-test-list', pass]]);
  assert.equal(calls.status.at(-1)[0], '');
});

test('a refused or unanswered test clears the list and shows one sentence, never an engine message', async () => {
  const fields = () => ({
    'subsonic-connection-form': el(),
    'f-subsonic-url': el({ value: '' }),
    'f-admin-user': el(),
    'f-admin-pass': el(),
  });
  const refused = world(fields());
  refused.ctx.answer = reply(400, { error: 'Add the Navidrome address first.' });
  await refused.ctx.testNavidromeConnection(el());
  assert.deepEqual(plain(refused.calls.checks), [['navidrome-test-list', { checks: [] }]]);
  assert.deepEqual(refused.calls.status.at(-1), ['Add the Navidrome address first.', 'error']);

  const engine = world(fields());
  engine.ctx.answer = reply(500, { error: 'HTTP 500 Internal Server Error' });
  await engine.ctx.testNavidromeConnection(el());
  assert.deepEqual(engine.calls.status.at(-1), ["Couldn't test the connection. Try again in a moment.", 'error']);

  const silent = world(fields());
  const gone = new Error('Failed to fetch');
  gone.noAnswer = true;
  silent.ctx.answer = gone;
  await silent.ctx.testNavidromeConnection(el());
  assert.equal(silent.calls.status.at(-1)[0], "Octo didn't answer. If it's restarting, wait a moment and try again.");
  assert.deepEqual(plain(silent.calls.checks), [['navidrome-test-list', { checks: [] }]]);

  const odd = world(fields());
  odd.ctx.answer = new Error('boom');
  await odd.ctx.testNavidromeConnection(el());
  assert.equal(odd.calls.status.at(-1)[0], "Couldn't test the connection. Try again in a moment.");
});

test('the admin line says what access Octo has, in three cases, and stays hidden before the first answer', () => {
  const line = el({ hidden: true });
  const dot = el({ className: 'status-dot' });
  const body = el();
  line.querySelector = selector => (selector === '.status-dot' ? dot : body);
  const { ctx } = world({ 'navidrome-admin-line': line });
  ctx.renderNavidromeAdminLine();
  assert.equal(line.hidden, true);

  const draw = (facts, user) => {
    ctx.currentSettings = { Subsonic: { AdminUsername: user } };
    vm.runInContext(`libraryFacts = ${JSON.stringify(facts)};`, ctx);
    ctx.renderNavidromeAdminLine();
    return [line.hidden, dot.className, body.textContent];
  };
  assert.deepEqual(draw({ rescanAuthenticated: true }, 'admin'), [false, 'status-dot ok', 'Octo has admin access as admin.']);
  assert.deepEqual(draw({ rescanAuthenticated: true }, ''), [false, 'status-dot warn', 'Octo has admin access now, from your sign-in. Save an account here so it keeps it after a restart.']);
  assert.deepEqual(draw({ rescanAuthenticated: false }, ''), [false, 'status-dot bad', 'Octo has no admin access yet, so Navidrome may not notice new songs.']);

  const other = "The server at this address doesn't say it's Navidrome. Music can still play, but none of its accounts can open this dashboard, only the recovery code.";
  assert.deepEqual(draw({ isNavidrome: false, rescanAuthenticated: true }, 'admin'), [false, 'status-dot bad', other]);
  assert.deepEqual(draw({ isNavidrome: false, rescanAuthenticated: false }, ''), [false, 'status-dot bad', other]);
  assert.equal(draw({ isNavidrome: null, rescanAuthenticated: true }, 'admin')[2], 'Octo has admin access as admin.', 'a server that could not be asked is not called wrong');
  assert.equal(draw({ isNavidrome: true, rescanAuthenticated: true }, 'admin')[2], 'Octo has admin access as admin.');
});

test('the reverse proxy fold opens for a listed proxy, a warning or the environment, and not for the default', () => {
  const run = ({ value = '', warning = true, environment = true, toggled = false }) => {
    const fold = el({ dataset: toggled ? { userToggled: 'true' } : {} });
    const { ctx } = world({
      'proxy-fold': fold,
      'f-trusted-proxies': el({ value }),
      'trusted-proxies-fix': el({ hidden: warning }),
      'trusted-proxies-environment': el({ hidden: environment }),
    });
    ctx.syncProxyFold();
    return fold.open;
  };
  assert.equal(run({ value: '127.0.0.0/8, ::1/128' }), false);
  assert.equal(run({ value: '::1/128,127.0.0.0/8' }), false);
  assert.equal(run({ value: '' }), false);
  assert.equal(run({ value: '172.18.0.0/16' }), true);
  assert.equal(run({ value: '127.0.0.0/8, ::1/128, 172.18.0.5' }), true);
  assert.equal(run({ value: '127.0.0.0/8' }), true);
  assert.equal(run({ value: '', warning: false }), true);
  assert.equal(run({ value: '', environment: false }), true);
  assert.equal(run({ value: '172.18.0.0/16', toggled: true }), false);
});

test('Detect on network says what to do in Docker, and tells a failed scan from a missing server', async () => {
  const start = adminJs.indexOf("const detectBtn = document.getElementById('btn-detect-server');");
  assert.ok(start > 0);
  const code = adminJs.slice(start, adminJs.indexOf('\n});\n', start) + 4);
  const run = async answer => {
    const button = el({ querySelector: () => ({ textContent: 'Detect on network' }) });
    const result = el();
    const { ctx } = world({ 'btn-detect-server': button, 'f-subsonic-url': el(), 'detect-server-result': result });
    vm.runInContext(code, ctx);
    ctx.answer = answer;
    await button.listeners.click();
    return { result, button };
  };
  const none = await run(reply(200, { servers: [] }));
  assert.equal(none.result.textContent, "No server found. Octo in Docker often can't see your network. If Navidrome runs in Octo's docker-compose, type http://navidrome:4533. Otherwise type its network address, such as http://192.168.1.10:4533.");
  assert.equal(none.button.disabled, false);

  const failed = await run(reply(500, { error: 'HTTP 500' }));
  assert.equal(failed.result.textContent, "Couldn't look for servers. Type Navidrome's address instead.");

  const gone = new Error('Failed to fetch');
  gone.noAnswer = true;
  const silent = await run(gone);
  assert.equal(silent.result.textContent, "Octo didn't answer. If it's restarting, wait a moment and try again.");
});
