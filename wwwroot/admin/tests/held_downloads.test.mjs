// Runs two blocks of admin.js against scripted fakes of the page and the admin API: the Status
// page's downloads card (the part between `function renderDownloadChecks` and the status refresh
// button's listener), and a held In progress card's Keep anyway menu (between `const ACQ_MENUS`
// and the Fetched songs log).
//
//   node --test wwwroot/admin/tests/held_downloads.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

// The request helpers of admin.js's Errors block, run on their own, for the blocks sliced below.
const errorHelpers2c = (() => {
  const start = source.indexOf('// ── Errors');
  const end = source.indexOf('// ── end Errors');
  assert.ok(start > 0 && end > start, 'the Errors block is in admin.js');
  return vm.runInNewContext(`${source.slice(start, end)}\n({ NO_ANSWER, failure, serverWords, failureWords, peopleText });`, { console: { warn() {} } });
})();

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const checksBlock = slice('function renderDownloadChecks(lines)', "document.getElementById('status-refresh')");
const errorsBlock = slice('// ── Errors', '// ── end Errors');
const menusBlock = slice('const ACQ_MENUS = {', '// Fetched songs: the log folds under the row');
const actionsBlock = slice('function acqActions(a) {', 'function acqLog(a) {');
const keyHelpBlock = slice('const ACOUSTID_KEY_HELP = {', '// The downloads card: what');
const inProgressBlock = slice('const ACQ_LABELS = {', 'async function loadFetched(');
const importKeyBlock = slice('function renderImportKeyLine(key, t)', 'function renderTrickle()');

function element(extra = {}) {
  return {
    hidden: false,
    innerHTML: '',
    checked: false,
    disabled: false,
    dataset: {},
    addEventListener() {},
    closest() { return null; },
    querySelector() { return null; },
    ...extra,
  };
}

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

// The downloads card's block, with the settings save answered by `reply`.
function checksPage(reply = { status: 200, body: { ok: true } }) {
  const wrap = element({ hidden: true });
  const list = element();
  const settingsBox = element();
  const calls = { posts: [], refreshed: 0, notes: [] };
  const context = {
    document: {
      getElementById: id => ({ 'download-checks': wrap, 'download-checks-list': list }[id] ?? null),
      querySelectorAll: selector => (selector === '[name="Soulseek.VerifyDownloads"]' ? [settingsBox] : []),
    },
    api: async (url, options = {}) => {
      calls.posts.push({ url, method: options.method, body: JSON.parse(options.body) });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    note: (anchor, message, kind) => calls.notes.push({ message, kind }),
    refreshStatus: async () => { calls.refreshed += 1; },
    currentSettings: { Soulseek: { VerifyDownloads: false, MinMatchScore: 85 } },
    ...errorHelpers2c,
  };
  vm.createContext(context);
  vm.runInContext(checksBlock, context);
  return { context, wrap, list, settingsBox, calls };
}

const VERIFICATION_OFF = {
  id: 'verificationOff',
  text: 'Octo is not checking imported downloads by their sound. Turn it on',
  warning: true,
  turnOn: 'Soulseek.VerifyDownloads',
};

// One block run against a page of these elements, by id.
function blockPage(block, elements) {
  const context = {
    document: { getElementById: id => elements[id] ?? null },
    impEl: id => elements[id] ?? null,
    escapeHtml,
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return context;
}

test('the AcoustID application key setting says what a blank key means on this server', () => {
  const help = element({ textContent: 'the page\'s own words' });
  const disclosure = element({ open: false });
  const page = blockPage(keyHelpBlock, { 'acoustid-key-help': help, 'acoustid-own-app': disclosure });
  page.renderAcoustIdKeyHelp(undefined);
  assert.equal(help.textContent, 'the page\'s own words', 'an older server says nothing of it');
  page.renderAcoustIdKeyHelp(true);
  assert.ok(help.textContent.startsWith('Left blank, Octo uses its own application key'));
  assert.equal(disclosure.open, false, 'folded while Octo brings its own key');
  page.renderAcoustIdKeyHelp(false);
  assert.ok(help.textContent.includes('built without Octo\'s own application key, so AcoustID is off until you add one'));
  assert.ok(!help.textContent.includes('uses its own application key'));
  assert.equal(disclosure.open, true, 'open where the key must be added');
});

test('while songs wait on Octo\'s own AcoustID key the import card says the pace, with no link to register anything', () => {
  const line = element({ hidden: true });
  const page = blockPage(importKeyBlock, { 'imp-acoustid-key': line });
  const key = { text: 'Octo checks these songs with AcoustID one every 20 seconds, after hearts and plays' };
  page.renderImportKeyLine(key, { queued: 3, downloading: 0 });
  assert.equal(line.hidden, false);
  assert.equal(line.innerHTML, 'Octo checks these songs with AcoustID one every 20 seconds, after hearts and plays.');
  page.renderImportKeyLine({ ...key, link: 'https://acoustid.org/new-application' }, { queued: 3, downloading: 0 });
  assert.ok(!line.innerHTML.includes('href'), 'an older server\'s link is not shown');
  page.renderImportKeyLine(key, { queued: 0, downloading: 0 });
  assert.equal(line.hidden, true, 'nothing waits, nothing to say');
  page.renderImportKeyLine(undefined, { queued: 3, downloading: 1 });
  assert.equal(line.hidden, true, 'a key of their own, or AcoustID off');
});

test('the downloads card shows each line, and the verification line carries its switch', () => {
  const page = checksPage();
  page.context.renderDownloadChecks([
    VERIFICATION_OFF,
    { id: 'acoustIdHolds', text: 'AcoustID is off: Octo checks what played against the catalog\'s own clip of each song, and keeps a copy only when it is the very master you played', warning: false },
  ]);
  assert.equal(page.wrap.hidden, false);
  assert.ok(page.list.innerHTML.includes('Octo is not checking imported downloads by their sound. Turn it on'));
  assert.ok(page.list.innerHTML.includes('data-turn-on="Soulseek.VerifyDownloads"'));
  assert.ok(page.list.innerHTML.includes('AcoustID is off: Octo checks what played'));
  assert.equal(page.list.innerHTML.match(/data-turn-on=/g).length, 1, 'only the verification line has a switch');
  assert.ok(page.list.innerHTML.includes('is-warning'));

  page.context.renderDownloadChecks([]);
  assert.equal(page.wrap.hidden, true, 'nothing to say hides the card');
});

test('the switch saves verification on, as the Verify downloads card does, then reads the status again', async () => {
  const page = checksPage();
  const input = element({ checked: true, dataset: { turnOn: 'Soulseek.VerifyDownloads' } });
  await page.context.turnOnDownloadCheck(input);
  assert.deepEqual(page.calls.posts, [
    { url: '/api/admin/settings', method: 'POST', body: { Soulseek: { VerifyDownloads: true } } },
  ]);
  assert.equal(page.calls.refreshed, 1);
  assert.equal(page.settingsBox.checked, true, "the settings page's switch says the same");
  assert.equal(vm.runInContext('currentSettings.Soulseek.VerifyDownloads', page.context), true);
  assert.equal(vm.runInContext('currentSettings.Soulseek.MinMatchScore', page.context), 85, 'the rest kept');
});

test('a refused save puts the switch back and says why', async () => {
  const page = checksPage({ status: 409, body: { error: 'settings.json is not valid JSON.' } });
  const input = element({ checked: true, dataset: { turnOn: 'Soulseek.VerifyDownloads' } });
  await page.context.turnOnDownloadCheck(input);
  assert.equal(input.checked, false);
  assert.equal(input.disabled, false);
  assert.equal(page.calls.refreshed, 0);
  assert.deepEqual(page.calls.notes, [{ message: 'Not saved: settings.json is not valid JSON.', kind: 'error' }]);
});

// The line above the In progress list that says what a Keep or a Remove did, its words, and
// whether it shows them.
function saidLine(shown = false) {
  const words = { textContent: '' };
  const on = new Set(shown ? ['on'] : []);
  return element({
    words,
    shown: () => on.has('on'),
    classList: { contains: name => on.has(name), toggle: (name, set) => { if (set) on.add(name); else on.delete(name); } },
    querySelector: () => words,
    scrollIntoView() {},
  });
}

// The menus' block, signed in as admin. `answers` maps a path to its reply ({status, body}, or a
// promise of one); every call is recorded, and `timers` holds what the page put off.
function menusPage(answers) {
  const bodies = [];
  const said = saidLine();
  const timers = [];
  const calls = { fetches: [], reloads: 0 };
  const context = {
    document: {
      getElementById: id => (id === 'acq-said' ? said : element()),
      querySelectorAll: selector => (selector === '[data-acq-menu-body]' ? bodies : []),
    },
    signedInAs: 'admin',
    setTimeout: run => timers.push(run),
    clearTimeout: () => {},
    parityFetch: async (path, options = {}, holder) => {
      assert.ok(holder, 'a holder for the sign-in to answer in');
      calls.fetches.push({ path, method: options.method || 'GET', body: options.body ? JSON.parse(options.body) : null });
      const reply = await (answers[path.split('?')[0]] ?? { status: 404, body: { error: 'not here' } });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    parityJson: body => ({ method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
    console: { warn() {} },
    loadAcquisitions: async () => { calls.reloads += 1; },
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    stateBlock: (kind, message) => `<div class="state state-${kind}">${escapeHtml(message)}</div>`,
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  vm.runInContext(menusBlock, context);
  // The page as drawn: one open menu's details and its body.
  const open = (kind, key) => {
    const body = element({ dataset: { acqMenuBody: kind, acqKey: key } });
    bodies.push(body);
    const details = element({ open: true, dataset: { acqMenu: kind, acqKey: key }, querySelector: () => body });
    return { details, body };
  };
  const pick = (kind, key, token, body, label) =>
    context.acqMenuAct(element({ dataset: { acqAct: kind, acqKey: key, acqToken: token, acqLabel: label }, closest: () => body }));
  return { context, calls, open, pick, said, timers };
}

// A holder menu's person as the server lists them: the label it shows and the token that names
// them back.
const holder = (label, token) => ({ label, token });

const settle = () => new Promise(resolve => setImmediate(resolve));

test('a held row offers Keep anyway, and Keep these anyway for two or more held tracks', () => {
  const { context } = menusPage({});
  const song = context.acqHeldMenus({ key: 'soulseek:help', keepAnyway: true });
  assert.ok(song.includes('>Keep anyway<'));
  const one = context.acqHeldMenus({ key: 'soulseek:album', keepAnyway: true, heldTracks: 1 });
  assert.ok(one.includes('>Keep anyway<'), "one held track's note already says keep it anyway");
  const album = context.acqHeldMenus({ key: 'soulseek:album', keepAnyway: true, heldTracks: 3 });
  assert.ok(album.includes('>Keep these anyway<'));
  assert.equal(context.acqHeldMenus({ key: 'soulseek:angel' }), '', 'nothing held offers nothing');
});

test('nothing offers to stop waiting for Lidarr, whatever a row carries', () => {
  const { context } = menusPage({});
  assert.equal(context.acqHeldMenus({ key: 'soulseek:teardrop', stopWaiting: true }), '');
  assert.ok(!menusBlock.includes('Stop waiting'), 'no words of it are left in the menus');
  assert.ok(!source.includes('/api/admin/acquisitions/stop-waiting'), 'no call of it is left in admin.js');
});

test('the holder menu reads who may keep, and a person picked keeps for them by their token', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': {
      status: 200,
      body: { key: 'soulseek:help', keepers: [holder('alice', 'token-a'), holder('bob', 'token-b')] },
    },
    '/api/admin/acquisitions/keep': { status: 200, body: { status: 'ok' } },
  });
  const { details, body } = page.open('keep', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  assert.deepEqual(page.calls.fetches, [
    { path: '/api/admin/acquisitions/holders?key=soulseek%3Ahelp', method: 'GET', body: null },
  ]);
  assert.ok(body.innerHTML.includes('Whose copy to keep'));
  assert.ok(body.innerHTML.includes('>alice<') && body.innerHTML.includes('>bob<'));
  assert.ok(body.innerHTML.includes('data-acq-token="token-b"'));

  // A redraw of the open menu opens it again; nothing new is read.
  page.context.acqMenuToggled(details);
  await settle();
  assert.equal(page.calls.fetches.length, 1);

  await page.pick('keep', 'soulseek:help', 'token-b', body);
  assert.deepEqual(page.calls.fetches[1], {
    path: '/api/admin/acquisitions/keep',
    method: 'POST',
    body: { key: 'soulseek:help', token: 'token-b' },
  });
  assert.equal(page.calls.reloads, 1, 'the list is drawn again');
  assert.equal(page.context.acqMenuMarkup('soulseek:help', 'keep', 'Keep anyway').includes(' open'), false, 'the menu closes once kept');
});

test('with Show who asked off the menu names nobody: it shows the labels the server gives', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': {
      status: 200,
      body: { keepers: [holder('Listener 1', 'token-a'), holder('Listener 2', 'token-b')] },
    },
  });
  const { details, body } = page.open('keep', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  assert.ok(body.innerHTML.includes('>Listener 1<') && body.innerHTML.includes('>Listener 2<'));
  assert.ok(!body.innerHTML.includes('alice') && !body.innerHTML.includes('bob'));
});

test('a refused keep shows its words in the menu, which stays open', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { keepers: [holder('alice', 'token-a')] } },
    '/api/admin/acquisitions/keep': { status: 409, body: { error: 'Nothing is waiting to be kept' } },
  });
  const { details, body } = page.open('keep', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  await page.pick('keep', 'soulseek:help', 'token-a', body, 'alice');
  const redrawn = page.context.acqMenuMarkup('soulseek:help', 'keep', 'Keep anyway');
  assert.ok(redrawn.includes(' open'));
  assert.ok(redrawn.includes('>alice<') && redrawn.includes('Octo has nothing left to keep for alice.'), redrawn);
  assert.ok(!redrawn.includes('Nothing is waiting to be kept'), 'never beside a name that can be picked');
});

test('a refusal says nothing is left for the person picked, and any other one keeps its own words', async () => {
  const shown = async (label, error) => {
    const page = menusPage({
      '/api/admin/acquisitions/holders': { status: 200, body: { removers: [holder(label, 'token-a')] } },
      '/api/admin/acquisitions/remove': { status: 409, body: { error } },
    });
    page.context.askConfirm = async () => true;
    const { details, body } = page.open('remove', 'soulseek:help');
    page.context.acqMenuToggled(details);
    await settle();
    await page.pick('remove', 'soulseek:help', 'token-a', body, label);
    return page.context.acqMenuMarkup('soulseek:help', 'remove', 'Remove');
  };
  assert.ok((await shown('alice', 'Nothing to remove')).includes('<span>Octo has nothing left to remove for alice.</span>'));
  assert.ok((await shown('Admin', 'Nothing to remove')).includes('<span>Octo has nothing left to remove for you.</span>'));
  assert.ok((await shown('alice', 'Name the person whose download to remove')).includes('<span>Name the person whose download to remove</span>'));
});

test('an album row offers no Find songs in any state; a song row does', () => {
  const context = { escapeHtml, icon: name => `<svg data-icon="${name}"></svg>`, dlogIsOpen: () => false, acqHeldMenus: () => '' };
  vm.createContext(context);
  vm.runInContext(actionsBlock, context);
  const song = context.acqActions({ key: 'soulseek:help', kind: 'download', state: 'done', title: 'Help!' });
  assert.ok(song.includes('data-find-id="soulseek:help"'));
  assert.ok(song.includes('data-dlog-toggle="soulseek:help"'));
  const landed = context.acqActions({ key: 'soulseek:help-album', kind: 'album', state: 'done' });
  assert.ok(!landed.includes('data-find-id'), 'a landed album row is still no one song');
  assert.ok(landed.includes('data-dlog-toggle="soulseek:help-album"'), 'its log stays');
  const older = context.acqActions({ key: 'soulseek:help-album', kind: 'download', heldTracks: 2 });
  assert.ok(!older.includes('data-find-id'), 'an older server marks an album row by its held tracks');
});

// The In progress list drawn from `rows` as the admin API answers them, with the cards' real
// actions and Keep anyway menus. Answers each card's markup by its title.
async function inProgress(rows, said = saidLine()) {
  const wrap = element({ hidden: true });
  const list = element();
  const context = {
    document: {
      getElementById: id => ({ 'acq-wrap': wrap, 'acq-list': list, 'acq-said': said }[id] ?? null),
      querySelector: () => null,
      querySelectorAll: () => [],
    },
    api: async () => ({ ok: true, json: async () => ({ acquisitions: rows }) }),
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    stateBlock: (kind, message) => `<div class="state state-${kind}">${escapeHtml(message)}</div>`,
    relTime: () => 'just now',
    fmtSize: () => '',
    dlogFocusKey: () => null,
    dlogIsOpen: () => false,
    dlogAfterRender: () => {},
    acqLog: () => '',
    loadFetched: () => {},
    setTimeout: () => 0,
    clearTimeout: () => {},
  };
  vm.createContext(context);
  for (const block of [menusBlock, actionsBlock, inProgressBlock]) vm.runInContext(block, context);
  await context.loadAcquisitions();
  const cards = list.innerHTML.split('<div class="acq-card').slice(1);
  return { wrap, list, context, cards: Object.fromEntries(cards.map(card => [card.match(/class="dl-title">([^<]*)</)[1], card])) };
}

test('a press in the list is let finish before the list is drawn again', async () => {
  const on = {};
  const wrap = element({ hidden: true });
  const list = element({ addEventListener: (type, run) => { on[type] = run; } });
  const windowOn = {};
  let answered = 0;
  const timers = [];
  const context = {
    document: {
      getElementById: id => ({ 'acq-wrap': wrap, 'acq-list': list, 'acq-said': saidLine() }[id] ?? null),
      querySelector: () => null,
      querySelectorAll: () => [],
      addEventListener: (type, run) => { on[type] = run; },
    },
    addEventListener: (type, run) => { windowOn[type] = run; },
    api: async () => {
      answered += 1;
      return { ok: true, json: async () => ({ acquisitions: [{ id: 'a', key: 'soulseek:help', title: `Draw ${answered}`, state: 'searching' }] }) };
    },
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    stateBlock: () => '',
    relTime: () => 'just now',
    fmtSize: () => '',
    dlogFocusKey: () => null,
    dlogIsOpen: () => false,
    dlogAfterRender: () => {},
    acqLog: () => '',
    loadFetched: () => {},
    setTimeout: run => timers.push(run),
    clearTimeout: () => {},
  };
  vm.createContext(context);
  for (const block of [menusBlock, actionsBlock, inProgressBlock]) vm.runInContext(block, context);

  await context.loadAcquisitions();
  assert.ok(list.innerHTML.includes('Draw 1'));
  on.pointerdown({});
  await context.loadAcquisitions();
  assert.ok(list.innerHTML.includes('Draw 1'), 'the button under the press stays where it is');

  on.pointerup({});
  assert.ok(list.innerHTML.includes('Draw 1'), 'the click lands before the list is drawn again');
  for (const run of timers.splice(0)) await run();
  await settle();
  assert.ok(list.innerHTML.includes('Draw 3'), 'the put-off list is drawn once the press ends');

  on.pointerdown({});
  await context.loadAcquisitions();
  windowOn.blur({});
  for (const run of timers.splice(0)) await run();
  await settle();
  assert.ok(list.innerHTML.includes('Draw 5'), 'a press that ends away from the page ends too');

  on.pointerdown({});
  on.pointermove({ buttons: 1 });
  await context.loadAcquisitions();
  assert.ok(list.innerHTML.includes('Draw 5'), 'a press that moves is still under way');
  on.pointermove({ buttons: 0 });
  for (const run of timers.splice(0)) await run();
  await settle();
  assert.ok(list.innerHTML.includes('Draw 7'), 'a release outside the window is seen when the pointer is back');
});

test("a done row whose kept copy waits for Lidarr stays in progress with its line, and says Kept", async () => {
  const line = "Plays now; joins your library when Lidarr's download for this artist finishes";
  const { wrap, cards } = await inProgress([
    { id: 'a', key: 'soulseek:teardrop', title: 'Teardrop', state: 'done', waitsAside: true, note: line },
    { id: 'b', key: 'soulseek:angel', title: 'Angel', state: 'done' },
  ]);
  assert.equal(wrap.hidden, false);
  assert.deepEqual(Object.keys(cards), ['Teardrop'], 'a done row that waits for nothing is left to the log');
  assert.ok(cards.Teardrop.includes(`<div class="dl-sub acq-note">${escapeHtml(line)}</div>`), 'its line shows');
  assert.ok(cards.Teardrop.includes('<span class="dl-badge state">Kept</span>'));
});

test('every row that offers Keep anyway says Waiting with the quiet badge, whatever its state', async () => {
  const { cards } = await inProgress([
    { id: 'a', key: 'soulseek:yesterday', title: 'Yesterday', state: 'searching', keepAnyway: true, note: 'Waiting for AcoustID' },
    { id: 'b', key: 'soulseek:rubber-soul', title: 'Rubber Soul', kind: 'album', state: 'queued', keepAnyway: true, heldTracks: 2 },
    { id: 'c', key: 'soulseek:help', title: 'Help!', state: 'searching' },
  ]);
  for (const title of ['Yesterday', 'Rubber Soul']) {
    assert.ok(cards[title].includes('<span class="dl-badge waiting">Waiting</span>'), title);
    assert.ok(cards[title].includes('data-acq-menu="keep"'), `${title} draws its Keep anyway menu`);
  }
  assert.ok(cards['Help!'].includes('<span class="dl-badge state">Searching</span>'), 'nothing to keep: it still searches');
  assert.ok(!cards['Help!'].includes('data-acq-menu'));
});

test('a menu with nobody left says nothing waits', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { keepers: [] } },
  });
  const keep = page.open('keep', 'soulseek:help');
  page.context.acqMenuToggled(keep.details);
  await settle();
  assert.ok(keep.body.innerHTML.includes('Nothing is waiting to be kept'));
});

test('a removable row offers Remove, after Keep anyway when it offers that too', () => {
  const { context } = menusPage({});
  const both = context.acqHeldMenus({ key: 'soulseek:help', keepAnyway: true, removable: true });
  assert.ok(both.includes('>Keep anyway<') && both.includes('data-acq-menu="remove"') && both.includes('>Remove<'));
  assert.ok(both.indexOf('>Keep anyway<') < both.indexOf('>Remove<'), 'Keep anyway first');
  const alone = context.acqHeldMenus({ key: 'soulseek:help', removable: true });
  assert.ok(alone.includes('>Remove<') && !alone.includes('Keep'));
  assert.equal(context.acqHeldMenus({ key: 'soulseek:help' }), '');
});

test('the Remove question says what stops, by the kind of row, and for the person it is', () => {
  const { context } = menusPage({});
  assert.equal(context.acqRemoveWords({ kind: 'download', title: 'Teardrop' }, 'bob'), 'Octo stops getting Teardrop for bob.');
  assert.equal(
    context.acqRemoveWords({ kind: 'album', title: 'Mezzanine', album: 'Mezzanine' }, 'Listener 1'),
    'Octo stops getting Mezzanine for Listener 1.',
  );
  assert.equal(
    context.acqRemoveWords({ kind: 'album', album: 'Mezzanine', heldTracks: 1 }, 'bob'),
    'The song of Mezzanine that waits is deleted; songs already in their library stay.',
  );
  assert.equal(
    context.acqRemoveWords({ kind: 'album', album: 'Mezzanine', heldTracks: 3 }, 'bob'),
    'The 3 songs of Mezzanine that wait are deleted; songs already in their library stay.',
  );
});

test('the Remove question says you and your only for the admin signed in', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { removers: [holder('Admin', 'token-me')] } },
  });
  assert.equal(page.context.acqRemoveWords({ title: 'Teardrop' }, 'Admin'), 'Octo stops getting Teardrop for you.');
  assert.equal(
    page.context.acqRemoveWords({ kind: 'album', album: 'Mezzanine', heldTracks: 3 }, 'admin'),
    'The 3 songs of Mezzanine that wait are deleted; songs already in your library stay.',
  );
  let title = null;
  page.context.askConfirm = async asked => { title = asked; return false; };
  const { body } = page.open('remove', 'soulseek:help');
  await page.pick('remove', 'soulseek:help', 'token-me', body, 'Admin');
  assert.equal(title, 'Remove your download?');
  page.context.signedInAs = null;
  assert.equal(
    page.context.acqRemoveWords({ title: 'Teardrop' }, 'Admin'),
    'Octo stops getting Teardrop for Admin.',
    'signed in with the recovery code, the admin is nobody on the menu',
  );
});

test('while a person\'s Remove or Keep runs the menu says so with a spinner, and stops when it is over', async () => {
  for (const [kind, words] of [['remove', 'Removing for bob'], ['keep', 'Keeping for bob']]) {
    let answer;
    const page = menusPage({
      '/api/admin/acquisitions/holders': { status: 200, body: { keepers: [holder('bob', 'token-b')], removers: [holder('bob', 'token-b')] } },
      [`/api/admin/acquisitions/${kind}`]: new Promise(resolve => { answer = resolve; }),
    });
    page.context.askConfirm = async () => true;
    const { details, body } = page.open(kind, 'soulseek:help');
    page.context.acqMenuToggled(details);
    await settle();
    assert.ok(!body.innerHTML.includes('acq-busy'));
    const picked = page.pick(kind, 'soulseek:help', 'token-b', body, 'bob');
    await settle();
    assert.ok(body.innerHTML.includes(words) && body.innerHTML.includes('data-icon="i-circle-notch"'), body.innerHTML);
    assert.ok(body.innerHTML.includes(' disabled'), 'nobody can be picked meanwhile');
    answer({ status: 409, body: { error: 'Nothing to remove' } });
    await picked;
    const redrawn = page.context.acqMenuMarkup('soulseek:help', kind, 'x');
    assert.ok(!redrawn.includes('acq-busy') && !redrawn.includes(' disabled'));
  }
});

test('a finished Remove says whose song it removed, as plain words, and a refused one says nothing', async () => {
  const answers = {
    '/api/admin/acquisitions/holders': { status: 200, body: { removers: [holder('<b>bob</b>', 'token-b')] } },
    '/api/admin/acquisitions/remove': { status: 200, body: { status: 'ok' } },
  };
  const page = menusPage(answers);
  page.context.askConfirm = async () => true;
  vm.runInContext("acqRows.set('soulseek:help', { key: 'soulseek:help', kind: 'download', title: 'Help & <i>me</i>' })", page.context);
  const { details, body } = page.open('remove', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  await page.pick('remove', 'soulseek:help', 'token-b', body, '<b>bob</b>');
  assert.equal(page.said.shown(), true);
  assert.equal(page.said.words.textContent, 'Removed Help & <i>me</i> for <b>bob</b>.');
  assert.equal(page.said.innerHTML, '', 'names are written as text, never as markup');
  page.timers.forEach(run => run());
  assert.equal(page.said.shown(), false, 'it goes after a while');

  answers['/api/admin/acquisitions/remove'] = { status: 409, body: { error: 'Nothing to remove' } };
  const refused = menusPage(answers);
  refused.context.askConfirm = async () => true;
  const menu = refused.open('remove', 'soulseek:help');
  await refused.pick('remove', 'soulseek:help', 'token-b', menu.body, 'bob');
  assert.equal(refused.said.shown(), false);
});

test('a finished Keep says whose song it kept, in place of what a Remove said before it', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { keepers: [holder('bob', 'token-b')], removers: [holder('alice', 'token-a')] } },
    '/api/admin/acquisitions/keep': { status: 200, body: { status: 'ok' } },
    '/api/admin/acquisitions/remove': { status: 200, body: { status: 'ok' } },
  });
  page.context.askConfirm = async () => true;
  vm.runInContext("acqRows.set('soulseek:help', { key: 'soulseek:help', kind: 'download', title: 'Help!' })", page.context);
  const { body } = page.open('remove', 'soulseek:help');
  await page.pick('remove', 'soulseek:help', 'token-a', body, 'alice');
  assert.equal(page.said.words.textContent, 'Removed Help! for alice.');
  await page.pick('keep', 'soulseek:help', 'token-b', body, 'bob');
  assert.equal(page.said.shown(), true);
  assert.equal(page.said.words.textContent, 'Kept Help! for bob.');
  await page.pick('keep', 'soulseek:help', 'token-me', body, 'Admin');
  assert.equal(page.said.words.textContent, 'Kept Help! for you.');
});

test('the line that goes keeps its room, so the list under it stays where it is', async () => {
  const page = menusPage({});
  page.context.acqSay('Removed Help! for bob.');
  page.context.acqSay('');
  assert.equal(page.said.shown(), false);
  assert.equal(page.said.words.textContent, 'Removed Help! for bob.', 'its words hold their room, out of sight');
  const { wrap } = await inProgress([], page.said);
  assert.equal(wrap.hidden, true);
  assert.equal(page.said.words.textContent, '', 'the next time the part shows it starts without');
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const part = html.slice(html.indexOf('<div id="acq-wrap"'), html.indexOf('<div id="acq-list"'));
  assert.match(part, /<div class="set-head">(?:(?!<\/div>)[\s\S])*<\/p>\s*<div id="acq-said"/, 'the line stands in the heading, over its words');
});

test('the In progress part stays while its line says what was removed, with no row left', async () => {
  const said = saidLine(true);
  const { wrap, list, context } = await inProgress([], said);
  assert.equal(wrap.hidden, false);
  assert.equal(list.hidden, true, 'no empty panel under the line');
  context.acqSay('');
  assert.equal(wrap.hidden, true, 'it goes with the line');
  const { wrap: none } = await inProgress([]);
  assert.equal(none.hidden, true);
});

test('an act in one menu of a row reads the row\'s other open menu again', async () => {
  for (const [acted, other, caption] of [['remove', 'keep', 'Whose copy to keep'], ['keep', 'remove', 'Whose download to remove']]) {
    const people = [holder('alice', 'token-a'), holder('bob', 'token-b')];
    const page = menusPage({
      '/api/admin/acquisitions/holders': { status: 200, body: { keepers: people, removers: people } },
      [`/api/admin/acquisitions/${acted}`]: { status: 200, body: { status: 'ok' } },
    });
    page.context.askConfirm = async () => true;
    const first = page.open(acted, 'soulseek:help');
    const second = page.open(other, 'soulseek:help');
    page.context.acqMenuToggled(first.details);
    page.context.acqMenuToggled(second.details);
    await settle();
    assert.ok(second.body.innerHTML.includes(caption));
    const reads = () => page.calls.fetches.filter(call => call.path.includes('/holders')).length;
    const before = reads();
    people.pop();
    await page.pick(acted, 'soulseek:help', 'token-b', first.body, 'bob');
    await settle();
    assert.equal(reads(), before + 1, 'read once more');
    assert.ok(second.body.innerHTML.includes('>alice<') && !second.body.innerHTML.includes('>bob<'), second.body.innerHTML);
    assert.ok(!page.context.acqMenuMarkup('soulseek:help', other, 'x').includes('Reading who is waiting'));
  }
});

test('an open menu drawn again with nothing read reads, instead of waiting for nothing', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { keepers: [holder('alice', 'token-a')] } },
  });
  const { details, body } = page.open('keep', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  vm.runInContext("acqMenu.people.delete('soulseek:help')", page.context);
  page.context.acqMenuToggled(details);
  page.context.acqMenuToggled(details);
  await settle();
  assert.ok(body.innerHTML.includes('>alice<'));
  assert.equal(page.calls.fetches.length, 2, 'once, though it was drawn twice while reading');
});

test('Remove wears the destructive words on its button, and Keep anyway does not', () => {
  const { context } = menusPage({});
  assert.match(context.acqMenuMarkup('soulseek:help', 'remove', 'Remove'), /<summary class="[^"]*\bbtn-danger\b/);
  assert.ok(!context.acqMenuMarkup('soulseek:help', 'keep', 'Keep anyway').includes('btn-danger'));
});

test('the Remove menu lists who may remove, asks with the words of the row, and removes by token only once confirmed', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': {
      status: 200,
      body: { key: 'soulseek:help', keepers: [], removers: [holder('alice', 'token-a'), holder('bob', 'token-b')] },
    },
    '/api/admin/acquisitions/remove': { status: 200, body: { status: 'ok' } },
  });
  const asked = [];
  let answer = false;
  page.context.askConfirm = async (title, message, confirm, danger) => {
    asked.push({ title, message, confirm, danger });
    return answer;
  };
  vm.runInContext("acqRows.set('soulseek:help', { key: 'soulseek:help', kind: 'download', title: 'Help!' })", page.context);
  const { details, body } = page.open('remove', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  assert.ok(body.innerHTML.includes('Whose download to remove'));
  assert.ok(body.innerHTML.includes('data-acq-label="bob"') && body.innerHTML.includes('data-acq-token="token-b"'));

  const click = () => page.context.acqMenuAct(element({
    dataset: { acqAct: 'remove', acqKey: 'soulseek:help', acqToken: 'token-b', acqLabel: 'bob' },
    closest: () => body,
  }));
  await click();
  assert.deepEqual(asked, [{ title: 'Remove this download for bob?', message: 'Octo stops getting Help! for bob.', confirm: 'Remove', danger: true }]);
  assert.equal(page.calls.fetches.filter(call => call.method === 'POST').length, 0, 'declined: nothing is sent');
  assert.equal(page.calls.reloads, 0);

  answer = true;
  await click();
  assert.deepEqual(page.calls.fetches[1], {
    path: '/api/admin/acquisitions/remove',
    method: 'POST',
    body: { key: 'soulseek:help', token: 'token-b' },
  });
  assert.equal(page.calls.reloads, 1, 'the list is drawn again');
});

test('a refused remove shows its words in the menu, and a menu with nobody left says nothing can be removed', async () => {
  const page = menusPage({
    '/api/admin/acquisitions/holders': { status: 200, body: { removers: [holder('alice', 'token-a')] } },
    '/api/admin/acquisitions/remove': { status: 409, body: { error: 'Nothing to remove' } },
  });
  page.context.askConfirm = async () => true;
  const { details, body } = page.open('remove', 'soulseek:help');
  page.context.acqMenuToggled(details);
  await settle();
  await page.context.acqMenuAct(element({
    dataset: { acqAct: 'remove', acqKey: 'soulseek:help', acqToken: 'token-a', acqLabel: 'alice' },
    closest: () => body,
  }));
  const redrawn = page.context.acqMenuMarkup('soulseek:help', 'remove', 'Remove');
  assert.ok(redrawn.includes(' open') && redrawn.includes('Octo has nothing left to remove for alice.'));
  assert.ok(redrawn.includes('data-icon="i-x-circle-fill"'), 'a refusal carries its mark');

  const empty = menusPage({ '/api/admin/acquisitions/holders': { status: 200, body: { removers: [] } } });
  const menu = empty.open('remove', 'soulseek:help');
  empty.context.acqMenuToggled(menu.details);
  await settle();
  assert.ok(menu.body.innerHTML.includes('Nothing to remove'));
});

test('a removable row draws its Remove menu, with or without Keep anyway, and keeps its state badge', async () => {
  const { cards } = await inProgress([
    { id: 'a', key: 'soulseek:teardrop', title: 'Teardrop', state: 'downloading', progress: 0.4, removable: true },
    { id: 'b', key: 'soulseek:yesterday', title: 'Yesterday', state: 'searching', keepAnyway: true, removable: true },
    { id: 'c', key: 'soulseek:help', title: 'Help!', state: 'searching' },
  ]);
  assert.ok(cards.Teardrop.includes('data-acq-menu="remove"') && !cards.Teardrop.includes('data-acq-menu="keep"'));
  assert.ok(cards.Teardrop.includes('Downloading 40%'));
  assert.ok(cards.Yesterday.includes('data-acq-menu="keep"') && cards.Yesterday.includes('data-acq-menu="remove"'));
  assert.ok(cards.Yesterday.includes('<span class="dl-badge waiting">Waiting</span>'));
  assert.ok(!cards['Help!'].includes('data-acq-menu'));
});

test('in-progress cards render Log, Find songs, then Cancel; done and failed cards omit Cancel', async () => {
  const { cards } = await inProgress([
    { id: 'a', key: 'soulseek:stuck', title: 'Stuck', state: 'downloading', progress: 0.25 },
    { id: 'b', key: 'soulseek:queued', title: 'Queued', state: 'queued', removable: true },
    { id: 'c', key: 'soulseek:album', title: 'Album', kind: 'album', state: 'searching' },
    { id: 'd', key: 'soulseek:failed', title: 'Failed', state: 'failed', error: 'No copy' },
  ]);
  const stuck = cards.Stuck;
  const logAt = stuck.indexOf('data-dlog-toggle="soulseek:stuck"');
  const findAt = stuck.indexOf('data-find-id="soulseek:stuck"');
  const cancelAt = stuck.indexOf('data-acq-cancel="soulseek:stuck"');
  assert.ok(logAt >= 0 && findAt > logAt && cancelAt > findAt, 'order is Log, Find songs, Cancel');
  assert.ok(stuck.includes('data-icon="i-x-circle"'), 'uses x-circle icon');
  assert.ok(cards.Queued.includes('data-acq-cancel="soulseek:queued"'));
  assert.ok(cards.Queued.includes('Cancel download') && cards.Queued.includes('aria-label="Cancel download for everyone"'));
  assert.ok(cards.Album.includes('data-acq-cancel="soulseek:album"') && !cards.Album.includes('data-find-id'));
  assert.ok(!cards.Failed.includes('data-acq-cancel'), 'failed rows are already finished');
});

test('clicking Cancel asks with honest copy, POSTs /api/admin/acquisitions/cancel, isolates auth errors, keeps busy state, and reports ok or persistent error', async () => {
  const asked = [];
  let confirmAnswer = false;
  let resolvePost;
  let authNoteOnNext401 = '';
  const answers = {
    '/api/admin/acquisitions/cancel': new Promise(resolve => { resolvePost = resolve; }),
  };
  const page = menusPage(answers);
  vm.runInContext(actionsBlock, page.context);
  // Extend said element with role + icon tracking so we verify ok vs error state.
  let saidRole = 'status';
  let saidIcon = '#i-check-circle-fill';
  const saidClasses = new Set(['inline-note', 'ok', 'acq-said']);
  const saidSpan = { textContent: '' };
  const saidEl = {
    classList: {
      toggle(name, on) { if (on) saidClasses.add(name); else saidClasses.delete(name); },
      contains(name) { return saidClasses.has(name); },
    },
    setAttribute(name, val) { if (name === 'role') saidRole = val; },
    querySelector(sel) {
      if (sel === 'span') return saidSpan;
      if (sel === 'use') return { setAttribute(name, val) { if (name === 'href') saidIcon = val; } };
      return null;
    },
    scrollIntoView() {},
  };
  const origGet = page.context.document.getElementById;
  page.context.document.getElementById = id => (id === 'acq-said' ? saidEl : origGet(id));
  page.context.document.createElement = () => ({ textContent: '' });
  page.context.dlogIsOpen = () => false;
  const openLogs = new Set(['soulseek:stuck']);
  const logCache = new Map([['soulseek:stuck', { kept: 'live', events: [] }]]);
  page.context.dlog = { open: openLogs, cache: logCache };
  page.context.CSS = { escape: s => s };
  // Wrap parityFetch to simulate browseAuthenticate writing to authHolder on 401.
  const origFetch = page.context.parityFetch;
  page.context.parityFetch = async (path, options, holder) => {
    const res = await origFetch(path, options, holder);
    if (res.status === 401 && authNoteOnNext401) holder.textContent = authNoteOnNext401;
    return res;
  };

  vm.runInContext("acqRows.set('soulseek:stuck', { key: 'soulseek:stuck', title: 'Stuck Song', state: 'downloading', requestedBy: ['alice', 'bob'] })", page.context);
  page.context.askDialog = async opts => {
    asked.push(opts);
    return confirmAnswer;
  };

  const makeBtn = () => {
    const classes = new Set(['btn', 'btn-ghost', 'btn-sm', 'btn-danger']);
    const attrs = { 'aria-disabled': 'false', 'aria-busy': 'false' };
    return element({
      dataset: { acqCancel: 'soulseek:stuck' },
      innerHTML: '<svg data-icon="i-x-circle"></svg><span>Cancel</span>',
      setAttribute(name, val) { attrs[name] = val; },
      getAttribute(name) { return attrs[name]; },
      classList: {
        add: c => classes.add(c),
        remove: c => classes.delete(c),
        contains: c => classes.has(c),
      },
    });
  };

  // Confirmation copy checks for held song and older-server album (heldTracks without kind).
  assert.ok(page.context.acqCancelWords({ title: 'Held', keepAnyway: true }).includes('waiting copies not yet kept are deleted'));
  assert.ok(page.context.acqCancelWords({ title: 'Album', heldTracks: 2 }).includes('songs already in the library stay'));

  // Declining confirmation sends nothing and uses distinct confirm/cancel labels.
  await page.context.acqCancel(makeBtn());
  assert.equal(asked.length, 1);
  assert.equal(asked[0].title, 'Stop this download?');
  assert.equal(asked[0].confirm, 'Stop download');
  assert.equal(asked[0].cancel, 'Keep going');
  assert.ok(asked[0].message.includes('for everyone who asked'));
  assert.equal(page.calls.fetches.length, 0);

  // Confirming POSTs { key }, holds busy state across polling redraws (aria-disabled), reports ok status, clears dlog, and reloads.
  confirmAnswer = true;
  const inFlight = page.context.acqCancel(makeBtn());
  await settle();
  const busyHtml = page.context.acqActions({ key: 'soulseek:stuck', title: 'Stuck Song', state: 'downloading' });
  assert.ok(busyHtml.includes('Cancelling…') && busyHtml.includes('aria-disabled="true"'), 'busy state survives 3s polling redraw without dropping focus');
  resolvePost({ status: 200, body: { status: 'ok' } });
  await inFlight;
  assert.deepEqual(page.calls.fetches[0], {
    path: '/api/admin/acquisitions/cancel',
    method: 'POST',
    body: { key: 'soulseek:stuck' },
  });
  assert.equal(saidSpan.textContent, 'Cancelled Stuck Song.');
  assert.equal(saidRole, 'status');
  assert.equal(saidIcon, '#i-check-circle-fill');
  assert.ok(saidClasses.has('ok') && !saidClasses.has('error'));
  assert.equal(openLogs.has('soulseek:stuck'), false, 'dlog open state cleared on cancel');
  assert.equal(logCache.has('soulseek:stuck'), false, 'dlog cache cleared on cancel');
  assert.equal(page.calls.reloads, 1);
  const timersAfterOk = page.timers.length;

  // A 401 auth failure surfaces browseAuthenticate's exact message without overwriting the Cancel button.
  const authBtn = makeBtn();
  authNoteOnNext401 = 'Navidrome rejected that username or password.';
  answers['/api/admin/acquisitions/cancel'] = { status: 401, body: { error: 'Sign in with your Navidrome admin account first.' } };
  await page.context.acqCancel(authBtn);
  assert.equal(saidSpan.textContent, 'Navidrome rejected that username or password.');
  assert.equal(saidRole, 'alert');
  assert.equal(saidIcon, '#i-x-circle-fill');
  assert.ok(authBtn.innerHTML.includes('<span>Cancel</span>') && authBtn.getAttribute('aria-disabled') === 'false', 'button restored cleanly');
  assert.equal(page.timers.length, timersAfterOk, 'error banners do not auto-dismiss');

  // A 409 conflict reports an error alert with x-circle icon (not a green checkmark).
  authNoteOnNext401 = '';
  answers['/api/admin/acquisitions/cancel'] = { status: 409, body: { error: 'This download is no longer in progress.' } };
  await page.context.acqCancel(makeBtn());
  assert.equal(saidSpan.textContent, 'This download is no longer in progress.');
  assert.equal(saidRole, 'alert');
  assert.equal(saidIcon, '#i-x-circle-fill');
  assert.ok(saidClasses.has('error') && !saidClasses.has('ok'));
});

test('a network failure in loadAcquisitions preserves existing In progress cards and keeps 3s polling alive', async () => {
  const wrap = element({ hidden: true });
  const list = element();
  const timers = [];
  let shouldFail = false;
  const activePane = { classList: { contains: c => c === 'active' } };
  const context = {
    document: {
      getElementById: id => ({ 'acq-wrap': wrap, 'acq-list': list, 'acq-said': saidLine() }[id] ?? null),
      querySelector: sel => (sel === 'section[data-pane="fetched"]' ? activePane : null),
      querySelectorAll: () => [],
      addEventListener: () => {},
    },
    addEventListener: () => {},
    api: async () => {
      if (shouldFail) throw new TypeError('Failed to fetch');
      return { ok: true, json: async () => ({ acquisitions: [{ id: 'a', key: 'soulseek:stuck', title: 'Stuck Song', state: 'downloading' }] }) };
    },
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    stateBlock: () => '',
    relTime: () => 'just now',
    fmtSize: () => '',
    dlogFocusKey: () => null,
    dlogIsOpen: () => false,
    dlogAfterRender: () => {},
    acqLog: () => '',
    loadFetched: () => {},
    setTimeout: (run, ms) => timers.push({ run, ms }),
    clearTimeout: () => {},
  };
  vm.createContext(context);
  for (const block of [menusBlock, actionsBlock, inProgressBlock]) vm.runInContext(block, context);

  await context.loadAcquisitions();
  assert.equal(list.hidden, false);
  assert.ok(list.innerHTML.includes('Stuck Song'));
  const pollsBefore = timers.length;

  shouldFail = true;
  await context.loadAcquisitions();
  assert.equal(list.hidden, false, 'existing cards stay visible on network error');
  assert.ok(list.innerHTML.includes('Stuck Song'), 'existing card markup is preserved');
  assert.equal(timers.length, pollsBefore + 1, 'polling stays scheduled to recover');
  assert.equal(timers.at(-1).ms, 3000);
});

test('an open modal defers In progress redraws without killing the 3s poll loop', async () => {
  const wrap = element({ hidden: true });
  const list = element();
  const askModal = element({ hidden: true });
  const signModal = element({ hidden: true });
  const timers = [];
  const activePane = { classList: { contains: c => c === 'active' } };
  let title = 'Stuck Song';
  const context = {
    document: {
      getElementById: id => ({
        'acq-wrap': wrap,
        'acq-list': list,
        'acq-said': saidLine(),
        'ask-modal': askModal,
        'signin-modal': signModal,
      }[id] ?? null),
      querySelector: sel => (sel === 'section[data-pane="fetched"]' ? activePane : null),
      querySelectorAll: () => [],
      addEventListener: () => {},
    },
    addEventListener: () => {},
    api: async () => ({
      ok: true,
      json: async () => ({ acquisitions: [{ id: 'a', key: 'soulseek:stuck', title, state: 'downloading' }] }),
    }),
    escapeHtml,
    icon: name => `<svg data-icon="${name}"></svg>`,
    stateBlock: () => '',
    relTime: () => 'just now',
    fmtSize: () => '',
    dlogFocusKey: () => null,
    dlogIsOpen: () => false,
    dlogAfterRender: () => {},
    acqLog: () => '',
    loadFetched: () => {},
    setTimeout: (run, ms) => timers.push({ run, ms }),
    clearTimeout: () => {},
  };
  vm.createContext(context);
  for (const block of [menusBlock, actionsBlock, inProgressBlock]) vm.runInContext(block, context);

  await context.loadAcquisitions();
  assert.ok(list.innerHTML.includes('Stuck Song'));

  // Opening a modal (e.g., sign-in or Remove confirmation) defers DOM replacement AND keeps 3s polling alive.
  signModal.hidden = false;
  title = 'Updated Title';
  const pollsBefore = timers.length;
  await context.loadAcquisitions();
  assert.ok(list.innerHTML.includes('Stuck Song'), 'DOM stays untouched while modal is open');
  assert.equal(timers.length, pollsBefore + 1, 'polling stays scheduled while modal is open');
  assert.equal(timers.at(-1).ms, 3000);

  // Once the modal closes, the scheduled poll renders the latest state cleanly.
  signModal.hidden = true;
  await timers.at(-1).run();
  assert.ok(list.innerHTML.includes('Updated Title'), 'poll resumes and redraws once modal closes');
});
