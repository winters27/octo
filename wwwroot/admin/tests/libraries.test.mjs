// Libraries on the Library folder page (libraries.js, libraries.css) and the per-person library
// picker on the Users page (users.js): what each library row says, adding, renaming, checking and
// removing a library, and which libraries an account is saved with.
//
//   node --test wwwroot/admin/tests/libraries.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

import { Event, parseHtml } from './lib/mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const source = read('../libraries.js');
const css = read('../libraries.css');
const adminCss = read('../admin.css');
const usersSource = read('../users.js');
const usersCss = read('../users.css');
const indexHtml = read('../index.html');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
vm.runInContext(usersSource, sandbox);
const L = sandbox.window.OctoLibraries;
const U = sandbox.window.OctoUsers;

const main = { id: 1, name: 'Music Library', path: '/music', kind: 'main', owner: null, songs: 1200, albums: 98, state: 'ready', people: ['alex', 'sam'] };
const books = { id: 3, name: 'Audiobooks <b>', path: '/audiobooks', kind: 'added', owner: null, songs: 1, albums: 1, state: 'scanning', people: [] };
const alex = { id: 2, name: "Alex's library", path: '/music/.octo-family/alex', kind: 'member', owner: 'alex', songs: 4, albums: 1, state: 'notFound', people: ['alex'] };
const payload = { octoMode: true, libraries: [main, alex, books], sharedIds: [1, 3], familyUserIds: ['u_fam'] };

test('a library row names its kind, state, counts and who can play it, and escapes names', () => {
  const html = L.sectionHtml(payload);
  assert.match(html, /Music folder/);
  assert.match(html, /Family: alex/);
  assert.match(html, /Up to date/);
  assert.match(html, /Checking now/);
  assert.match(html, /Folder not found/);
  assert.match(html, /1,200 songs · 98 albums/);
  assert.match(html, /1 song · 1 album/);
  assert.match(html, /Admins, alex, sam/);
  assert.match(html, /Admins only/);
  assert.match(html, /Audiobooks &lt;b&gt;/);
  assert.doesNotMatch(html, /Audiobooks <b>/);
  assert.match(html, /data-libs-action="add"/);
});

test('only a folder an admin added can be removed; every library can be checked and renamed', () => {
  assert.doesNotMatch(L.rowHtml(main), /data-libs-action="remove"/);
  assert.doesNotMatch(L.rowHtml(alex), /data-libs-action="remove"/);
  assert.match(L.rowHtml(books), /data-libs-action="remove"/);
  for (const lib of [main, alex, books]) {
    assert.match(L.rowHtml(lib), /data-libs-action="scan"/);
    assert.match(L.rowHtml(lib), /data-libs-action="rename"/);
  }
});

test('many people are summed up, and removing says files stay and what happens to stars and playlists', () => {
  assert.equal(L.peopleWords({ people: ['a', 'b', 'c', 'd', 'e'] }), 'Admins, a, b, c and 2 others');
  assert.equal(L.removeWords({ ...books, songs: 12, people: ['sam', 'alex'] }), [
    'These people lose it: sam, alex.',
    'Its 12 songs leave Octo and every app, with their stars and play counts. Playlists keep their other songs.',
    'The files stay where they are, in /audiobooks.',
  ].join('\n\n'), 'who loses it comes first, and each thought is its own paragraph');
  assert.match(L.removeWords({ ...books, songs: 1, people: ['sam'] }), /^This person loses it: sam\.\n\nIts 1 song leaves Octo/);
  assert.equal(L.removeWords({ ...books, songs: 0, people: [] }), 'The files stay where they are, in /audiobooks.');
  assert.match(adminCss, /\.ask-desc \{ white-space: pre-line/);
});

test('a library added for admins only says new accounts stay without it', () => {
  assert.equal(L.peopleWords({ people: [], adminsOnly: true }), 'Admins only');
  assert.equal(L.peopleWords({ people: ['mina'], adminsOnly: true }), "Admins, mina. New accounts don't get it.");
  assert.equal(L.peopleWords({ people: ['mina'], adminsOnly: false }), 'Admins, mina');
  assert.match(L.dialogHtml(), /Every account gets it now, and so do accounts you add later/);
  assert.match(L.dialogHtml(), /one by one on the Users page, or on the Family page for its members/);
});

// The section on a page with real markup: buttons, focus and key presses as a browser has them.
function realPage(answers) {
  const doc = parseHtml('<body><div class="app"><section data-pane="library" class="active"><button id="elsewhere"></button><div id="libraries-slot"></div></section></div></body>');
  doc.body = doc.querySelector('body');
  const timers = [];
  const toasts = [];
  const asked = [];
  const ctrl = L.mount({
    document: doc,
    toast: (words, kind) => toasts.push([kind, words]),
    confirm: async () => true,
    setTimeout: (fn, ms) => timers.push({ fn, ms }),
    clearTimeout: id => { if (timers[id - 1]) timers[id - 1].fn = null; },
    api: async (url, options = {}) => {
      asked.push(`${options.method || 'GET'} ${url}`);
      const answer = answers[`${options.method || 'GET'} ${url}`];
      return typeof answer === 'function' ? answer() : { ok: true, json: async () => answer };
    },
  });
  const press = key => { const e = new Event('keydown', { bubbles: true, cancelable: true }); e.key = key; (doc.activeElement || doc).dispatchEvent(e); return e; };
  const button = (action, id) => [...doc.querySelectorAll(`[data-libs-action="${action}"]`)].find(b => id === undefined || b.dataset.libId === String(id));
  const tick = async () => { const t = timers.filter(x => x.fn).pop(); const fn = t?.fn; if (t) t.fn = null; await fn?.(); return t; };
  return { doc, ctrl, timers, toasts, asked, press, button, tick };
}
const LIST = 'GET /api/admin/libraries';
const listOf = (...libraries) => ({ octoMode: true, libraries });

test('"Checking now" ends by itself, and the button the keyboard is on is never swapped', async () => {
  const answers = { [LIST]: listOf(main, books) };
  const p = realPage(answers);
  await p.ctrl.refresh();
  const held = p.button('rename', 3);
  held.focus();
  assert.match(p.doc.getElementById('libraries-slot').textContent, /Checking now/);

  answers[LIST] = listOf(main, { ...books, songs: 180, albums: 12, state: 'ready' });
  assert.equal((await p.tick()).ms, 2000, 'it asks again by itself while a library is read');
  const text = p.doc.getElementById('libraries-slot').textContent;
  assert.match(text, /180 songs/);
  assert.doesNotMatch(text, /Checking now/);
  assert.ok(p.button('rename', 3) === held, 'the same button');
  assert.ok(p.doc.activeElement === held, 'and the keyboard is still on it');
  assert.equal(p.timers.filter(t => t.fn).length, 0, 'nothing to wait for, so it stops asking');

  p.doc.getElementById('elsewhere').focus();
  answers[LIST] = listOf(main);
  await p.ctrl.refresh();
  assert.equal(p.doc.activeElement.id, 'elsewhere', 'a redraw never takes the keyboard');
});

test('a list that is being read is not asked about while its page is closed', async () => {
  const p = realPage({ [LIST]: listOf(books) });
  p.doc.querySelector('section').classList.remove('active');
  await p.ctrl.refresh();
  assert.equal(p.timers.length, 0);
});

test('after Check now it asks a few times, since the check may not have begun yet', async () => {
  const p = realPage({ [LIST]: listOf(main), 'POST /api/admin/libraries/1/scan': { asked: true } });
  await p.ctrl.scan(1);
  let asks = 0;
  while ((await p.tick()) && asks < 10) asks += 1;
  assert.ok(asks >= 2 && asks <= 4, `${asks} asks`);
});

test('a refused add goes back to the field, Escape still closes it, and the keyboard returns to the button', async () => {
  const p = realPage({
    [LIST]: listOf(main),
    'POST /api/admin/libraries': () => ({ ok: false, json: async () => ({ error: 'This folder is inside Music Library.', field: 'path' }) }),
  });
  await p.ctrl.refresh();
  p.button('add').focus();
  p.button('add').click();
  p.doc.getElementById('libs-name').value = 'Kids';
  p.doc.getElementById('libs-path').value = '/music/Kids';
  p.doc.activeElement = p.doc.body;
  await p.ctrl.submit();
  assert.equal(p.doc.activeElement.id, 'libs-path');
  assert.equal(p.doc.getElementById('libs-path').getAttribute('aria-invalid'), 'true');

  p.doc.activeElement = p.doc.body;
  assert.equal(p.press('Escape').defaultPrevented, true, 'Escape is heard with the keyboard outside the dialog');
  assert.equal(p.doc.getElementById('libs-modal').hidden, true);
  assert.ok(p.doc.activeElement === p.button('add'), 'back on Add library');
  assert.equal(p.press('Escape').defaultPrevented, false, 'a closed dialog hears nothing');
});

test('a refusal that comes after the dialog was closed is still said', async () => {
  let answer;
  const p = realPage({ [LIST]: listOf(main), 'POST /api/admin/libraries': () => new Promise(resolve => { answer = resolve; }) });
  await p.ctrl.refresh();
  p.ctrl.openAdd();
  p.doc.getElementById('libs-name').value = 'Kids';
  p.doc.getElementById('libs-path').value = '/kids';
  const sent = p.ctrl.submit();
  p.press('Escape');
  answer({ ok: false, json: async () => ({ error: "Octo can't find /kids." }) });
  await sent;
  assert.deepEqual(p.toasts, [['error', "Octo can't find /kids."]]);
});

test('Navidrome mode shows why libraries are not managed here, and loading says so', () => {
  const html = L.sectionHtml({ octoMode: false, libraries: [], words: 'Octo is using Navidrome as its music server, so libraries are added and removed in Navidrome.' });
  assert.match(html, /added and removed in Navidrome/);
  assert.doesNotMatch(html, /data-libs-action/);
  assert.match(L.sectionHtml(null), /Loading libraries/);
});

function el(extra = {}) {
  return {
    value: '', checked: false, hidden: false, disabled: false, innerHTML: '', textContent: '',
    dataset: {}, className: '', addEventListener() {}, focus() {}, contains: () => true,
    querySelector: () => null, ...extra,
  };
}

function fakePage() {
  const ids = ['libraries-slot', 'libs-modal', 'libs-form', 'libs-title', 'libs-desc', 'libs-submit',
    'libs-path-field', 'libs-who-field', 'libs-name', 'libs-path', 'libs-error', 'libs-cancel'];
  const byId = Object.fromEntries(ids.map(id => [id, el()]));
  const everyone = el({ checked: true });
  const app = { inert: false };
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: sel => (sel === '.app' ? app : sel === '#libs-form input[value="everyone"]' ? everyone : null),
    addEventListener() {},
    body: { appendChild() {} },
  };
  return { byId, everyone, app, document };
}

test('the mounted section adds, renames, checks and removes through the libraries API', async () => {
  const page = fakePage();
  const calls = [];
  const toasts = [];
  let confirmed = null;
  let refuseAdd = true;
  const ctrl = L.mount({
    document: page.document,
    toast: (words, kind) => toasts.push([kind, words]),
    confirm: async (title, words, button, danger) => { confirmed = { title, words, button, danger }; return true; },
    api: async (url, options = {}) => {
      const method = options.method || 'GET';
      const body = options.body ? JSON.parse(options.body) : null;
      calls.push([method, url, body]);
      if (method === 'GET') return { ok: true, json: async () => payload };
      if (method === 'POST' && url === '/api/admin/libraries' && refuseAdd) {
        refuseAdd = false;
        return { ok: false, json: async () => ({ error: 'This folder is inside Music Library, so its songs are already in Music Library. Pick a folder outside it.' }) };
      }
      return { ok: true, json: async () => ({ library: { ...books, name: body?.name || books.name }, asked: true }) };
    },
  });

  await ctrl.refresh();
  assert.match(page.byId['libraries-slot'].innerHTML, /Music Library/);

  ctrl.openAdd();
  assert.equal(page.byId['libs-path-field'].hidden, false);
  assert.equal(page.app.inert, true);
  page.byId['libs-name'].value = 'Audiobooks';
  page.byId['libs-path'].value = '/music/Audiobooks';
  await ctrl.submit({ preventDefault() {} });
  assert.match(page.byId['libs-error'].textContent, /inside Music Library/);
  assert.equal(page.byId['libs-modal'].hidden, false, 'a refused add keeps the dialog open with the reason');

  page.byId['libs-path'].value = '/audiobooks';
  page.everyone.checked = false;
  await ctrl.submit({ preventDefault() {} });
  assert.deepEqual(calls.filter(c => c[0] === 'POST' && c[1] === '/api/admin/libraries').at(-1)[2],
    { name: 'Audiobooks', path: '/audiobooks', everyone: false });
  assert.equal(page.byId['libs-modal'].hidden, true);
  assert.equal(page.app.inert, false);

  ctrl.openRename(3);
  assert.equal(page.byId['libs-path-field'].hidden, true, 'renaming asks only for the name');
  page.byId['libs-name'].value = 'Books';
  await ctrl.submit({ preventDefault() {} });
  assert.deepEqual(calls.find(c => c[0] === 'PUT'), ['PUT', '/api/admin/libraries/3', { name: 'Books' }]);

  await ctrl.scan(3);
  assert.deepEqual(calls.find(c => c[1] === '/api/admin/libraries/3/scan'), ['POST', '/api/admin/libraries/3/scan', { full: false }]);

  await ctrl.remove(3);
  assert.equal(confirmed.danger, true);
  assert.match(confirmed.words, /stay where they are/);
  assert.ok(calls.some(c => c[0] === 'DELETE' && c[1] === '/api/admin/libraries/3'));
  assert.ok(toasts.some(([kind, words]) => kind === 'ok' && /files are still in \/audiobooks/.test(words)));
});

test('the add dialog asks for a name and a folder before sending', async () => {
  const page = fakePage();
  const calls = [];
  const ctrl = L.mount({ document: page.document, api: async (url, o = {}) => { calls.push(o.method || 'GET'); return { ok: true, json: async () => payload }; } });
  ctrl.openAdd();
  await ctrl.submit({ preventDefault() {} });
  assert.match(page.byId['libs-error'].textContent, /name/);
  page.byId['libs-name'].value = 'Kids';
  await ctrl.submit({ preventDefault() {} });
  assert.match(page.byId['libs-error'].textContent, /full path/);
  assert.ok(!calls.includes('POST'));
});

const listener = { id: 'u_l', username: 'sam', isAdmin: false, libraryIds: [1] };

test('the Users page names each account\'s libraries once there is more than one', () => {
  assert.equal(U.libraryWords(listener, { libraries: [main] }), '');
  assert.equal(U.libraryWords(listener, payload), 'Library: Music Library');
  assert.equal(U.libraryWords({ ...listener, libraryIds: [1, 2, 3] }, payload), 'Every library');
  assert.equal(U.libraryWords({ ...listener, isAdmin: true, libraryIds: [] }, payload), 'Every library');
  assert.equal(U.libraryWords({ ...listener, libraryIds: [] }, payload), 'No libraries');
  assert.match(U.renderUsersList([listener], payload), /Library: Music Library/);
});

test('the library picker: boxes for a listener, a note for an admin, the Family page for a member', () => {
  const picker = U.renderLibraryPicker({ libs: payload, chosen: [1, 3], isAdmin: false });
  assert.match(picker, /data-lib-pick="1" checked/);
  assert.match(picker, /data-lib-pick="2" \/>/);
  assert.match(picker, /data-lib-pick="3" checked/);
  assert.match(picker, /Pick at least one/);
  assert.match(U.renderLibraryPicker({ libs: payload, isAdmin: true }), /Admins can play every library/);
  const family = U.renderLibraryPicker({ libs: payload, chosen: [1, 2], family: true, username: 'alex' });
  assert.match(family, /set on the Family page/);
  assert.doesNotMatch(family, /data-lib-pick/);
  assert.equal(U.renderLibraryPicker({ libs: { libraries: [main] }, isAdmin: false }), '');
});

function usersPage() {
  const ids = ['users-mode-banner', 'users-stats', 'users-list-root', 'user-editor-modal', 'ue-title', 'ue-submit',
    'ue-username', 'ue-display-name', 'ue-email', 'ue-pass', 'ue-pass-confirm', 'ue-pass-section', 'ue-pass-hint',
    'ue-disabled-row', 'ue-is-admin', 'ue-admin-note', 'ue-disabled', 'ue-error', 'ue-max-bitrate', 'ue-libs-section'];
  const byId = Object.fromEntries(ids.map(id => [id, el()]));
  const boxes = [];
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: sel => (sel === '.app' ? { inert: false } : null),
    querySelectorAll: () => boxes,
  };
  Object.defineProperty(byId['ue-libs-section'], 'innerHTML', {
    get() { return this._html || ''; },
    set(html) {
      this._html = html;
      boxes.length = 0;
      for (const m of html.matchAll(/data-lib-pick="(\d+)"( checked)?/g)) boxes.push({ checked: Boolean(m[2]), dataset: { libPick: m[1] } });
    },
  });
  byId['ue-libs-section'].querySelector = () => (boxes.length ? boxes[0] : null);
  return { byId, boxes, document };
}

test('creating and editing an account sends the libraries picked, and refuses none', async () => {
  const page = usersPage();
  const sent = [];
  const ctrl = U.mount({
    document: page.document,
    api: async (url, options = {}) => {
      if (!options.method && url === '/api/admin/libraries') return { ok: true, json: async () => payload };
      if (!options.method) return { ok: true, json: async () => ({ serverMode: 'octo', users: [listener], familyUserIds: [] }) };
      sent.push([options.method, url, JSON.parse(options.body)]);
      return { ok: true, json: async () => ({ user: listener }) };
    },
  });
  await ctrl.refresh();

  ctrl.openCreateModal();
  assert.deepEqual(page.boxes.map(b => b.checked), [true, false, true], 'a new account starts with every shared library');
  page.byId['ue-username'].value = 'kim';
  page.byId['ue-pass'].value = 'long-enough-pass';
  page.byId['ue-pass-confirm'].value = 'long-enough-pass';
  page.boxes[2].checked = false;
  await ctrl.handleEditorSubmit({ preventDefault() {} });
  assert.deepEqual(sent.at(-1)[2].libraryIds, [1]);

  ctrl.openEditModal('u_l');
  for (const box of page.boxes) box.checked = false;
  await ctrl.handleEditorSubmit({ preventDefault() {} });
  assert.match(page.byId['ue-error'].textContent, /at least one library/);
  assert.equal(sent.length, 1, 'nothing is sent with no library picked');

  page.boxes[1].checked = true;
  await ctrl.handleEditorSubmit({ preventDefault() {} });
  assert.deepEqual(sent.at(-1), ['PUT', '/api/admin/accounts/u_l', sent.at(-1)[2]]);
  assert.deepEqual(sent.at(-1)[2].libraryIds, [2]);

  page.byId['ue-is-admin'].checked = true;
  ctrl.openEditModal('u_l');
  page.byId['ue-is-admin'].checked = true;
  await ctrl.handleEditorSubmit({ preventDefault() {} });
  assert.equal(sent.at(-1)[2].libraryIds, undefined, 'an admin has every library, so none are sent');
});

test('a Family member is named Family in the list, and everyone else as before', () => {
  const member = { id: 'u_fam', username: 'mina', isAdmin: false, libraryIds: [1, 2] };
  const html = U.renderUsersList([listener, member], payload, ['u_fam']);
  const pills = [...html.matchAll(/<span class="users-pill[^"]*">([^<]+)</g)].map(m => m[1]);
  assert.deepEqual(pills, ['Listener', 'Family']);
});

test('Escape closes the account dialogs from anywhere, except over a new API key', async () => {
  const modals = indexHtml.slice(indexHtml.indexOf('<!-- User account create/edit modal -->'), indexHtml.indexOf('<!-- Smart playlist editor modal -->'));
  const doc = parseHtml(`<body><div class="app"><section data-pane="users"><button id="users-add-btn"></button><div id="users-list-root"></div></section></div>${modals}</body>`);
  const people = [{ ...listener, roles: {} }];
  const ctrl = U.mount({
    document: doc,
    api: async (url, options = {}) => {
      if (url === '/api/admin/libraries') return { ok: true, json: async () => payload };
      if (url.endsWith('/api-keys')) return { ok: true, json: async () => (options.method === 'POST' ? { apiKey: { rawKey: 'k' } } : { apiKeys: [] }) };
      return { ok: true, json: async () => ({ serverMode: 'octo', users: people, familyUserIds: [], user: listener }) };
    },
  });
  await ctrl.refresh();
  const escape = () => { const e = new Event('keydown', { bubbles: true, cancelable: true }); e.key = 'Escape'; doc.dispatchEvent(e); };
  const editButton = () => doc.querySelector('[data-users-action="edit"]');

  editButton().focus();
  editButton().click();
  const editor = doc.getElementById('user-editor-modal');
  assert.equal(editor.hidden, false);
  await ctrl.refresh();
  escape();
  assert.equal(editor.hidden, true);
  assert.ok(doc.activeElement === editButton(), 'back on the same person, though the list was drawn again');

  ctrl.openPasswordModal('u_l');
  escape();
  assert.equal(doc.getElementById('user-password-modal').hidden, true);

  await ctrl.openKeysModal('u_l');
  doc.getElementById('uk-label').value = 'Phone';
  await ctrl.handleCreateApiKey();
  escape();
  assert.equal(doc.getElementById('user-keys-modal').hidden, false, 'the key is shown once, so only Done closes it');
  doc.getElementById('uk-close').click();
  assert.equal(doc.getElementById('user-keys-modal').hidden, true);
});

test('the Users page: plain words, spaced caps, boxes on the text edge, and readable pills', () => {
  assert.match(indexHtml, /<summary>What their apps may do, and streaming quality<\/summary>/);
  assert.match(usersCss, /#users-caps-slot:not\(:empty\) \{\s*margin-top: var\(--s-section\);/);
  for (const name of ['users-lib-check', 'users-role-check']) {
    assert.match(usersCss, new RegExp(`\\.${name} input \\{\\s*margin: 0;`));
  }
  for (const name of ['users-avatar\\.is-admin', 'users-pill\\.admin']) {
    assert.match(usersCss, new RegExp(`\\.${name} \\{[^}]*color: var\\(--accent-text\\);`));
  }
});

test('the page loads libraries.js and libraries.css, has the slot, and the editor has the picker', () => {
  assert.match(indexHtml, /href="\/admin\/libraries\.css"/);
  assert.match(indexHtml, /src="\/admin\/libraries\.js"/);
  assert.match(indexHtml, /id="libraries-slot"/);
  assert.match(indexHtml, /id="ue-libs-section"/);
  assert.ok(indexHtml.indexOf('/admin/libraries.js') < indexHtml.indexOf('/admin/admin.js'));
});

test('plain words: no em dashes or server jargon, and buttons and choices are large enough to tap', () => {
  for (const text of [source, css]) {
    assert.ok(!text.includes('—'), 'no em dash');
    assert.ok(!/subsonic/i.test(text), 'no Subsonic in dashboard words');
  }
  assert.match(css, /\.libs-choice \{[^}]*min-height: 44px/);
  assert.match(css, /@media \(pointer: coarse\) \{\s*\.libs-field \.set-input \{ min-height: 44px; \}/);
  assert.match(usersCss, /@media \(pointer: coarse\) \{\s*\.users-lib-check \{\s*min-height: 44px/);
  assert.doesNotMatch(css, /color: #|color: rgb/);
});
