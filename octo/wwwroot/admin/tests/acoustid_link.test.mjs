// Runs the AcoustID account's blocks of admin.js against scripted fakes of the page and the admin
// API: the account row (its words and buttons in every state, Connect's tab and 3 s reads, Cancel,
// Disconnect, Clear, Copy code, the press guard), the downloads card's Connect button, and the
// setup list's AcoustID account row.
//
//   node --test octo/wwwroot/admin/tests/acoustid_link.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const keyHelpBlock = slice('const ACOUSTID_KEY_HELP = {', '// The downloads card: what');
const rowBlock = slice('const ACOUSTID_SAVE_FAILED', "for (const id of ['acoustid-link', 'download-checks-list'])");
const setupBlock = slice('function acoustIdSetupRow(status, pending)', 'function renderSetupChecklist()');
const checksBlock = slice('function renderDownloadChecks(lines)', "document.getElementById('status-refresh')");

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function element(extra = {}) {
  const attributes = new Map();
  return {
    hidden: false,
    open: false,
    innerHTML: '',
    dataset: {},
    disabled: false,
    attributes,
    setAttribute(name, value) { attributes.set(name, value); },
    removeAttribute(name) { attributes.delete(name); },
    addEventListener() {},
    ...extra,
  };
}

function view(state, extra = {}) {
  return {
    state, code: null, url: null, expiresUtc: null, device: null, wasApproved: false, canConnect: true,
    needsKey: false, pastedSet: false, pastedRefused: false, ownAppKeySet: false, deadlinePassed: false,
    saved: true, ...extra,
  };
}

// The account row's block over fake elements, with the admin API answering from `answers` (path to
// {status, body}) and a confirm answered `confirmed`.
function rowPage({ answers = {}, confirmed = true } = {}) {
  const elements = {
    'acoustid-link': element(),
    'acoustid-pasted-refused': element({ hidden: true }),
    'acoustid-paste': element(),
    'acoustid-own-app': element(),
  };
  const pasted = element();
  const calls = { posts: [], toasts: [], refreshed: 0, confirms: [], opened: [], intervals: [], cleared: 0, timeouts: [] };
  const tab = { closed: false, location: { href: '' }, document: { write() {} }, close() { this.closed = true; calls.closedTab = true; } };
  const context = {
    document: {
      getElementById: id => elements[id] ?? null,
      querySelector: selector => (selector === '[name="Soulseek.AcoustIdUserApiKey"]' ? pasted : null),
    },
    escapeHtml,
    toast: (message, kind) => calls.toasts.push({ message, kind }),
    refreshStatus: async () => { calls.refreshed += 1; },
    askConfirm: async (title, message) => { calls.confirms.push({ title, message }); return confirmed; },
    askDialog: async () => true,
    api: async (url, options = {}) => {
      calls.posts.push({ url, method: options.method, body: options.body ? JSON.parse(options.body) : null, beforeTab: calls.opened.length === 0 });
      const reply = answers[url] ?? { status: 200, body: view('idle') };
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    window: { open: (url, name) => { calls.opened.push({ url, name }); return tab; } },
    location: { origin: 'http://nas:8095' },
    navigator: { clipboard: { writeText: async text => { calls.copied = text; } } },
    setInterval: (fn, ms) => { calls.intervals.push(ms); return 7; },
    clearInterval: () => { calls.cleared += 1; },
    setTimeout: (fn, ms) => { calls.timeouts.push(fn); return 1; },
  };
  vm.createContext(context);
  vm.runInContext(keyHelpBlock, context);
  vm.runInContext(rowBlock, context);
  return { context, elements, pasted, calls, tab };
}

const buttons = html => [...html.matchAll(/data-acoustid="([a-z]+)"/g)].map(match => match[1]);

test('each state of the account has its words and its buttons', () => {
  const page = rowPage();
  const cases = [
    [view('idle'), 'From January 1, 2027, AcoustID needs your free AcoustID account', ['connect']],
    [view('idle', { deadlinePassed: true }), 'AcoustID needs your free AcoustID account to check downloads by their sound.', ['connect']],
    [view('checking'), 'Waiting for AcoustID to confirm.', ['cancel']],
    [view('connected'), 'Connected to your AcoustID account', ['disconnect']],
    [view('notTaking'), 'Connected, but AcoustID is not taking this connection yet.', ['disconnect']],
    [view('pasted'), 'Using the user key you pasted.', []],
    [view('pastedRefused'), 'AcoustID does not accept the user key you pasted.', ['connect']],
    [view('declined'), 'You declined on acoustid.org.', ['connect', 'clear']],
    [view('expired'), 'The code ran out before it was used.', ['connect', 'clear']],
    [view('expired', { wasApproved: true }), 'AcoustID ended the connection after a year without use.', ['connect', 'clear']],
    [view('revoked'), 'AcoustID no longer accepts this connection.', ['connect', 'clear']],
    [view('unknown'), 'AcoustID no longer accepts this connection.', ['connect', 'clear']],
    [view('otherApp'), 'This connection was made through a different application key than Octo uses now.', ['connect']],
    [view('off'), 'AcoustID is off because its application key says off.', []],
    [view('noAppKey'), 'This server was built without Octo&#39;s AcoustID application key.', []],
    [view('appKeyRefused'), 'AcoustID refused every application key Octo has.', []],
  ];
  for (const [shown, words, actions] of cases) {
    page.context.renderAcoustIdLink(shown);
    const html = page.elements['acoustid-link'].innerHTML;
    assert.ok(html.includes(words), `${shown.state}: ${html}`);
    assert.deepEqual(buttons(html), actions, shown.state);
    const opened = (html.match(/<button /g) || []).length;
    const typed = (html.match(/<button type="button"/g) || []).length;
    assert.equal(opened, typed, `${shown.state}: every button is type="button" inside the settings form`);
    assert.ok(html.includes('<span class="status-dot '), `${shown.state}: a dot, so the words never move sideways`);
  }
  page.context.renderAcoustIdLink(view('checking', { code: 'K4D9TQ' }));
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('<p class="acoustid-code is-used">K4D9TQ</p>'), 'the code stays, quieter');
  assert.ok(!page.elements['acoustid-link'].innerHTML.includes('works until'));
  page.context.renderAcoustIdLink(view('connected', { saved: false }));
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('status-dot warn'), 'not saved is not all well');
  page.context.renderAcoustIdLink(view('connected'));
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('status-dot ok'));
  page.context.renderAcoustIdLink(view('notTaking'));
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('status-dot warn'));
});

test('a waiting link shows its code large, until when it works, and the page to approve on', () => {
  const page = rowPage();
  page.context.renderAcoustIdLink(view('pending', {
    code: 'ABC123', url: 'https://acoustid.org/link?code=ABC123', expiresUtc: '2026-12-01T00:15:00Z',
  }));
  const html = page.elements['acoustid-link'].innerHTML;
  assert.ok(html.includes('Open AcoustID and approve Octo, or go to acoustid.org/link on any device and enter'));
  assert.ok(html.includes('<p class="acoustid-code">ABC123</p>'));
  assert.ok(html.includes('The code works until '));
  assert.ok(html.includes('href="https://acoustid.org/link?code=ABC123" target="_blank" rel="noopener"'));
  assert.deepEqual(buttons(html), ['open', 'copy', 'cancel']);
  assert.deepEqual(page.calls.intervals, [3000], 'read every 3 s while it waits');
  page.context.renderAcoustIdLink(view('idle'));
  assert.equal(page.calls.cleared, 1, 'and no longer once it does not');
});

test('a link Octo could not save says so', () => {
  const page = rowPage();
  page.context.renderAcoustIdLink(view('connected', { saved: false }));
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('Octo could not save this connection, so it ends when Octo restarts.'));
});

test('a refused pasted key shows its note in the paste disclosure, opened once', () => {
  const page = rowPage();
  page.context.renderAcoustIdLink(view('pastedRefused', { pastedSet: true, pastedRefused: true }));
  assert.equal(page.elements['acoustid-pasted-refused'].hidden, false);
  assert.equal(page.pasted.attributes.get('aria-invalid'), 'true');
  assert.equal(page.elements['acoustid-paste'].open, true);
  page.elements['acoustid-paste'].open = false;
  page.context.renderAcoustIdLink(view('pastedRefused', { pastedSet: true, pastedRefused: true, deadlinePassed: true }));
  assert.equal(page.elements['acoustid-paste'].open, false, 'closed by the person, it stays closed');
  page.context.renderAcoustIdLink(view('pasted', { pastedSet: true }));
  assert.equal(page.elements['acoustid-pasted-refused'].hidden, true);
  assert.equal(page.pasted.attributes.has('aria-invalid'), false);
  assert.equal(page.elements['acoustid-own-app'].open, false);
  page.context.renderAcoustIdLink(view('connected', { ownAppKeySet: true }));
  assert.equal(page.elements['acoustid-own-app'].open, true, 'an application key of the owner\'s own shows');
  page.elements['acoustid-own-app'].open = false;
  page.context.renderAcoustIdLink(view('connected', { ownAppKeySet: true, deadlinePassed: true }));
  page.context.renderAcoustIdKeyHelp(false);
  assert.equal(page.elements['acoustid-own-app'].open, false, 'closed by the person, it stays closed through refreshes');
});

test('Connect opens the tab inside the click, sends the dashboard\'s address, and points the tab at AcoustID', async () => {
  const waiting = view('pending', { code: 'ABC123', url: 'https://acoustid.org/link?code=ABC123' });
  const page = rowPage({ answers: { '/api/admin/acoustid/link': { status: 200, body: waiting } } });
  page.context.renderAcoustIdLink(view('idle'));
  await page.context.acoustIdAction('connect', element());
  assert.equal(page.calls.opened.length, 1);
  assert.equal(page.calls.posts[0].beforeTab, false, 'the tab opened before the request');
  assert.deepEqual(page.calls.posts[0].body, { returnUrl: 'http://nas:8095/admin/#soulseek' });
  assert.equal(page.tab.location.href, 'https://acoustid.org/link?code=ABC123');
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('ABC123'));

  page.context.renderAcoustIdLink(view('connected'));
  assert.equal(page.tab.closed, true, 'connected closes the tab');
  assert.deepEqual(page.calls.toasts.at(-1), { message: 'Connected to your AcoustID account.', kind: 'ok' });
  assert.ok(page.calls.refreshed >= 2);
});

test('a refused Connect closes the tab and says why', async () => {
  const page = rowPage({ answers: { '/api/admin/acoustid/link': { status: 503, body: { error: 'AcoustID is busy right now. Try again in a minute.' } } } });
  page.context.renderAcoustIdLink(view('idle'));
  await page.context.acoustIdAction('connect', element());
  assert.equal(page.tab.closed, true);
  assert.deepEqual(page.calls.toasts, [{ message: 'AcoustID is busy right now. Try again in a minute.', kind: 'error' }]);
});

test('a declined link closes the tab Connect opened', async () => {
  const waiting = view('pending', { code: 'ABC123', url: 'https://acoustid.org/link?code=ABC123' });
  const page = rowPage({ answers: { '/api/admin/acoustid/link': { status: 200, body: waiting } } });
  page.context.renderAcoustIdLink(view('idle'));
  await page.context.acoustIdAction('connect', element());
  page.context.renderAcoustIdLink(view('declined'));
  assert.equal(page.tab.closed, true);
});

test('Disconnect asks first, then names the entry to remove at acoustid.org', async () => {
  const declined = rowPage({ confirmed: false });
  declined.context.renderAcoustIdLink(view('connected', { device: 'Octo at nas:8095' }));
  await declined.context.acoustIdAction('disconnect', element());
  assert.equal(declined.calls.posts.length, 0, 'nothing sent without a yes');
  assert.deepEqual(declined.calls.confirms, [{
    title: 'Disconnect AcoustID?',
    message: 'From January 1, 2027 Octo cannot check downloads by their sound without it.',
  }]);

  const page = rowPage({ answers: { '/api/admin/acoustid/link/disconnect': { status: 200, body: view('idle') } } });
  page.context.renderAcoustIdLink(view('connected', { device: 'Octo at nas:8095' }));
  await page.context.acoustIdAction('disconnect', element());
  assert.equal(page.calls.posts[0].url, '/api/admin/acoustid/link/disconnect');
  assert.deepEqual(page.calls.toasts, [{ message: 'Disconnected. Also remove "Octo at nas:8095" at acoustid.org/my-keys.', kind: 'ok' }]);
});

test('Cancel and Clear post to their routes; Copy code copies the code', async () => {
  const page = rowPage();
  page.context.renderAcoustIdLink(view('pending', { code: 'ABC123', url: 'https://acoustid.org/link' }));
  await page.context.acoustIdAction('copy', null);
  assert.equal(page.calls.copied, 'ABC123');
  await page.context.acoustIdAction('cancel', element());
  page.context.renderAcoustIdLink(view('declined'));
  await page.context.acoustIdAction('clear', element());
  assert.deepEqual(page.calls.posts.map(post => post.url), ['/api/admin/acoustid/link/cancel', '/api/admin/acoustid/link/clear']);
});

test('a redraw during a press on the row waits for the press to end', () => {
  const page = rowPage();
  page.context.renderAcoustIdLink(view('idle'));
  const before = page.elements['acoustid-link'].innerHTML;
  vm.runInContext('acoustIdPressing = true', page.context);
  page.context.renderAcoustIdLink(view('connected'));
  assert.equal(page.elements['acoustid-link'].innerHTML, before, 'the pressed button stays');
  page.context.acoustIdPressEnded();
  assert.equal(page.calls.timeouts.length, 1);
  page.calls.timeouts[0]();
  assert.ok(page.elements['acoustid-link'].innerHTML.includes('Connected to your AcoustID account'));
});

test('the downloads card\'s account line carries Connect, or the page to approve on while a link waits', () => {
  const list = element();
  const wrap = element({ hidden: true });
  const context = {
    document: { getElementById: id => ({ 'download-checks': wrap, 'download-checks-list': list }[id] ?? null), querySelectorAll: () => [] },
    escapeHtml,
    icon: name => `<i class="${name}"></i>`,
    setTimeout: fn => { context.owed = fn; return 1; },
  };
  vm.createContext(context);
  vm.runInContext(checksBlock, context);
  context.renderDownloadChecks([{ id: 'acoustIdConnect', text: 'Connect your AcoustID account before January 1, 2027, so Octo keeps checking downloads by their sound', warning: false, connect: true }]);
  assert.ok(list.innerHTML.includes('<button type="button" class="btn btn-primary btn-sm" data-acoustid="connect">Connect AcoustID</button>'));
  context.renderDownloadChecks([{ id: 'acoustIdPending', text: 'Waiting for you to approve Octo on acoustid.org', warning: false, url: 'https://acoustid.org/link?code=C' }]);
  assert.ok(list.innerHTML.includes('href="https://acoustid.org/link?code=C"'));
  assert.ok(!list.innerHTML.includes('data-acoustid="connect"'));

  const shownBefore = list.innerHTML;
  vm.runInContext('checksPressing = true', context);
  context.renderDownloadChecks([]);
  assert.equal(list.innerHTML, shownBefore, 'never redrawn during a press');
  context.checksPressEnded();
  context.owed();
  assert.equal(wrap.hidden, true);
});

test('the setup list\'s AcoustID account row reads the account view', () => {
  const context = { document: { getElementById: () => null, querySelector: () => null }, escapeHtml };
  vm.createContext(context);
  vm.runInContext(rowBlock, context);
  vm.runInContext(setupBlock, context);
  // Arrays made inside the page's context are compared by their contents.
  const row = status => Array.from(context.acoustIdSetupRow(status, { state: 'pending', detail: 'Checking…' }));
  assert.equal(JSON.stringify(row(null).map(r => r.state)), '["pending"]', 'before the first status read');
  assert.equal(row({ services: {} }).length, 0, 'an older server sends no view: no row');
  const state = shown => row({ acoustIdLink: shown })[0];
  assert.equal(state(view('connected')).state, 'ok');
  assert.equal(state(view('pasted')).state, 'ok');
  assert.equal(state(view('pending')).state, 'pending');
  assert.equal(state(view('checking')).state, 'pending');
  assert.equal(state(view('off')).state, 'optional');
  for (const bad of ['idle', 'otherApp', 'declined', 'expired', 'revoked', 'unknown', 'pastedRefused', 'notTaking', 'noAppKey', 'appKeyRefused']) {
    const shown = state(view(bad));
    assert.equal(shown.state, 'bad', bad);
    assert.equal(shown.tab, 'soulseek');
    assert.equal(shown.required, false);
  }
  assert.ok(state(view('idle')).detail.startsWith('Connect it before January 1, 2027'));
  assert.equal(state(view('idle', { needsKey: true })).detail, 'AcoustID is off until you connect your AcoustID account.');
});
