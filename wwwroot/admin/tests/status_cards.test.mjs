// The service cards on Status: the dot, hidden label, words and button from the server's
// state and fix; the Soulseek card waiting on a restart; Mornye's off card; the numbered
// reads; the update notice; and the static titles and feet in the page.
//
//   node --test wwwroot/admin/tests/status_cards.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function slice(from, to) {
  const start = admin.indexOf(from);
  const end = admin.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is in admin.js`);
  return admin.slice(start, end);
}

const errorsBlock = slice('// ── Errors', '// ── end Errors');
const readBlock = slice('// Reads are numbered: a read draws only when', 'function setStatusBadge(');
const cardBlock = slice('function setStatusBadge(', '// What a blank AcoustID application key means');
const mornyeBlock = slice('const MORNYE_OFF_PROBE =', '// Whether the Notifications page shows');

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

const SERVICES = ['octo', 'navidrome', 'slskd', 'mornye', 'lidarr', 'ytDlpShim', 'sonic', 'lastfm', 'catalog'];
const TITLES = { octo: 'Octo', navidrome: 'Music server', slskd: 'Soulseek', mornye: 'Mornye', lidarr: 'Lidarr', ytDlpShim: 'YouTube downloader', sonic: 'Sound analysis', lastfm: 'Last.fm', catalog: 'Music catalog' };

function makeCard(svc) {
  const parts = {
    '.status-dot': { className: 'status-dot pending' },
    '.status-card-body': { textContent: 'Checking…' },
    '.status-card-state': { textContent: 'Checking' },
    '.status-card-action': { hidden: true, textContent: '', className: '', dataset: {}, attrs: {}, setAttribute(name, value) { this.attrs[name] = value; } },
    '.status-card-title': { textContent: TITLES[svc] },
  };
  const classes = new Set();
  return { svc, parts, classes, classList: {
    toggle: (name, on) => { on ? classes.add(name) : classes.delete(name); },
    add: name => classes.add(name),
    remove: (...names) => names.forEach(name => classes.delete(name)),
  }, querySelector: selector => parts[selector] ?? null };
}

function world({ settings = null, replies = [] } = {}) {
  const cards = new Map(SERVICES.map(svc => [svc, makeCard(svc)]));
  const badge = { className: '', textContent: '', attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, removeAttribute(k) { delete this.attrs[k]; } };
  const notice = { hidden: true };
  const calls = { drawn: [], rendered: [] };
  const pending = [];
  const context = {
    console: { warn() {} },
    escapeHtml,
    icon: name => `<i class="${name}"></i>`,
    currentSettings: settings,
    lastStatus: null,
    statusBadge: badge,
    statusLastChecked: { textContent: '' },
    document: {
      querySelector: selector => cards.get(/data-svc="(\w+)"/.exec(selector)?.[1]) ?? null,
      querySelectorAll: () => [...cards.values()],
      getElementById: id => (id === 'octo-updated' ? notice : id === 'octo-updated-reload' ? { addEventListener() {} } : null),
    },
    location: { reload() {} },
    renderLidarrFollows() {}, renderDownloadChecks: lines => calls.rendered.push(lines), renderAcoustIdKeyHelp() {},
    renderSourceUse() {}, syncHeartSourcePaused() {},
    renderAcoustIdNeeds() {}, renderAcoustIdLink() {}, setCrashesBadge() {}, renderSetupChecklist() {}, renderOctoAddresses() {}, detectFamily() {}, syncFetchedEmpty() {},
    api: () => new Promise((resolve, reject) => pending.push({ resolve, reject })),
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  context.api = () => new Promise((resolve, reject) => pending.push({ resolve, reject }));
  vm.runInContext(mornyeBlock, context);
  vm.runInContext(cardBlock, context);
  vm.runInContext(readBlock, context);
  return { context, cards, badge, notice, pending, calls };
}

const reply = (body, ok = true) => ({ ok, status: ok ? 200 : 500, json: async () => body, text: async () => JSON.stringify(body) });
const probe = (extra = {}) => ({ ok: true, state: 'ok', detail: 'Fine.', fix: null, ...extra });
const tick = () => new Promise(resolve => setImmediate(resolve));

test('a card shows the server detail, its dot, its hidden label and its button', () => {
  const w = world();
  const set = (svc, p) => w.context.setStatusCard(svc, p);
  set('navidrome', probe({ ok: false, state: 'bad', detail: "Octo can't reach Navidrome at http://x. Check the address on Music server.", fix: { tab: 'subsonic', label: 'Fix' } }));
  const card = w.cards.get('navidrome');
  assert.equal(card.parts['.status-card-body'].textContent, "Octo can't reach Navidrome at http://x. Check the address on Music server.");
  assert.equal(card.parts['.status-dot'].className, 'status-dot bad');
  assert.equal(card.parts['.status-card-state'].textContent, 'Needs attention');
  const button = card.parts['.status-card-action'];
  assert.equal(button.hidden, false);
  assert.equal(button.textContent, 'Fix');
  assert.equal(button.dataset.openTab, 'subsonic');
  assert.equal(button.attrs['aria-label'], 'Fix Music server');
  assert.match(button.className, /btn-primary/);
  assert.ok(card.classes.has('bad'));

  set('lidarr', probe({ ok: true, state: 'off', detail: 'Not set up.', fix: { tab: 'lidarr', label: 'Set up' } }));
  assert.equal(w.cards.get('lidarr').parts['.status-card-state'].textContent, 'Not set up');
  assert.match(w.cards.get('lidarr').parts['.status-card-action'].className, /btn-ghost/);
  set('slskd', probe({ state: 'off', detail: 'Off.', fix: { tab: 'soulseek/use-soulseek', label: 'Turn on' } }));
  assert.equal(w.cards.get('slskd').parts['.status-card-state'].textContent, 'Off');
  set('lastfm', probe({ state: 'warn', detail: 'Refused.', fix: { tab: 'lastfm', label: 'Fix' } }));
  assert.equal(w.cards.get('lastfm').parts['.status-card-state'].textContent, 'Recommended');
  set('navidrome', probe({ ok: true, warning: true, state: 'warn', detail: 'Other server.', fix: { tab: 'subsonic', label: 'Fix' } }));
  assert.equal(w.cards.get('navidrome').parts['.status-card-state'].textContent, 'Needs attention');
  set('catalog', probe());
  assert.equal(w.cards.get('catalog').parts['.status-card-action'].hidden, true, 'no fix, no button');
  assert.equal(w.cards.get('catalog').parts['.status-card-state'].textContent, 'Done');
});

test("a Soulseek card waiting on a restart says so, in the server's words, with no button", () => {
  const w = world();
  w.context.setStatusCard('slskd', probe({ ok: true, state: 'warn', pendingRestart: true, detail: 'Soulseek is switched on. Restart Octo to start it.', fix: null }));
  const card = w.cards.get('slskd');
  assert.equal(card.parts['.status-card-body'].textContent, 'Soulseek is switched on. Restart Octo to start it.');
  assert.equal(card.parts['.status-dot'].className, 'status-dot warn');
  assert.equal(card.parts['.status-card-state'].textContent, 'Restart needed');
  assert.equal(card.parts['.status-card-action'].hidden, true);
});

test("Mornye's card: Pass Mornye's check when it can be passed; off, it reads the saved address", () => {
  const w = world();
  w.context.setStatusCard('mornye', { ok: true, warning: true, detail: 'Check paused', action: 'pass' });
  const button = w.cards.get('mornye').parts['.status-card-action'];
  assert.equal(button.hidden, false);
  assert.equal(button.textContent, "Pass Mornye's check");
  assert.equal(button.dataset.openTab, 'spotiflac');
  const octo = { ok: true, detail: 'Octo is responding' };
  const cards = settings => vm.runInContext('(s) => { currentSettings = s; return statusCards({ octo: ' + JSON.stringify(octo) + ', services: {} }); }', w.context)(settings);
  const noAddress = cards({ Spotiflac: { Url: '  ' } }).at(-1);
  assert.deepEqual(JSON.parse(JSON.stringify(noAddress)), ['mornye', { ok: true, configured: false, warning: false, state: 'off', detail: 'Not set up.', fix: { tab: 'spotiflac', label: 'Set up' } }]);
  const saved = cards({ Spotiflac: { Url: 'http://mornye:8080' } }).at(-1);
  assert.deepEqual(JSON.parse(JSON.stringify(saved)), ['mornye', { ok: true, configured: false, warning: false, state: 'off', detail: 'Off.', fix: { tab: 'spotiflac', label: 'Turn on' } }]);
});

test('a probe with no state keeps the old tone rule', () => {
  const w = world();
  w.context.setStatusCard('octo', { ok: true, detail: 'Octo is responding' });
  assert.equal(w.cards.get('octo').parts['.status-dot'].className, 'status-dot ok');
  w.context.setStatusCard('octo', { ok: true, warning: true, detail: 'x' });
  assert.equal(w.cards.get('octo').parts['.status-dot'].className, 'status-dot warn');
  w.context.setStatusCard('octo', { ok: false, detail: 'x' });
  assert.equal(w.cards.get('octo').parts['.status-dot'].className, 'status-dot bad');
});

test('reads are numbered: a slow older read never draws over a newer one', async () => {
  const w = world();
  const slow = w.context.refreshStatus();
  const fast = w.context.refreshStatus();
  w.pending[1].resolve(reply({ octo: probe({ detail: 'newer' }), services: {}, downloads: [] }));
  await fast;
  w.pending[0].resolve(reply({ octo: probe({ detail: 'older' }), services: {}, downloads: [] }));
  await slow;
  assert.equal(w.cards.get('octo').parts['.status-card-body'].textContent, 'newer');
});

test('an older failure never paints the cards down after a newer success', async () => {
  const w = world();
  const old = w.context.refreshStatus();
  const fresh = w.context.refreshStatus();
  w.pending[1].resolve(reply({ octo: probe({ detail: 'fine' }), services: {}, downloads: [] }));
  await fresh;
  w.pending[0].reject(Object.assign(new TypeError('Failed to fetch'), { noAnswer: true }));
  await old;
  assert.equal(w.cards.get('octo').parts['.status-card-body'].textContent, 'fine');
});

test('a failed read says why in words: no answer, the server\'s words, or the fallback', async () => {
  const noAnswer = world();
  const one = noAnswer.context.refreshStatus();
  noAnswer.pending[0].reject(Object.assign(new TypeError('Failed to fetch'), { noAnswer: true }));
  await one;
  assert.equal(noAnswer.cards.get('octo').parts['.status-card-body'].textContent, vm.runInContext('NO_ANSWER', noAnswer.context));
  assert.equal(noAnswer.cards.get('octo').parts['.status-card-action'].hidden, true);
  assert.equal(noAnswer.badge.textContent, '!');

  const engine = world();
  const two = engine.context.refreshStatus();
  engine.pending[0].resolve(reply({ error: 'HTTP 500 Internal Server Error' }, false));
  await two;
  assert.equal(engine.cards.get('navidrome').parts['.status-card-body'].textContent, "Couldn't read Octo's status. Try Refresh.");

  const said = world();
  const three = said.context.refreshStatus();
  said.pending[0].resolve(reply({ error: 'Octo is starting.' }, false));
  await three;
  assert.equal(said.cards.get('octo').parts['.status-card-body'].textContent, 'Octo is starting.');
});

test('the badge counts the probes that are not ok, and an off service does not count', async () => {
  const w = world();
  const read = w.context.refreshStatus();
  w.pending[0].resolve(reply({ octo: probe(), services: { navidrome: probe({ ok: false, state: 'bad' }), lidarr: probe({ state: 'off' }) }, downloads: [] }));
  await read;
  assert.equal(w.badge.textContent, '1');

  const warned = world();
  const readWarn = warned.context.refreshStatus();
  warned.pending[0].resolve(reply({ octo: probe(), services: { navidrome: probe({ ok: true, warning: true, state: 'warn' }), lidarr: probe({ state: 'off' }) }, downloads: [] }));
  await readWarn;
  assert.equal(warned.badge.textContent, '1');
});

test('Octo was updated: the first read sets the version, a later different one shows the notice', async () => {
  const w = world();
  const body = version => reply({ octo: probe(), services: {}, downloads: [], ...(version ? { version } : {}) });
  const first = w.context.refreshStatus();
  w.pending[0].resolve(body('2026.12.01'));
  await first;
  assert.equal(w.notice.hidden, true);
  const same = w.context.refreshStatus();
  w.pending[1].resolve(body('2026.12.01'));
  await same;
  assert.equal(w.notice.hidden, true);
  const none = w.context.refreshStatus();
  w.pending[2].resolve(body(null));
  await none;
  assert.equal(w.notice.hidden, true, 'no version never shows it');
  const later = w.context.refreshStatus();
  w.pending[3].resolve(body('2026.12.05'));
  await later;
  assert.equal(w.notice.hidden, false);
  assert.match(html, /<span>Octo was updated\. Reload this page\.<\/span>/);
  assert.match(html, /id="octo-updated-reload">Reload<\/button>/);
});

test('the page has the nine cards with their titles and feet, and no Optional foot or old button', () => {
  const grid = html.slice(html.indexOf('id="status-grid"'), html.indexOf('class="status-meta"'));
  for (const svc of SERVICES) {
    const card = grid.slice(grid.indexOf(`data-svc="${svc}"`));
    assert.match(card.slice(0, card.indexOf('</article>')), new RegExp(`status-card-title">${TITLES[svc]}</span>`), svc);
    assert.match(card.slice(0, card.indexOf('</article>')), /class="status-card-actions"><span class="status-card-state visually-hidden">Checking<\/span><button type="button" class="btn btn-sm status-card-action" hidden><\/button><\/div>/, svc);
  }
  const feet = [...grid.matchAll(/status-card-foot">([^<]*)</g)].map(m => m[1]);
  assert.deepEqual(feet, ['This server', 'Your music library', 'slskd, downloads on heart', "Songs Soulseek doesn't have", 'Whole albums', 'yt-dlp shim, songs from YouTube', 'octo-sonic, sounds alike and transitions', 'Radio and scrobbling', 'Albums, artists and song details']);
  assert.ok(!html.includes('data-status-action'));
  assert.ok(!admin.includes('data-status-action'));
});

test('the covers say what a click does', () => {
  assert.ok(admin.includes("'Coloring the dashboard'"));
  assert.ok(admin.includes('`Color the dashboard from ${s.title}'));
  assert.ok(!admin.includes('Light the page with'));
  assert.ok(html.includes('Pick a cover to color the dashboard.'));
});
