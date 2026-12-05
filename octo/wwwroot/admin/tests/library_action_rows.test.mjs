// Runs admin.js's library action rows and their checks, the Recent actions lists (history and
// ratings that did nothing), Questions and Allow downloading again, against fake answers and a
// small DOM.
//
//   node --test octo/wwwroot/admin/tests/library_action_rows.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors', '// ── end Errors');
const NAMES = between('const LIBRARY_ACTION_NAMES = {', 'function normalizeLibraryAction(action = {}) {');
const ROWS = between('function normalizeLibraryAction(action = {}) {', 'function renderLibraryActionUsers(users) {');
const TABLES = between("// The action history, Octo's questions and the ratings", '// A song removed with Delete from disk');
const ALLOW = between('// A song removed with Delete from disk', 'const noticeStates = {');
const NOTICES = between('function noticeWho(entry) {', '// A star rating that asked for an action');
const RATINGS = between('// A star rating that asked for an action', "document.getElementById('duplicates-scan')");

const esc = text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const settle = async () => { for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve)); };

function respond(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
    clone() { return respond(status, body); },
  };
}

const MARKUP = `
  <div id="library-action-list" class="genre-mapping-list"></div>
  <input type="hidden" id="library-actions-json" />
  <div id="library-action-error" hidden></div>
  <select id="library-actions-show"><option value="history">What was done</option><option value="ratings">Ratings that did nothing</option></select>
  <button id="library-actions-refresh">Show</button>
  <div id="library-actions-history"></div>
  <div id="ignored-ratings-list" hidden></div>`;

function page(answers = []) {
  const doc = parseHtml(`<body>${MARKUP}</body>`);
  const calls = [];
  const toasts = [];
  const context = {
    document: doc,
    console: { warn() {} },
    esc,
    Event,
    stateBlock: (kind, message) => `<div class="state state-${kind}"><span>${esc(message)}</span></div>`,
    browseAuthenticate: async () => false,
    toast: (text, kind = 'ok') => toasts.push([text, kind]),
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  context.api = async (path, options = {}) => {
    calls.push([path, options.method ?? 'GET']);
    const next = answers.shift();
    if (next instanceof Error) throw next;
    return next ?? respond(200, { entries: [] });
  };
  vm.runInContext('let libraryActions = [];', context);
  [NAMES, ROWS, TABLES, ALLOW, RATINGS].forEach(text => vm.runInContext(text, context));
  return { doc, context, calls, toasts, el: id => doc.getElementById(id) };
}

// A drawn list as its head labels and the trimmed text of each row's cells.
function table(holder) {
  const head = [...holder.querySelectorAll('.config-row-head span')].map(span => span.textContent);
  const rows = [...holder.querySelectorAll('.config-row')]
    .filter(row => !row.classList.contains('config-row-head'))
    .map(row => [...row.children].map(cell => cell.textContent.trim()));
  return { head, rows };
}

test('each action shows its name, and an action this page does not know shows as itself', () => {
  const { context } = page();
  const name = action => context.libraryActionName(action);
  assert.deepEqual(
    ['Delete', 'WrongSong', 'WrongVersion', 'BetterQuality', 'Keep', 'WrongLyrics', 'WrongCover', 'FixDuplicates', 'CheckVersion'].map(name),
    ['Delete', 'Wrong song', 'Wrong version', 'Better quality', 'Keep', 'Wrong lyrics', 'Wrong cover', 'Fix duplicates', 'Check version']);
  assert.equal(name('Shuffle'), 'Shuffle');
  assert.equal(name('constructor'), 'constructor');
  assert.equal(name('toString'), 'toString');
  assert.equal(name(undefined), '');
});

test('the details say what each action does, without its name in front', () => {
  const { context } = page();
  assert.deepEqual(JSON.parse(vm.runInContext('JSON.stringify(libraryActionLabels)', context)), {
    Delete: 'Remove the file and never download it again',
    WrongSong: 'Replace it, and block the Soulseek user who sent it',
    WrongVersion: 'Find the plain recording instead',
    BetterQuality: 'Replace it only with a better FLAC copy',
    Keep: 'The song is right, so stop asking. Removes nothing',
    WrongLyrics: 'Look for other lyrics, and never show these again',
    WrongCover: 'Look for another cover, and never use this one again',
    FixDuplicates: 'Fix every copy of the song, as Library health does. Needs Delete on',
    CheckVersion: 'Check the file is the version its tags say. Changes nothing',
  });
});

test('the rows show names and details under a head row, with stars from None to 5 stars', () => {
  const { context, el } = page();
  context.renderLibraryActions([
    { Action: 'WrongSong', Name: 'Wrong song', Enabled: true, Rating: 2 },
    { Action: 'BetterQuality', Name: 'Better', Enabled: false, Rating: 0 },
    { Action: 'Shuffle', Name: 'Shuffle', Enabled: false, Rating: null },
    { Action: 'constructor', Name: 'x', Enabled: false, Rating: 0 },
  ]);
  const list = el('library-action-list');
  const head = list.firstElementChild;
  assert.equal(head.className, 'lib-actions-head');
  assert.equal(head.getAttribute('aria-hidden'), 'true');
  assert.deepEqual([...head.children].map(span => span.textContent), ['Action', 'Playlist name', 'Star', 'On']);

  const rows = [...list.querySelectorAll('.library-action-row')];
  assert.deepEqual(rows.map(row => row.querySelector('.source-title').textContent), ['Wrong song', 'Better quality', 'Shuffle', 'constructor']);
  assert.deepEqual(rows.map(row => row.querySelector('.source-detail').textContent), [
    'Replace it, and block the Soulseek user who sent it',
    'Replace it only with a better FLAC copy',
    '',
    '',
  ]);
  const [wrong] = rows;
  assert.deepEqual([...wrong.querySelectorAll('option')].map(option => option.textContent), ['None', '1 star', '2 stars', '3 stars', '4 stars', '5 stars']);
  assert.equal(wrong.querySelector('select').value, '2');
  assert.equal(wrong.querySelector('[data-action-field="Name"]').getAttribute('placeholder'), 'Playlist name');
  assert.deepEqual([...wrong.querySelectorAll('[aria-label]')].map(field => field.getAttribute('aria-label')),
    ['Wrong song playlist name', 'Wrong song star', 'Wrong song on']);
  assert.equal(list.innerHTML.includes('WrongSong'), false, 'no row prints the enum');

  context.renderLibraryActions([]);
  assert.equal(list.innerHTML, '', 'no head row over an empty list');
});

test('a row that cannot be saved is named by its action name', () => {
  const { context, el } = page();
  const error = el('library-action-error');
  context.renderLibraryActions([
    { Action: 'WrongSong', Name: 'Wrong song', Enabled: true, Rating: 3 },
    { Action: 'Keep', Name: 'Keep', Enabled: true, Rating: 3 },
  ]);
  assert.equal(context.syncLibraryActionsInput(), false);
  assert.equal(error.textContent, 'Wrong song and Keep both use 3 stars.');
  assert.equal(error.hidden, false);

  context.renderLibraryActions([
    { Action: 'Delete', Name: 'Delete', Enabled: true, Rating: 1 },
    { Action: 'WrongCover', Name: 'Cover', Enabled: true, Rating: 1 },
  ]);
  assert.equal(context.syncLibraryActionsInput(), false);
  assert.equal(error.textContent, 'Delete and Wrong cover both use 1 star.');

  context.renderLibraryActions([{ Action: 'WrongLyrics', Name: 'x'.repeat(81), Enabled: true, Rating: 0 }]);
  assert.equal(context.syncLibraryActionsInput(), false);
  assert.equal(error.textContent, 'Wrong lyrics has a playlist name longer than 80 characters.');

  context.renderLibraryActions([{ Action: 'Keep', Name: 'Keep', Enabled: true, Rating: 5 }]);
  assert.equal(context.syncLibraryActionsInput(), true);
  assert.equal(error.hidden, true);
  assert.equal(JSON.parse(el('library-actions-json').value)[0].Action, 'Keep', 'the saved value keeps the enum');
});

test('the history names each action and says when an action came from the dashboard', async () => {
  const entries = [
    { artist: 'A', title: 'One', action: 'WrongSong', dryRun: false, username: 'alice', via: 'dashboard', state: 'Done' },
    { artist: 'A', title: 'Two', action: 'Delete', dryRun: true, username: 'bob', via: null, state: 'Done' },
    { artist: 'A', title: 'Three', action: 'Keep', dryRun: false, username: 'carol', state: 'Done' },
    { artist: 'A', title: 'Four', action: 'FixDuplicates', dryRun: false, username: '', via: 'dashboard', state: 'Done' },
    { artist: 'A', title: 'Five', action: 'Shuffle', dryRun: false, username: null, state: 'Done' },
    { artist: 'A', title: 'Six', action: 'BetterQuality', dryRun: false, username: 'dave', via: 'app', state: 'Done' },
  ];
  const { context, el, calls } = page([respond(200, { entries })]);
  await context.showLibraryActionsHistory();
  assert.deepEqual(calls, [['/api/admin/library-actions', 'GET']]);
  const { head, rows } = table(el('library-actions-history'));
  assert.deepEqual(head, ['Song', 'Action', 'Who', 'Result']);
  assert.deepEqual(rows.map(row => [row[1], row[2]]), [
    ['Wrong song', 'alice (dashboard)'],
    ['Delete (rehearsal)', 'bob'],
    ['Keep', 'carol'],
    ['Fix duplicates', 'Not named (dashboard)'],
    ['Shuffle', 'Not named'],
    ['Better quality', 'dave'],
  ]);
});

test('the history says when nothing was done, and what failed in words', async () => {
  const text = shown => shown.el('library-actions-history').textContent.trim();

  let shown = page([respond(200, { entries: [] })]);
  await shown.context.showLibraryActionsHistory();
  assert.equal(text(shown), 'Nothing has been done yet.');

  shown = page([respond(403, { error: 'Only a Navidrome admin can read the history.' })]);
  await shown.context.showLibraryActionsHistory();
  assert.equal(text(shown), 'Only a Navidrome admin can read the history.');

  shown = page([respond(500, { error: 'HTTP 500 Internal Server Error' })]);
  await shown.context.showLibraryActionsHistory();
  assert.equal(text(shown), 'Octo could not load the history. Try again.');

  shown = page([Object.assign(new Error('fetch failed'), { noAnswer: true })]);
  await shown.context.showLibraryActionsHistory();
  assert.equal(text(shown), vm.runInContext('NO_ANSWER', shown.context));
});

test('a list with no words of its own says to try Refresh', async () => {
  const { context, el } = page([respond(500, {})]);
  await context.showSessionTable(el('library-actions-history'), '/api/admin/somewhere', ['A'], () => '');
  assert.equal(el('library-actions-history').textContent.trim(), "Couldn't load this list. Try Refresh.");
});

test('a rating that did nothing names its action, and the ratings list has its own words', async () => {
  const entry = { atUtc: '2026-12-01T10:00:00Z', artist: 'A', title: 'One', username: 'alice', rating: 2, action: 'WrongSong', reason: 'Ratings are off.' };
  let shown = page([respond(200, { entries: [entry] })]);
  await shown.context.showIgnoredRatings();
  assert.deepEqual(shown.calls, [['/api/admin/library-actions/ignored-ratings', 'GET']]);
  const { head, rows } = table(shown.el('ignored-ratings-list'));
  assert.deepEqual(head, ['When', 'Song', 'Who', 'Why']);
  assert.deepEqual(rows[0].slice(1), ['A - One', 'alice', '2 stars for Wrong song: Ratings are off.']);

  shown = page([respond(200, { entries: [] })]);
  await shown.context.showIgnoredRatings();
  assert.equal(shown.el('ignored-ratings-list').textContent.trim(), 'Every star rating lately was acted on, or there were none.');

  shown = page([respond(500, { error: 'HTTP 500' })]);
  await shown.context.showIgnoredRatings();
  assert.equal(shown.el('ignored-ratings-list').textContent.trim(), 'Octo could not load the ratings. Try again.');
});

test('Recent actions shows one list at a time, and a new pick loads at once after the first Show', async () => {
  const { el, calls } = page();
  const pick = value => {
    el('library-actions-show').value = value;
    el('library-actions-show').dispatchEvent(new Event('change', { bubbles: true }));
  };
  pick('ratings');
  await settle();
  assert.equal(calls.length, 0, 'nothing loads before the first Show');
  assert.equal(el('ignored-ratings-list').hidden, false);
  assert.equal(el('library-actions-history').hidden, true);

  el('library-actions-refresh').click();
  await settle();
  assert.deepEqual(calls.map(([path]) => path), ['/api/admin/library-actions/ignored-ratings']);

  pick('history');
  await settle();
  assert.deepEqual(calls.map(([path]) => path), ['/api/admin/library-actions/ignored-ratings', '/api/admin/library-actions']);
  assert.equal(el('library-actions-history').hidden, false);
  assert.equal(el('ignored-ratings-list').hidden, true);
});

test('Allow downloading again says what happened in words', async () => {
  const entry = { artist: 'A', title: 'One', action: 'Delete', username: 'alice', state: 'Done', blocksDownloads: true, key: 'k1' };
  const shown = page([
    respond(200, { entries: [entry] }),
    respond(409, { error: 'This song can already be downloaded.' }),
    respond(500, { error: 'HTTP 500' }),
    respond(200, {}),
    respond(200, { entries: [] }),
  ]);
  await shown.context.showLibraryActionsHistory();
  const button = shown.el('library-actions-history').querySelector('[data-allow-download]');
  const press = async () => { button.click(); await settle(); };

  await press();
  assert.deepEqual(shown.toasts.at(-1), ['This song can already be downloaded.', 'err']);
  assert.equal(button.disabled, false);
  await press();
  assert.deepEqual(shown.toasts.at(-1), ['Octo could not allow this download. Try again.', 'err']);
  await press();
  assert.deepEqual(shown.toasts.at(-1), ['It can be downloaded again.', 'ok']);
  assert.deepEqual(shown.calls.map(([path, method]) => `${method} ${path}`), [
    'GET /api/admin/library-actions',
    'POST /api/admin/library-actions/allow-download',
    'POST /api/admin/library-actions/allow-download',
    'POST /api/admin/library-actions/allow-download',
    'GET /api/admin/library-actions',
  ]);
});

test('Questions name songs, and their list has its own failure words', () => {
  const clicks = {};
  const drawn = [];
  const context = {
    esc,
    noticeKinds: {},
    noticeStates: {},
    noticeScore: () => '',
    document: { getElementById: id => ({ addEventListener: (kind, handler) => { clicks[`${id} ${kind}`] = handler; } }) },
    showSessionTable: (...args) => drawn.push(args),
  };
  vm.createContext(context);
  vm.runInContext(NOTICES, context);
  clicks['notices-refresh click']();
  const [, path, head, , summary, options] = drawn[0];
  assert.equal(path, '/api/admin/notices');
  assert.deepEqual([...head], ['Song', 'Why', 'Who', 'Answer']);
  assert.equal(options.fallback, 'Octo could not load the questions. Try again.');
  const line = summary({ duplicateScan: { atUtc: '2026-12-01T10:00:00Z', tracks: 120, groups: 1, complete: true } });
  assert.ok(line.endsWith(': 120 songs with a recording id, 1 group.'), line);
});

test('a rehearsed weekly upgrade reads "rehearsal"', () => {
  assert.match(source, /Rehearsed: 'rehearsal'/);
  assert.doesNotMatch(source, /Rehearsed: 'dry run'/);
});
