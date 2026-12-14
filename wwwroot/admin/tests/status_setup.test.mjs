// The setup checklist on Status: rows from the status read's `setup` (the contract fixture),
// grouped and labeled, the buttons and their styles, the Connect button, the summary and its
// meter, the sidebar flags, the fold, an older server, and the press guard.
//
//   node --test wwwroot/admin/tests/status_setup.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const fixture = JSON.parse(readFileSync(new URL('./fixtures/contract/status-admin.json', import.meta.url), 'utf8'));

function slice(from, to) {
  const start = admin.indexOf(from);
  const end = admin.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is in admin.js`);
  return admin.slice(start, end);
}

const cardWords = slice('// The words hidden beside a state\'s mark', '// One service card:');
const checklist = slice('// One checklist row: the mark', "// Once the user opens or closes it themselves");
const guard = slice('// A button replaced between its press and its release', '// The switch on a line:');

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function element() {
  const listeners = {};
  return { hidden: false, innerHTML: '', dataset: {}, listeners, classes: new Set(),
    classList: { toggle(name, on) { on ? this.owner.classes.add(name) : this.owner.classes.delete(name); }, owner: null },
    addEventListener(kind, fn) { listeners[kind] = fn; } };
}

function page(status) {
  const holder = element();
  const summary = { innerHTML: '' };
  const wrap = element();
  wrap.classList.owner = wrap;
  const flags = new Map();
  const items = ['subsonic', 'library', 'downloads', 'checks', 'status'].map(tab => {
    const item = { dataset: { tab }, flag: null,
      querySelector: () => item.flag,
      appendChild: made => { item.flag = { ...made, remove: () => { item.flag = null; } }; } };
    flags.set(tab, item);
    return item;
  });
  const calls = { open: [], close: [] };
  const docListeners = {};
  const context = {
    console,
    escapeHtml,
    icon: name => `<i class="${name}"></i>`,
    lastStatus: status,
    resolveTab: address => ({ 'subsonic': { pane: 'subsonic' }, 'library': { pane: 'library' }, 'downloads/download-sources': { pane: 'downloads', spot: 'download-sources' },
      'checks/acoustid-account': { pane: 'checks', spot: 'acoustid-account' } }[address] ?? null),
    openFoldOnce: (details, should) => calls.open.push([details, should]),
    closeFoldOnce: details => calls.close.push(details),
    setTimeout: fn => { context.later = fn; return 1; },
    document: {
      getElementById: id => ({ 'setup-checklist': holder, 'setup-summary': summary, 'setup-checklist-wrap': wrap }[id] ?? null),
      querySelectorAll: () => items,
      createElement: () => ({ dataset: {}, className: '', innerHTML: '' }),
      addEventListener: (kind, fn) => { docListeners[kind] = fn; },
    },
  };
  holder.addEventListener = (kind, fn) => { holder.listeners[kind] = fn; };
  vm.createContext(context);
  vm.runInContext(cardWords, context);
  vm.runInContext(guard, context);
  vm.runInContext(checklist, context);
  return { context, holder, summary, wrap, flags, calls, docListeners };
}

const row = (extra = {}) => ({ id: 'musicServer', title: 'Music server', state: 'ok', required: true, text: 'Connected.', fix: { tab: 'subsonic', label: 'Open' }, action: null, ...extra });
const status = (rows, summary = {}) => ({ setup: { rows, summary: { required: 3, done: 2, missing: 1, checking: 0, text: '1 step left before hearts work.', ...summary } } });

test('the contract fixture draws: required rows numbered, the rest under their own heading', () => {
  assert.ok(fixture.setup?.rows?.length, 'the fixture has setup rows');
  const p = page(fixture);
  p.context.renderSetupChecklist();
  const required = fixture.setup.rows.filter(r => r.required).length;
  assert.equal((p.holder.innerHTML.match(/<ol class="setup-list">/g) || []).length, required ? 1 : 0);
  assert.equal(p.holder.innerHTML.match(/<li class="setup-row">/g).length, fixture.setup.rows.length);
  if (fixture.setup.rows.some(r => !r.required)) assert.match(p.holder.innerHTML, /<h4 class="setup-group">Also worth setting up<\/h4><ul class="setup-list">/);
  assert.match(p.summary.innerHTML, new RegExp(fixture.setup.summary.text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')));
});

test('each row carries its state label and a button named after its label and title', () => {
  const p = page(status([
    row({ state: 'ok' }),
    row({ id: 'libraryFolder', title: 'A folder to save songs in', state: 'bad', fix: { tab: 'library', label: 'Fix' } }),
    row({ id: 'radio', title: 'Radio and Last.fm', required: false, state: 'off', fix: { tab: 'lastfm', label: 'Set up' } }),
    row({ id: 'notifications', title: 'Notifications', required: false, state: 'off', fix: { tab: 'notifications', label: 'Turn on' } }),
    row({ id: 'x', title: 'Warned', required: false, state: 'warn', fix: { tab: 'library', label: 'Fix' } }),
    row({ id: 'y', title: 'Waiting', state: 'pending', fix: { tab: 'subsonic', label: 'Open' } }),
  ]));
  p.context.renderSetupChecklist();
  const html = p.holder.innerHTML;
  for (const word of ['Done', 'Needs attention', 'Not set up', 'Off', 'Recommended', 'Checking']) {
    assert.ok(html.includes(`<span class="visually-hidden">: ${word}</span>`), word);
  }
  assert.ok(!html.includes('Optional'));
  assert.match(html, /class="btn btn-primary btn-sm" data-open-tab="library" aria-label="Fix A folder to save songs in">Fix/);
  assert.match(html, /class="btn btn-ghost btn-sm" data-open-tab="lastfm" aria-label="Set up Radio and Last.fm">Set up/);
  assert.match(html, /aria-label="Turn on Notifications">Turn on/);
  assert.match(html, /aria-label="Open Music server">Open/);
});

test('the AcoustID row that asks for Connect draws the Connect button instead of the fix', () => {
  const p = page(status([row({ id: 'songCheck', title: 'Song check account (AcoustID)', state: 'bad', fix: { tab: 'checks/acoustid-account', label: 'Fix' }, action: 'acoustidConnect' })]));
  p.context.renderSetupChecklist();
  assert.match(p.holder.innerHTML, /<button type="button" class="btn btn-primary btn-sm" data-acoustid="connect">Connect AcoustID<\/button>/);
  assert.ok(!p.holder.innerHTML.includes('data-open-tab'));
});

test('the summary shows the meter, and leaves it out while any step is being checked', () => {
  const done = page(status([row()], { done: 2, required: 3, checking: 0 }));
  done.context.renderSetupChecklist();
  assert.match(done.summary.innerHTML, /role="img" aria-label="2 of 3 required steps done"><span style="width:67%">/);
  const checking = page(status([row({ state: 'pending' })], { checking: 1, text: 'Checking setup…' }));
  checking.context.renderSetupChecklist();
  assert.ok(!checking.summary.innerHTML.includes('setup-meter'));
  assert.match(checking.summary.innerHTML, /Checking setup…/);
});

test('the fold opens while a required step is missing and is closed, once, when none is', () => {
  const missing = page(status([row({ state: 'bad' })], { missing: 1 }));
  missing.context.renderSetupChecklist();
  assert.deepEqual(missing.calls.open.map(([, should]) => should), [true]);
  assert.equal(missing.calls.close.length, 0);
  assert.ok(missing.wrap.classes.has('needs-attention'));
  const warned = page(status([row({ id: 'musicServer', required: true, state: 'warn', fix: { tab: 'subsonic', label: 'Fix' } })], { missing: 0, text: '1 step needs attention.' }));
  warned.context.renderSetupChecklist();
  assert.deepEqual(warned.calls.open.map(([, should]) => should), [true]);
  assert.equal(warned.calls.close.length, 0);
  assert.ok(warned.wrap.classes.has('needs-attention'));
  assert.match(warned.holder.innerHTML, /<span class="visually-hidden">: Needs attention<\/span>/);
  const fine = page(status([row()], { missing: 0, text: 'Setup complete. Point your music apps at the address below.' }));
  fine.context.renderSetupChecklist();
  assert.equal(fine.calls.close.length, 1);
  assert.equal(fine.calls.open.length, 0);
  assert.ok(!fine.wrap.classes.has('needs-attention'));
});

test('the sidebar flag follows any missing required row on its page, skips unresolved tabs, and clears', () => {
  const p = page(status([
    row({ state: 'ok', fix: { tab: 'downloads/download-sources', label: 'Open' }, id: 'a' }),
    row({ state: 'bad', fix: { tab: 'downloads/download-sources', label: 'Fix' }, id: 'b' }),
    row({ state: 'bad', fix: { tab: 'nowhere', label: 'Fix' }, id: 'c' }),
    row({ state: 'bad', required: false, fix: { tab: 'library', label: 'Fix' }, id: 'd' }),
  ]));
  p.context.renderSetupChecklist();
  assert.ok(p.flags.get('downloads').flag, 'two rows on one page: the bad one flags it');
  assert.equal(p.flags.get('library').flag, null, 'an optional row never flags');
  assert.equal(p.flags.get('status').flag, null, 'an unresolved tab flags nothing');
  assert.match(p.flags.get('downloads').flag.innerHTML, /\(needs setting up\)/);
  assert.equal(p.flags.get('downloads').flag.dataset.setup, '1');
  vm.runInContext('lastStatus = ' + JSON.stringify(status([row({ state: 'ok' })])), p.context);
  p.context.renderSetupChecklist();
  assert.equal(p.flags.get('downloads').flag, null, 'fixed: the flag is gone');
});

test('before the first read the summary says it is checking; an older server hides the checklist', () => {
  const before = page(null);
  before.context.renderSetupChecklist();
  assert.equal(before.holder.innerHTML, '');
  assert.match(before.summary.innerHTML, /Checking setup…/);
  assert.ok(!before.summary.innerHTML.includes('setup-meter'));
  assert.equal(before.wrap.hidden, false);
  const older = page({ services: {} });
  older.context.renderSetupChecklist();
  assert.equal(older.wrap.hidden, true);
  assert.equal(older.calls.open.length + older.calls.close.length, 0);
});

test('a press on a checklist button holds the redraw until the press ends', () => {
  const p = page(status([row({ title: 'One' })]));
  p.context.renderSetupChecklist();
  const first = p.holder.innerHTML;
  p.holder.listeners.pointerdown();
  vm.runInContext('lastStatus = ' + JSON.stringify(status([row({ title: 'Two' })])), p.context);
  p.context.renderSetupChecklist();
  assert.equal(p.holder.innerHTML, first, 'the pressed button stays');
  p.docListeners.pointerup();
  p.context.later();
  assert.ok(p.holder.innerHTML.includes('Two'));
});

test('the old JS row code and its words are gone', () => {
  for (const gone of ['function heartSourceReachable', 'function acoustIdSetupRow', "optional: 'Optional'", 'A library folder Octo can write to']) {
    assert.ok(!admin.includes(gone), gone);
  }
});
