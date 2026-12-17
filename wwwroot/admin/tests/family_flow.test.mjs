// The Family pages' flow for bringing music and joining: the heads-up sheet a service tile opens
// before TuneMyMusic, the words against docs/import-guide.json and docs/import-words.json (and
// their .ru.json twins), the Keep copies here card and its notice, Getting started on the
// overview, leaving the family, who may be removed and how Members follows a removal, the
// invite's two ways, join step 3, the Bring your music name, the brand marks and the dashboard's
// import words.
//
//   node --test wwwroot/admin/tests/family_flow.test.mjs

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { words as loadWords } from './lib/family_words.mjs';
import { parseHtml } from './lib/mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const family = read('../../family/family.js');
const joinSource = read('../../family/join.js');
const DOCS = Object.fromEntries(['import-guide.json', 'import-guide.ru.json', 'import-words.json', 'import-words.ru.json']
  .map(name => [name, read(`../../../docs/${name}`)]));
const guideDoc = JSON.parse(DOCS['import-guide.json']);
const wordsDoc = JSON.parse(DOCS['import-words.json']);
const CATALOG = { en: JSON.parse(read('../../i18n/family/en.json')), ru: JSON.parse(read('../../i18n/family/ru.json')) };
const { i18n: EN } = await loadWords('en');

function piece(source, head, end = '\n  }\n') {
  const start = source.indexOf(head);
  const stop = source.indexOf(end, start);
  assert.ok(start > 0 && stop > start, `${head} is in the page`);
  return source.slice(start, stop + end.length);
}

const FAMILY_PARTS = [
  ...['var ROLE_WORDS = {', 'var OUTSIDE_WORDS = {', 'var STATE_WORDS = {', 'var VIEWS_INFO = {', 'var IMPORT_GUIDE = {', 'var IMPORT_WORDS = {']
    .map(head => piece(family, head, '\n  };\n')),
  ...['var START_HIDDEN = ', 'var whereCount = 0;', 'var membersPoll = '].map(head => piece(family, head, '\n')),
  ...[
    'function grouped(', 'function etaWords(', 'function cleanOnly(', 'function stillOpen(', 'function badge(',
    'function placeBadge(', 'function meter(', 'function countMeter(', 'function outsideWords(', 'function planLines(',
    'function pageHeader(', 'function card(', 'function switchControl(', 'function failed(', 'function confirmIn(',
    'function nextStep(', 'function startHidden(', 'function hideStart(', 'function gettingStarted(', 'function startCard(',
    'async function viewOverview(', 'function exportUrl(', 'function approvalLine(', 'function importGuide(', 'function headsUp(',
    'function countsLine(', 'function keepState(', 'function keepCard(', 'async function viewImport(', 'async function viewAccount(',
    'function focusPassword(', 'function loginCard(', 'function handOverCard(', 'function getOctoCard(', 'function leaveCard(',
    'function leaveSheet(', 'function randomTopic(', 'function ntfyCard(', 'function lastFmCard(', 'function listenBrainzCard(',
    'function passwordCard(', 'async function viewMembers(', 'function anyRemoving(', 'function memberCards(',
    'function watchRemovals(', 'async function refreshMembers(', 'function mayRemove(', 'async function addMemberSheet(',
    'function doneButton(', 'function footer(', 'function subLine(', 'function way(', 'function qrPanel(', 'function farPanel(',
    'function skeleton(', 'function errorLine(', 'function hostOf(', 'function linkChoice(', 'function addressBlock(',
    'function pickDefault(', 'function inviteDialog(', 'function memberCard(', 'function removeSheet(', 'function segmented(',
    'function rowsCard(', 'function setRow(',
  ].map(head => piece(family, head)),
].join('\n');

function world({ answers = {}, session = {}, hash = '' } = {}) {
  const document = parseHtml('<body></body>');
  document.createElementNS = (ns, tag) => document.createElement(tag);
  const stored = new Map();
  const timers = [];
  const context = vm.createContext({
    document,
    window: {
      OctoI18n: EN,
      localStorage: { getItem: key => (stored.has(key) ? stored.get(key) : null), setItem: (key, value) => { stored.set(key, String(value)); } },
      matchMedia: () => ({ matches: true }),
    },
    navigator: {},
    location: { hash, host: 'music.example.com' },
    fetch: () => new Promise(() => {}),
    requestAnimationFrame: run => run(),
    setTimeout: (run, ms) => { timers.push({ run, ms }); return timers.length; },
    clearTimeout: () => {},
    URL,
  });
  vm.runInContext(read('../../family/common.js'), context);
  const F = context.window.OctoFamily;
  F.clear = node => { node.replaceChildren(); return node; };
  const sheets = [];
  const toasts = [];
  const calls = [];
  const signIns = [];
  let routes = 0;
  F.openSheet = (title, body, options = {}) => {
    const sheet = { title, body, options, open: true, contains: node => body.contains(node) };
    sheets.push(sheet);
    return sheet;
  };
  F.closeSheet = () => sheets.forEach(sheet => { sheet.open = false; });
  F.toast = (words, bad) => toasts.push({ words, bad: Boolean(bad) });
  F.openDialog = () => {
    const parts = { title: F.el('h2'), sub: F.el('p'), body: F.el('div'), foot: F.el('div'), onClose() {}, isOpen: () => true };
    sheets.push({ dialog: parts, open: true });
    return parts;
  };
  Object.assign(context, {
    F,
    el: F.el,
    session: { username: 'alex', role: 'Member', managed: true, familyEnabled: true, owner: false, ...session },
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      const answer = answers[`${method} ${url}`];
      return (typeof answer === 'function' ? answer(body) : answer) ?? { ok: false, status: 404, data: { error: 'Not here.' } };
    },
    route: () => { routes += 1; },
    currentView: () => (/^#\/([a-z-]+)/.exec(context.location.hash) || [])[1] || 'overview',
    refreshFamily: () => {},
    renderSignIn: message => signIns.push(message),
  });
  vm.runInContext(FAMILY_PARTS, context);
  return { context, document, sheets, toasts, calls, signIns, stored, timers, routes: () => routes };
}

const ok = data => ({ ok: true, status: 200, data });
const fire = (node, type) => Promise.all([...(node._listeners.get(type) || [])].map(listener => listener.call(node, { target: node, preventDefault() {} })));
const words = node => node.textContent.replace(/\s+/g, ' ').trim();
const all = (root, selector) => [...root.querySelectorAll(selector)];
const named = (root, selector, text) => all(root, selector).find(node => words(node) === text);
const plain = value => JSON.parse(JSON.stringify(value));
const settle = () => new Promise(resolve => setImmediate(resolve));
const shownNotices = root => all(root, '.notice').filter(node => !node.hidden).map(words);
const posts = p => plain(p.calls.filter(call => call.method !== 'GET'));
const later = () => {
  let answer;
  const reply = new Promise(resolve => { answer = resolve; });
  return { reply: () => reply, answer: value => answer(value) };
};

const SERVICES = [
  { id: 'apple-music', name: 'Apple Music', tile: 'Apple Music', exportUrl: 'https://www.tunemymusic.com/transfer/apple-music-to-file' },
  { id: 'tidal', name: 'TIDAL', tile: '', exportUrl: 'https://www.tunemymusic.com/transfer/tidal-to-file' },
  { id: 'elsewhere', name: 'Elsewhere', tile: 'Elsewhere', exportUrl: 'https://elsewhere.example/transfer' },
];
const ZERO = { onServer: 0, playsFromWeb: 0, waiting: 0, keepable: 0, noCopy: 0, saving: 0, etaHoursIfAll: null, etaHoursLeft: null, destination: 'own', spaceUsedBytes: 0, spaceLimitBytes: 0, roomFor: 0 };
const ME = { username: 'alex', outsideMusic: 'StreamAndSave', ownerName: 'brandon', abilities: { addToLibrary: 'Direct', importPlaylists: true } };
const CLEAN = { ...ME, role: 'Member', abilities: { ...ME.abilities, cleanOnly: true } };
const ROAD = { id: 'oi1', name: 'Road trip', total: 10, have: 4, missing: 6, queued: 0, downloading: 0, done: 0, notFound: 0, getMissing: false, streamWithoutDownloading: true, matchedUtc: '2026-12-16T10:00:00Z' };
const CLEAN_LINE = 'Songs from the web can’t be checked for clean words, so they don’t play on accounts set to clean songs only.';

async function importPage(data = {}, me = ME, answers = {}) {
  const w = world({ answers: { 'GET /me/imports': ok({ services: SERVICES, lists: [], totals: ZERO, trickle: { state: 'idle', perHour: 20 }, ...data }), 'GET /me': ok(me), ...answers } });
  const main = w.document.createElement('main');
  await w.context.viewImport(main);
  return { ...w, main };
}

test('the guide and the import words on the page are the ones in docs/, in English and Russian', () => {
  const { context } = world();
  const keysOf = table => JSON.stringify(table).match(/imports\.[a-z0-9_.]+/g);
  const used = [...keysOf(context.IMPORT_GUIDE), ...keysOf(context.IMPORT_WORDS)];
  for (const [lang, suffix] of [['en', ''], ['ru', '.ru']]) {
    const docs = ['import-guide', 'import-words'].map(name => JSON.parse(DOCS[`${name}${suffix}.json`]));
    const shared = { strings: Object.assign({}, ...docs.map(doc => doc.strings)), plurals: Object.assign({}, ...docs.map(doc => doc.plurals)) };
    const page = CATALOG[lang];
    const pageKeys = [...Object.keys(page.strings), ...Object.keys(page.plurals)].filter(key => key.startsWith('imports.'));
    assert.deepEqual(pageKeys.sort(), [...new Set(used)].sort(), `${lang}: the page holds exactly the import words it uses`);
    for (const key of Object.keys(page.strings).filter(k => k.startsWith('imports.'))) assert.equal(page.strings[key], shared.strings[key], `${lang} ${key}`);
    for (const key of Object.keys(page.plurals).filter(k => k.startsWith('imports.'))) assert.deepEqual(page.plurals[key], shared.plurals[key], `${lang} ${key}`);
    for (const doc of docs) assert.deepEqual(Object.keys(doc), ['strings', 'plurals'], 'catalog shape');
  }
  for (const [name, text] of Object.entries(DOCS)) {
    assert.equal(createHash('sha256').update(text).digest('hex'), read(`../../../docs/${name}.sha256`).trim(), `${name} is the one its pin names`);
  }
  assert.deepEqual(Object.keys(guideDoc.strings).filter(key => key.startsWith('imports.guide.back_')).sort(),
    ['imports.guide.back_android', 'imports.guide.back_desktop', 'imports.guide.back_ios', 'imports.guide.back_web']);
  assert.deepEqual(wordsDoc.plurals['imports.result.title'], { one: 'Your {count} song is in', other: 'Your {count} songs are in' });
  assert.equal(wordsDoc.strings['imports.result.line'], '{a} are on this server. The other {b} play from the web when you press play, at lower quality, until a copy is kept.');
  assert.equal(wordsDoc.strings['imports.note.kid'], CLEAN_LINE);
  assert.doesNotMatch(DOCS['import-words.json'] + DOCS['import-guide.json'], /ready to play/i, 'a match is never promised as ready');
  const states = Object.keys(wordsDoc.strings).filter(key => key.startsWith('imports.state.'));
  assert.deepEqual([...new Set(states.map(key => key.split('.')[2]))], ['have', 'missing', 'queued', 'downloading', 'done', 'not_found', 'skipped']);
  for (const state of new Set(states.map(key => key.split('.')[2]))) {
    assert.deepEqual(states.filter(key => key.split('.')[2] === state).map(key => key.split('.')[3]), ['streaming', 'not_streaming']);
  }
});

test('a service tile shows its mark and opens the steps first; only Open TuneMyMusic leaves, then the upload has the focus', async () => {
  const p = await importPage();
  const tiles = all(p.main, '.imp-svc');
  assert.deepEqual(tiles.map(tile => words(tile)), ['Apple Music', 'TIDAL'], 'only TuneMyMusic pages are offered');
  assert.equal(tiles[0].querySelector('.imp-svc-mark use').getAttribute('href'), '#b-svc-apple-music');
  tiles[0].click();
  assert.equal(p.sheets.length, 1);
  const sheet = p.sheets[0];
  assert.equal(sheet.title[1], 'Bring your Apple Music');
  assert.equal(sheet.title[0].querySelector('use').getAttribute('href'), '#b-svc-apple-music');
  assert.equal(sheet.options.sub, 'This opens tunemymusic.com, which turns your lists into a file Octo reads.');
  assert.deepEqual(all(sheet.body, 'li').map(words), [
    'Tap Let’s Start, then pick Apple Music.',
    'Sign in to Apple Music, then choose the playlists and liked songs to bring.',
    'Pick Export to file, choose CSV, then tap Export.',
    'Save the file, then come back to Octo.',
  ]);
  assert.equal(words(sheet.body.querySelector('.fam-help')), 'Then upload the file below.');
  const [notNow, open] = sheet.options.foot;
  assert.equal(words(notNow), 'Not now');
  assert.equal(words(open), 'Open TuneMyMusic');
  assert.equal(open.getAttribute('href'), SERVICES[0].exportUrl);
  assert.equal(open.getAttribute('target'), '_blank');
  assert.match(open.getAttribute('rel'), /noopener/);
  assert.deepEqual(p.calls.map(call => call.method), ['GET', 'GET'], 'a tap calls nothing');

  notNow.click();
  assert.equal(sheet.open, false);
  assert.equal(all(p.main, '.imp-svc.selected').length, 0, 'Not now picks nothing');

  tiles[1].click();
  assert.equal(p.sheets[1].title[1], 'Bring your TIDAL');
  assert.equal(words(p.sheets[1].body.querySelector('li')), 'Tap Let’s Start, then pick TIDAL.', 'a blank tile uses the name');
  p.sheets[1].options.foot[1].click();
  assert.equal(p.sheets[1].open, false);
  assert.equal(p.document.activeElement, p.main.querySelector('#fam-imp-file'));
  const picked = all(p.main, '.imp-svc.selected');
  assert.deepEqual(picked.map(tile => words(tile)), ['TIDAL']);
  assert.equal(picked[0].getAttribute('aria-current'), 'true');
  assert.equal(p.context.location.hash, '');
});

test('the page and its nav say Bring your music, and the route stays #/import', async () => {
  const p = await importPage();
  assert.equal(p.context.VIEWS_INFO.import[0], 'family.nav.import');
  assert.equal(CATALOG.en.strings['family.nav.import'], 'Bring your music');
  assert.equal(CATALOG.ru.strings['family.nav.import'], 'Перенос музыки');
  assert.equal(words(p.main.querySelector('h1')), 'Bring your music');
  assert.ok(all(p.main, 'h2').map(words).includes('Where is your music now?'));
  assert.equal(words(p.main.querySelector('.fam-quiet')), 'No lists yet.');
  assert.match(family, /key: 'importPlaylists', title: 'family\.ability\.import_playlists\.title'/);
  assert.equal(CATALOG.en.strings['family.ability.import_playlists.title'], 'Can bring their music');
  assert.match(family, /you\.splice\(you\.indexOf\('library'\) \+ 1, 0, 'import'\)/);
  for (const old of ["'Import'", "'Get my music'", "'Import the list'", "'Import playlists'", "'Add member'", "role === 'Kid'", "role !== 'Kid'"]) {
    assert.ok(!family.includes(old), `${old} is gone`);
  }
});

test('each list says what plays from the web, what is being kept and what is not here yet', () => {
  const { context } = world();
  const list = extra => ({ total: 5661, have: 88, missing: 5573, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, ...extra });
  assert.equal(context.countsLine(list({})), '88 of 5,661 on this server · 5,573 not here yet');
  assert.equal(context.countsLine(list({ streamWithoutDownloading: true })), '88 on this server · 5,573 play from the web');
  assert.equal(context.countsLine(list({ streamWithoutDownloading: true, missing: 5533, queued: 30, downloading: 10 })), '88 on this server · 5,533 play from the web · 40 being kept');
  assert.equal(context.countsLine(list({ missing: 5561, notFound: 12 })), '88 of 5,661 on this server · 5,561 not here yet · 12 no copy found');
  assert.equal(context.countsLine({ total: 120, have: 100, done: 20, missing: 0, queued: 0, downloading: 0, notFound: 0 }), 'All 120 on this server');
});

test('Keep copies here says where copies go, how long it takes, and what it is doing', () => {
  const { context } = world();
  const data = (totals, extra) => ({ totals: { ...ZERO, keepable: 5573, playsFromWeb: 5573, etaHoursIfAll: 279, destination: 'shared', ...totals }, trickle: { state: 'idle', label: 'Idle', perHour: 20, done: 0, notFound: 0 }, lists: [{ getMissing: false }], ...extra });
  let state = context.keepState(data({}), ME);
  assert.equal(state.kind, 'ready');
  assert.equal(state.keepAll, 'Keep all 5,573');
  assert.equal(state.line, 'They go into the family library, so everyone in the family can play them. Octo keeps up to 20 an hour, so this takes at least 12 days. You can listen meanwhile.');
  assert.equal(context.keepState(data({ keepable: 40, playsFromWeb: 5573, waiting: 12 }), ME).keepAll, 'Keep all 40', 'only what a keep would take');
  state = context.keepState(data({ destination: 'own', spaceUsedBytes: 3.1e9, spaceLimitBytes: 50e9, roomFor: 1900 }), ME);
  assert.match(state.line, /^They go into your space \(.+ of .+ used\), which has room for about 1,900 more\. Octo stops when it’s full\. Octo keeps/);
  state = context.keepState(data({ destination: 'own', spaceUsedBytes: 50e9, spaceLimitBytes: 50e9 }), ME);
  assert.equal(state.kind, 'full');
  assert.match(state.line, /^Your space is full \(.+\)\. Ask brandon for more room\.$/);
  state = context.keepState(data({ keepable: 5533, playsFromWeb: 5533, saving: 40, etaHoursLeft: 30 }, { trickle: { state: 'waitingForSoulseek', label: 'Waiting for Soulseek', perHour: 20, done: 10, notFound: 0 } }), ME);
  assert.equal(state.kind, 'progress');
  assert.equal(state.line, '40 still to keep · at least 30 hours left');
  assert.equal(state.status, 'Waiting for Soulseek');
  const kept = { lists: [{ getMissing: true, streamWithoutDownloading: true }] };
  state = context.keepState(data({ keepable: 0, playsFromWeb: 173, onServer: 5488, noCopy: 173 }, kept), ME);
  assert.equal(state.kind, 'done');
  assert.equal(state.line, 'Done: 5,488 on this server, 173 with no copy found.');
  assert.equal(context.keepState(data({ keepable: 0, playsFromWeb: 1, onServer: 1, noCopy: 1 }, kept), ME).line, 'Done: 1 on this server, 1 with no copy found.');
  assert.equal(context.keepState(data({ keepable: 0, playsFromWeb: 0, onServer: 120 }, kept), ME).line, 'Done: 120 on this server.');
  assert.equal(context.keepState(data({ keepable: 0, playsFromWeb: 6, waiting: 4 }), ME), null, 'nothing to take and nothing kept: no card');
  assert.equal(context.keepState(data({}), { ...ME, outsideMusic: 'StreamOnly' }).line, 'This server plays songs from the web and doesn’t keep copies.');
  assert.equal(context.keepState(data({}), { ...ME, outsideMusic: 'Off' }).line, 'Songs found online are off on this server.');
  assert.equal(context.keepState(data({}, { trickle: { state: 'off', perHour: 0 } }), ME).line, 'Keeping copies is off on this server, so songs play from the web only. Ask brandon to turn it on.');
  state = context.keepState(data({}, { approval: { needed: true, by: 'Brandon' } }), ME);
  assert.equal(state.kind, 'approval');
  assert.equal(state.ask, 'Ask Brandon');
  state = context.keepState(data({}, { approval: { needed: true, by: 'Brandon', askedUtc: '2026-12-10T12:00:00Z' } }), ME);
  assert.equal(state.kind, 'asked');
  assert.equal(state.line, 'Asked Brandon on December 10. Octo starts once they say yes.');
  assert.equal(context.keepState(data({}), { ...ME, abilities: { addToLibrary: 'SaveOnly' } }), null);
  assert.equal(context.keepState({ lists: [] }, ME), null, 'an old server sends no totals');
});

test('a kept list whose last songs found no copy reads Done from the totals, after the queue has forgotten its jobs', async () => {
  const lists = [{ ...ROAD, have: 9, missing: 0, notFound: 1, getMissing: true }];
  const p = await importPage({ lists, totals: { ...ZERO, onServer: 9, playsFromWeb: 1, keepable: 0, noCopy: 1 }, trickle: { state: 'idle', perHour: 20, done: 0, notFound: 0 } });
  assert.equal(words(p.main.querySelector('.imp-keep-line')), 'Done: 9 on this server, 1 with no copy found.');
  assert.equal(all(p.main, '.imp-keep button').length, 0);
});

test('Keep all asks the server once, and each list has its two switches', async () => {
  const p = await importPage({ lists: [ROAD], totals: { ...ZERO, keepable: 6, playsFromWeb: 6, etaHoursIfAll: 1 } });
  assert.equal(words(p.main.querySelector('.imp-keep h2')), 'Keep copies here');
  const switches = all(p.main, '.imp-list-switches .fam-inline-switch').map(words);
  assert.deepEqual(switches, ['Play from the web', 'Keep copies of songs not on this server']);
  await fire(named(p.main, '.imp-keep button', 'Keep all 6'), 'click');
  assert.deepEqual(posts(p), [{ method: 'POST', url: '/me/imports/get-missing', body: { on: true } }]);
});

test('Pick lists instead puts the focus on the first list’s Keep copies switch', async () => {
  const p = await importPage({ lists: [ROAD], totals: { ...ZERO, keepable: 6, playsFromWeb: 6 } });
  await fire(named(p.main, '.imp-keep button', 'Pick lists instead'), 'click');
  assert.equal(p.document.activeElement.getAttribute('aria-label'), 'Keep copies of songs not on this server, Road trip');
  assert.deepEqual(posts(p), []);
});

test('Pause and Resume ask the server, and a paused keep shows no time left', async () => {
  const lists = [{ ...ROAD, getMissing: true, queued: 40, missing: 0 }];
  const totals = { ...ZERO, saving: 40, etaHoursLeft: 30 };
  let p = await importPage({ lists, totals, trickle: { state: 'paused', label: 'Paused', perHour: 20, done: 10 } });
  assert.equal(words(p.main.querySelector('.imp-keep-line')), '40 still to keep');
  assert.deepEqual(all(p.main, '.imp-keep .fam-badge').map(words), ['Paused']);
  assert.deepEqual(all(p.main, '.imp-keep button').map(words), ['Resume', 'Stop keeping']);
  await fire(named(p.main, '.imp-keep button', 'Resume'), 'click');
  assert.deepEqual(posts(p), [{ method: 'POST', url: '/me/imports/pause', body: { paused: false } }]);

  p = await importPage({ lists, totals, trickle: { state: 'running', label: 'Running', perHour: 20, done: 10 } });
  assert.equal(words(p.main.querySelector('.imp-keep-line')), '40 still to keep · at least 30 hours left');
  await fire(named(p.main, '.imp-keep button', 'Pause'), 'click');
  assert.deepEqual(posts(p), [{ method: 'POST', url: '/me/imports/pause', body: { paused: true } }]);
});

test('a list switch the server refuses flips back and says why', async () => {
  const refusal = { ok: false, status: 400, data: { ok: false, message: 'Importing playlists is off for this account.' } };
  const p = await importPage({ lists: [ROAD], totals: { ...ZERO, keepable: 6, playsFromWeb: 6 } }, ME, { 'POST /me/imports/oi1/get-missing': refusal });
  const keep = p.main.querySelector('.imp-list-switches input[aria-label^="Keep copies"]');
  assert.equal(keep.checked, false);
  keep.checked = true;
  await fire(keep, 'change');
  assert.deepEqual(posts(p), [{ method: 'POST', url: '/me/imports/oi1/get-missing', body: { on: true } }]);
  assert.equal(keep.checked, false, 'back to what the server holds');
  assert.equal(keep.disabled, false);
  assert.deepEqual(p.toasts.at(-1), { words: 'Importing playlists is off for this account.', bad: true });
});

test('an account set to clean songs only is told once that web songs do not play for it, and gets no Play from the web switch', async () => {
  const totals = { ...ZERO, keepable: 6, waiting: 6, etaHoursIfAll: 1 };
  const p = await importPage({ lists: [ROAD], totals }, CLEAN);
  assert.deepEqual(shownNotices(p.main), [CLEAN_LINE]);
  assert.deepEqual(all(p.main, '.imp-list-switches .fam-inline-switch').map(words), ['Keep copies of songs not on this server']);
  assert.equal(words(p.main.querySelector('.fam-list .fam-row-meta')), '4 of 10 on this server · 6 not here yet');
  assert.equal(p.context.keepState({ totals, trickle: { perHour: 20 }, lists: [ROAD] }, { ...CLEAN, outsideMusic: 'StreamOnly' }), null);
  assert.equal(p.context.keepState({ totals, trickle: { state: 'off', perHour: 0 }, lists: [ROAD] }, CLEAN).line, 'Keeping copies is off on this server. Ask brandon to turn it on.', 'never "play from the web only"');
  const kid = await importPage({ lists: [ROAD], totals }, { ...CLEAN, role: 'Kid' });
  assert.deepEqual(shownNotices(kid.main), [CLEAN_LINE]);
  const roleOnly = await importPage({ lists: [ROAD], totals }, { ...ME, role: 'Kid' });
  assert.deepEqual(shownNotices(roleOnly.main), [], 'the role alone does not decide it');
  assert.deepEqual(all(roleOnly.main, '.imp-list-switches .fam-inline-switch').map(words), ['Play from the web', 'Keep copies of songs not on this server']);
  const off = await importPage({ lists: [ROAD], totals }, { ...CLEAN, outsideMusic: 'Off' });
  assert.deepEqual(shownNotices(off.main), [], 'nothing plays from the web when outside music is Off');
});

test('the top notice shows only while keeping waits for the approver, and never promises web play where nothing plays from the web', async () => {
  const totals = { ...ZERO, keepable: 6, playsFromWeb: 6 };
  const approval = { needed: true, by: 'Brandon' };
  let p = await importPage({ lists: [ROAD], totals, approval });
  assert.deepEqual(shownNotices(p.main), ['Your lists are in and play from the web now. Brandon approves keeping copies.']);
  p = await importPage({ lists: [ROAD], totals, approval: { ...approval, askedUtc: '2026-12-10T12:00:00Z' } });
  assert.deepEqual(shownNotices(p.main), ['Your lists are in and play from the web now. Brandon approves keeping copies.']);
  p = await importPage({ lists: [ROAD], totals, approval: { needed: false, by: 'Brandon' } });
  assert.deepEqual(shownNotices(p.main), [], 'no approval needed: no notice');
  p = await importPage({ lists: [], totals, approval });
  assert.deepEqual(shownNotices(p.main), [], 'no lists yet: no notice');
  p = await importPage({ lists: [{ ...ROAD, streamWithoutDownloading: false }], totals, approval });
  assert.deepEqual(shownNotices(p.main), ['Your lists are in. Brandon approves keeping copies.']);
  p = await importPage({ lists: [ROAD], totals, approval }, CLEAN);
  assert.deepEqual(shownNotices(p.main), ['Your lists are in. Brandon approves keeping copies.', CLEAN_LINE]);
  assert.doesNotMatch(words(p.main), /play from the web/i);

  let loads = 0;
  const first = { services: SERVICES, lists: [ROAD], totals, trickle: { state: 'idle', perHour: 20 }, approval: { needed: false, by: 'Brandon' } };
  p = await importPage({}, ME, {
    'GET /me/imports': () => (loads++ ? new Promise(() => {}) : ok(first)),
    'POST /me/imports/text': ok({ ok: true, message: 'Your list is in' }),
  });
  p.main.querySelector('#fam-imp-text').value = 'Massive Attack - Teardrop';
  await fire(named(p.main, 'button', 'Add the list'), 'click');
  await settle();
  assert.deepEqual(p.toasts, [{ words: 'Your list is in', bad: false }]);
  assert.deepEqual(shownNotices(p.main), [], 'a new list shows no notice while the page loads again');
});

test('a removal still running reads Being removed with no actions; a stopped one says why and can be tried again', async () => {
  const w = world({ session: { role: 'Owner', username: 'brandon' }, answers: { 'DELETE /members/ann': { ok: true, status: 202, data: { working: true } } } });
  const ann = { username: 'ann', displayName: 'Ann', role: 'Member', joined: true, devices: 1, storageUsedBytes: 0, storageLimitGb: 0 };
  const running = w.context.memberCard({ ...ann, removing: true }, []);
  assert.ok(all(running, '.fam-badge').map(words).includes('Being removed'));
  assert.equal(running.querySelector('.fam-actions'), null);
  assert.equal(running.querySelector('button'), null);
  const stopped = w.context.memberCard({ ...ann, removeProblem: 'The music folder is not there.' }, []);
  assert.match(words(stopped), /Removing stopped: The music folder is not there\./);
  named(stopped, 'button', 'Try again').click();
  const sheet = w.sheets.at(-1);
  assert.equal(sheet.title, 'Remove Ann?');
  sheet.body.querySelector('#confirm-name').value = 'ann';
  await fire(sheet.body, 'submit');
  assert.equal(sheet.open, false);
  assert.deepEqual(w.toasts.at(-1), { words: 'Still moving Ann’s songs. They’ll be off the list when it’s done.', bad: false });
});

test('remove: already gone counts as removed, a 503 stays in the sheet with Try again, and a sheet closed meanwhile still hears the answer', async () => {
  const ann = { username: 'ann', displayName: 'Ann', role: 'Member', joined: true, devices: 1, storageUsedBytes: 0, storageLimitGb: 0 };
  const removing = reply => {
    const w = world({ session: { role: 'Owner', username: 'brandon' }, answers: { 'DELETE /members/ann': reply } });
    w.context.removeSheet(ann);
    const sheet = w.sheets.at(-1);
    sheet.body.querySelector('#confirm-name').value = 'ann';
    return { ...w, sheet, cancel: sheet.options.foot[0], button: sheet.options.foot[1] };
  };

  let p = removing({ ok: false, status: 404, data: { error: 'No such member.' } });
  await fire(p.sheet.body, 'submit');
  assert.equal(p.sheet.open, false);
  assert.deepEqual(p.toasts, [{ words: 'Ann is no longer in the family.', bad: false }]);

  p = removing({ ok: false, status: 503, data: { error: 'Busy.' } });
  await fire(p.sheet.body, 'submit');
  assert.equal(p.sheet.open, true);
  assert.equal(words(p.sheet.body.querySelector('.field-error')), 'Octo couldn’t finish that. Nothing is lost; try again.');
  assert.equal(words(p.button), 'Try again');
  assert.deepEqual(p.toasts, []);

  const slow = later();
  p = removing(slow.reply);
  const sent = fire(p.sheet.body, 'submit');
  assert.equal(p.cancel.disabled, true, 'Cancel waits for the answer');
  assert.equal(p.button.disabled, true);
  p.context.F.closeSheet();
  slow.answer({ ok: false, status: 503, data: { error: 'Busy.' } });
  await sent;
  assert.deepEqual(p.toasts, [{ words: 'Octo couldn’t finish that. Nothing is lost; try again.', bad: true }]);
  assert.equal(p.cancel.disabled, false);
});

test('while a removal runs, Members looks again every 5 s and swaps only the member cards, keeping an open menu', async () => {
  const ann = { username: 'ann', displayName: 'Ann', role: 'Member', joined: true, devices: 0, storageUsedBytes: 0, storageLimitGb: 0 };
  const bob = { ...ann, username: 'bob', displayName: 'Bob' };
  const cara = { ...ann, username: 'cara', displayName: 'Cara' };
  let members = [{ ...ann, removing: true }, bob, cara];
  const w = world({ hash: '#/members', session: { role: 'Owner', username: 'brandon', owner: true, publicUrl: 'https://music.example.com' }, answers: { 'GET /members': () => ok(members), 'GET /devices': ok([]) } });
  const main = w.document.createElement('main');
  w.document.querySelector('body').appendChild(main);
  await w.context.viewMembers(main);
  assert.deepEqual(w.timers.map(timer => timer.ms), [5000]);
  const header = main.querySelector('h1');
  const grid = main.querySelector('.fam-grid');
  const bobCard = grid.querySelector('[data-member="bob"]');
  const caraCard = grid.querySelector('[data-member="cara"]');
  bobCard.querySelector('details').setAttribute('open', '');

  members = [{ ...bob, playingNow: true }, { ...cara, playingNow: true }];
  w.timers[0].run();
  await settle();
  await settle();
  assert.equal(main.querySelector('h1'), header, 'the page is not drawn again');
  assert.equal(main.querySelector('.fam-grid'), grid);
  assert.deepEqual(all(grid, '.fam-member').map(node => node.getAttribute('data-member')), ['bob', 'cara'], 'Ann left');
  assert.equal(grid.querySelector('[data-member="bob"]'), bobCard, 'an open More menu stays as it is');
  assert.notEqual(grid.querySelector('[data-member="cara"]'), caraCard);
  assert.ok(all(grid.querySelector('[data-member="cara"]'), '.fam-badge').map(words).includes('Playing now'));
  assert.equal(w.routes(), 0);
  assert.equal(w.timers.length, 1, 'nothing left to wait for');

  members = [{ ...bob, removing: true }];
  const again = world({ hash: '#/members', session: { role: 'Owner', username: 'brandon', owner: true, publicUrl: 'https://music.example.com' }, answers: { 'GET /members': () => ok(members), 'GET /devices': ok([]) } });
  const away = again.document.createElement('main');
  again.document.querySelector('body').appendChild(away);
  await again.context.viewMembers(away);
  again.context.location.hash = '#/overview';
  again.timers[0].run();
  await settle();
  assert.equal(again.calls.filter(call => call.url === '/members').length, 1, 'another page asks nothing');
  assert.equal(again.timers.length, 1);
});

function overviewMe(extra) {
  return {
    username: 'alex', displayName: 'Alex', role: 'Member', managed: true, ownerName: 'brandon', listsImported: 0, songsWaiting: 0,
    storageUsedBytes: 0, requestsThisWeek: 0, outsideMusic: 'StreamAndSave',
    abilities: { importPlaylists: true, storageLimitGb: 0, addToLibrary: 'Direct', musicGoesTo: 'Own', requestQuality: 'Best', autoApprove: true, weeklyRequestLimit: 0, streamCap: 0, away: true, awayCap: 0, devicesAtOnce: 0, offlineCopies: true, downloadFiles: true, share: true, familyPlaylistsEdit: true, cleanOnly: false },
    ...extra,
  };
}

async function overview(me, devices = [], hidden = false) {
  const w = world({ answers: { 'GET /me': ok(me), 'GET /me/devices': ok(devices), 'GET /me/requests': ok([]) } });
  if (hidden) w.stored.set('octo.family.startHidden.alex', '1');
  const main = w.document.createElement('main');
  await w.context.viewOverview(main);
  return { ...w, main };
}

test('Getting started leads a new member to bring their music, then to the app, and hides for good', async () => {
  let p = await overview(overviewMe());
  const start = p.main.querySelector('.fam-start');
  assert.ok(start, 'the checklist replaces the first-app step');
  assert.equal(words(start.querySelector('h2')), 'Getting started');
  assert.deepEqual(all(start, '.fam-start-title').map(words), ['Done: You’re in brandon’s family', 'Bring your music', 'Get the Octo app']);
  const current = start.querySelector('[aria-current="step"]');
  assert.match(words(current), /Playlists and liked songs from Apple Music, Spotify and more\./);
  assert.equal(current.querySelector('a').getAttribute('href'), '#/import');
  assert.equal(words(current.querySelector('a')), 'Bring my music');

  p = await overview(overviewMe({ listsImported: 37, songsWaiting: 5573 }), [{ name: 'Phone' }]);
  assert.equal(words(p.main.querySelector('[aria-current="step"] .fam-start-title')), '5,573 songs can’t play yet', 'it replaces the all-set step too');
  assert.match(words(p.main.querySelector('[aria-current="step"]')), /Turn on Play from the web, or keep copies\./);

  p = await overview(overviewMe({ listsImported: 3, songsWaiting: 12, abilities: { ...overviewMe().abilities, cleanOnly: true } }), [{ name: 'Phone' }]);
  assert.match(words(p.main.querySelector('[aria-current="step"]')), /Keep copies, or ask brandon\./);
  assert.doesNotMatch(words(p.main.querySelector('.fam-start')), /Play from the web/);

  p = await overview(overviewMe({ listsImported: 2 }));
  const line = p.main.querySelector('.fam-start-line');
  assert.equal(words(line.querySelector('a')), 'Get the Octo app');
  assert.equal(line.querySelector('a').getAttribute('href'), '#/account?get');
  await fire(line.querySelector('[aria-label="Hide these steps"]'), 'click');
  assert.equal(p.stored.get('octo.family.startHidden.alex'), '1');
  assert.equal(p.routes(), 1);

  p = await overview(overviewMe(), [], true);
  assert.equal(p.main.querySelector('.fam-start'), null);
  assert.match(words(p.main.querySelector('.fam-next')), /Sign in on your first app/, 'hidden brings the old step back');

  p = await overview(overviewMe({ listsImported: 1 }), [{ name: 'Phone' }]);
  assert.match(words(p.main.querySelector('.fam-next')), /You are all set/, 'all done shows no checklist');

  p = await overview(overviewMe({ role: 'Owner' }), [{ name: 'Phone' }]);
  assert.equal(p.main.querySelector('.fam-start'), null, 'never for the owner');

  p = await overview(overviewMe({ abilities: { ...overviewMe().abilities, importPlaylists: false } }));
  assert.equal(words(p.main.querySelector('.fam-start-line a')), 'Get the Octo app', 'no music step without the ability');
  assert.equal(p.context.gettingStarted(overviewMe({ ownerName: ' ' }), [], false).items[0].title, 'You’re in the family');
  assert.equal(p.context.gettingStarted(overviewMe({ ownerName: ' ', listsImported: 1, songsWaiting: 2, abilities: { ...overviewMe().abilities, cleanOnly: true } }), [], false).current.desc, 'Keep copies, or ask the owner.');
  assert.equal(p.context.gettingStarted(overviewMe({ listsImported: undefined }), [{ name: 'Phone' }], false).current.id, 'music', 'unknown counts as not done');
});

async function account(me, leave, hash = '') {
  const w = world({ hash, answers: { 'GET /me': ok({ username: 'alex', ownerName: 'brandon', ntfyTopic: '', ...me }), 'POST /me/leave': leave } });
  const scrolled = [];
  Object.getPrototypeOf(w.document.createElement('section')).scrollIntoView = function () { scrolled.push(this); };
  const main = w.document.createElement('main');
  await w.context.viewAccount(main);
  return { ...w, main, scrolled, leaveButton: named(main, 'button', 'Leave the family') };
}

test('Leave the family shows only when the server says the member may leave', async () => {
  assert.equal((await account({})).leaveButton, undefined);
  assert.equal((await account({ mayLeave: false })).leaveButton, undefined);
  const p = await account({ mayLeave: true });
  assert.ok(p.leaveButton);
  assert.ok(named(p.main, 'h2', 'Get the Octo app'), 'the checklist’s Get Octo lands on this card');
});

test('Get Octo from Getting started scrolls Account to the Get the Octo app card', async () => {
  const p = await account({}, undefined, '#/account?get');
  assert.deepEqual(p.scrolled.map(node => words(node.querySelector('h2'))), ['Get the Octo app']);
  assert.deepEqual((await account({}, undefined, '#/account')).scrolled, []);
  assert.deepEqual((await account({}, undefined, '#/account?getting')).scrolled, [], 'only the get flag');
});

test('leaving needs the username typed, and a 204 signs the page out saying so', async () => {
  const p = await account({ mayLeave: true }, { ok: true, status: 204, data: null });
  p.leaveButton.click();
  const sheet = p.sheets.at(-1);
  assert.equal(sheet.title, 'Leave the family?');
  assert.deepEqual(all(sheet.body, '.fam-lines li').map(words), [
    'Your login stops working on every app and device.',
    'Your playlists, likes and imported lists are deleted. Requests still waiting are canceled.',
    'Octo stops keeping copies for you.',
    'Songs only you added stay with brandon.',
    'The owner can invite you again, but what is deleted does not come back.',
  ]);
  const input = sheet.body.querySelector('#confirm-leave');
  const button = sheet.options.foot[1];
  assert.equal(button.disabled, true);
  input.value = 'alx';
  await fire(input, 'input');
  assert.equal(button.disabled, true);
  input.value = ' Alex ';
  await fire(input, 'input');
  assert.equal(button.disabled, false);
  await fire(sheet.body, 'submit');
  assert.deepEqual(plain(p.calls.at(-1)), { method: 'POST', url: '/me/leave', body: { confirm: 'Alex' } });
  assert.equal(sheet.open, false);
  assert.equal(p.context.session, null);
  assert.equal(p.context.location.hash, '');
  assert.deepEqual(p.signIns, ['You left the family on music.example.com.']);
});

test('a refusal stays in the sheet in the server’s words; already gone counts as left', async () => {
  let p = await account({ mayLeave: true }, { ok: false, status: 403, data: { error: 'Ask brandon to remove your account.', code: 'kid' } });
  p.leaveButton.click();
  let sheet = p.sheets.at(-1);
  sheet.body.querySelector('#confirm-leave').value = 'alex';
  await fire(sheet.body, 'submit');
  assert.equal(words(sheet.body.querySelector('.field-error')), 'Ask brandon to remove your account.');
  assert.equal(sheet.open, true);
  assert.notEqual(p.context.session, null);

  p = await account({ mayLeave: true }, { ok: false, status: 503, data: { error: 'Busy.' } });
  p.leaveButton.click();
  sheet = p.sheets.at(-1);
  sheet.body.querySelector('#confirm-leave').value = 'alex';
  await fire(sheet.body, 'submit');
  assert.equal(words(sheet.body.querySelector('.field-error')), 'Octo couldn’t finish that. Nothing is lost; try again.');
  assert.equal(words(sheet.options.foot[1]), 'Try again');

  p = await account({ mayLeave: true }, { ok: true, status: 202, data: { working: true } });
  p.leaveButton.click();
  sheet = p.sheets.at(-1);
  sheet.body.querySelector('#confirm-leave').value = 'alex';
  await fire(sheet.body, 'submit');
  assert.deepEqual(p.signIns, ['You left the family on music.example.com.'], 'still finishing counts as left');

  p = await account({ mayLeave: true }, { ok: false, status: 403, data: { error: 'Only family members can leave.', code: 'not_member' } });
  p.leaveButton.click();
  sheet = p.sheets.at(-1);
  sheet.body.querySelector('#confirm-leave').value = 'alex';
  await fire(sheet.body, 'submit');
  assert.deepEqual(p.signIns, ['You left the family on music.example.com.']);
});

test('a leave sheet closed while Octo works still hears a refusal, as a toast', async () => {
  const slow = later();
  const p = await account({ mayLeave: true }, slow.reply);
  p.leaveButton.click();
  const sheet = p.sheets.at(-1);
  sheet.body.querySelector('#confirm-leave').value = 'alex';
  const sent = fire(sheet.body, 'submit');
  assert.equal(sheet.options.foot[0].disabled, true, 'Cancel waits for the answer');
  p.context.F.closeSheet();
  slow.answer({ ok: false, status: 403, data: { error: 'Ask brandon to remove your account.' } });
  await sent;
  assert.deepEqual(p.toasts, [{ words: 'Ask brandon to remove your account.', bad: true }]);
  assert.equal(words(sheet.body.querySelector('.field-error')), '');
  assert.notEqual(p.context.session, null);
});

test('Remove from the family shows only where the server allows it', () => {
  const { context } = world({ session: { role: 'CoAdmin', username: 'cara' } });
  assert.equal(context.mayRemove({ username: 'ann', role: 'Member' }), true);
  assert.equal(context.mayRemove({ username: 'dan', role: 'CoAdmin' }), false);
  assert.equal(context.mayRemove({ username: 'Cara', role: 'Member' }), false, 'not yourself');
  context.session.role = 'Owner';
  assert.equal(context.mayRemove({ username: 'dan', role: 'CoAdmin' }), true);
});

const LINKS = { anywhere: 'https://music.example.com/family/join#invite=a', home: 'http://192.168.1.20:5274/family/join#invite=h' };
const inviteAnswer = extra => ({ inviteDays: 7, anywhereAvailable: true, awayAllowed: true, publicUrl: 'https://music.example.com', links: LINKS, servers: { home: 'http://192.168.1.20:5274' }, ...extra });

function invite(answer, reset = false) {
  const w = world();
  w.context.inviteDialog({ displayName: 'Alex', username: 'alex' }, answer, reset);
  return { ...w, body: w.sheets.at(-1).dialog.body };
}

const far = body => body.querySelector('.fam-pair-info');

test('the invite offers two equal ways under one reach question, with no step numbers', () => {
  const p = invite(inviteAnswer());
  assert.equal(words(p.body.querySelector('.fam-where-label')), 'Will Alex listen away from home too?');
  assert.deepEqual(all(p.body, '.fam-where-text').map(words), ['Yes, anywhere', 'Only at home']);
  assert.equal(words(p.body.querySelector('.fam-qr-panel h3')), 'Alex is here with you');
  assert.equal(words(p.body.querySelector('.fam-qr-panel figcaption')), 'Alex scans this with their phone camera.');
  assert.equal(words(far(p.body).querySelector('h3')), 'Alex is somewhere else');
  assert.equal(words(far(p.body).querySelector('.fam-pop-line')), 'Send this link in a message.');
  assert.equal(far(p.body).querySelector('.fam-linkrow-a').getAttribute('href'), LINKS.anywhere);
  assert.equal(p.body.querySelector('.fam-way-n'), null);
  assert.equal(words(p.body.lastElementChild), 'Alex picks a name and password, gets the Octo app, then sees how to bring their music.');
  assert.equal(words(invite(inviteAnswer(), true).body.lastElementChild), 'Alex picks a new password, then signs in again on each app.');
});

test('a home-only link keeps its row and says where it works, in each of the three cases', () => {
  const p = invite(inviteAnswer());
  named(p.body, '.fam-where-opt', 'Only at home').click();
  assert.equal(words(far(p.body).querySelector('h3')), 'Send Alex a link');
  assert.equal(words(far(p.body).querySelector('.fam-pop-line')), 'It opens only on your home Wi-Fi. Pick “Yes, anywhere” to send one that works from anywhere.');
  assert.equal(far(p.body).querySelector('.fam-linkrow-a').getAttribute('href'), LINKS.home);
  assert.equal(words(p.body.querySelector('.fam-where-uses')), 'Alex’s link and app use your home address, so they work only on your home Wi-Fi.');

  const locked = invite(inviteAnswer({ awayAllowed: false, anywhereAvailable: false, links: { home: LINKS.home } }));
  assert.equal(locked.body.querySelector('.fam-where'), null, 'nothing to choose');
  assert.equal(words(far(locked.body).querySelector('.fam-pop-line')), 'Alex can listen only on your home Wi-Fi, so this link works there.');
  assert.ok(far(locked.body).querySelector('.fam-linkrow'));

  const noAddress = invite(inviteAnswer({ anywhereAvailable: false, publicUrl: null }));
  assert.equal(words(far(noAddress.body).querySelector('.fam-pop-line')), 'It opens only on your home Wi-Fi.');
  assert.ok(far(noAddress.body).querySelector('.fam-linkrow'));
  assert.match(words(far(noAddress.body).querySelector('.fam-needs-address')), /^Set your outside address first/);
});

async function joinDone(session, me) {
  const document = parseHtml('<body></body>');
  document.createElementNS = (ns, tag) => document.createElement(tag);
  const context = vm.createContext({ document, window: { scrollTo() {}, OctoI18n: EN }, navigator: {}, location: { hash: '', host: 'music.example.com' }, fetch: () => new Promise(() => {}) });
  vm.runInContext(read('../../family/common.js'), context);
  const F = context.window.OctoFamily;
  F.clear = node => { node.replaceChildren(); return node; };
  const calls = [];
  F.api = async (method, url) => {
    calls.push(`${method} ${url}`);
    return url === '/session' ? ok(session) : ok(me);
  };
  Object.assign(context, { F, el: F.el, root: F.el('div'), page: F.el('div') });
  vm.runInContext(['var STEPS = 3;', ...['function progress(', 'function heading(', 'function go(', 'function show(', 'async function renderDone('].map(head => piece(joinSource, head))].join('\n'), context);
  await context.renderDone('Alex');
  return { root: context.root, calls };
}

test('join step 3 points at bringing music only for someone who can and has not yet', async () => {
  const fresh = await joinDone({ importPlaylists: true }, { listsImported: 0 });
  assert.deepEqual(fresh.calls.sort(), ['GET /me', 'GET /session']);
  assert.equal(words(fresh.root.querySelector('h1')), 'You’re all set');
  assert.equal(words(fresh.root.querySelector('.hz-sub')), 'Welcome, Alex. Next, bring your music over from Apple Music, Spotify and more.');
  assert.equal(words(fresh.root.querySelector('a.hz-go')), 'Bring my music');
  assert.equal(fresh.root.querySelector('a.hz-go').getAttribute('href'), '/family/#/import');
  assert.equal(fresh.root.querySelector('.hz-help a').getAttribute('href'), '/family/');
  for (const [session, me] of [[{ importPlaylists: false }, { listsImported: 0 }], [{ importPlaylists: true }, { listsImported: 3 }]]) {
    const old = await joinDone(session, me);
    assert.equal(words(old.root.querySelector('a.hz-go')), 'Open my Family page');
    assert.match(words(old.root.querySelector('.hz-sub')), /Your music is ready on every app you sign in to\./);
  }
});

test('white marks take the page ink on the Family tiles and the brand ink token on the dashboard', () => {
  assert.match(read('../../family/family.css'), /\.fam \.imp-svc-mark \{[^}]*color: var\(--ink\);/);
  const admin = read('../admin.css');
  const migration = read('../migration.css');
  assert.match(admin, /:root \{[^}]*\n {2}--brand-ink: #fff;\n/);
  assert.match(admin, /\.imp-logo \{[^}]*color: var\(--brand-ink\); \}/);
  assert.match(admin, /\n\.toast-brand-svg \{ color: var\(--brand-ink\); \}\n/);
  assert.match(migration, /\.mig-source-logo svg \{[^}]*color: var\(--brand-ink\);\n\}/);
  assert.match(migration, /\.mig-people-logo \{[^}]*color: var\(--brand-ink\);\n\}/);
  assert.doesNotMatch(admin + migration, /(?:imp-logo|toast-brand-svg|mig-source-logo svg|mig-people-logo) \{[^}]*color: #fff/);
  for (const name of ['svc-tidal', 'svc-qobuz']) {
    const svg = read(`../../../scripts/admin-icons/brands/${name}.svg`);
    assert.match(svg, /fill="currentColor"/);
    assert.doesNotMatch(svg, /#FFFFFF/i);
  }
});

test('the dashboard says Not on this server yet, No copy found and Kept for imported songs', () => {
  const admin = read('../admin.js');
  const states = vm.runInNewContext(`(${/const impStateWords = (\{[^}]*\});/.exec(admin)[1]})`);
  assert.deepEqual(plain(states), { have: 'In your library', missing: 'Not on this server yet', queued: 'Waiting', downloading: 'Fetching', done: 'Kept', notFound: 'No copy found', skipped: 'Skipped' });
  assert.ok(admin.includes("missing ? 'not on this server yet' : 'not on this server, so nothing to keep'"), 'the result card');
  assert.ok(admin.includes('`${list.missing} not on this server yet`') && admin.includes('`${list.notFound} no copy found`'), 'each list row');
  assert.ok(admin.includes("[t.done, 'kept'], [t.notFound, 'no copy found']"), 'the trickle tally');
  for (const old of ["[t.done, 'fetched']", "[t.notFound, 'not found']", '`${list.missing} missing`', '`${list.notFound} not found`', "'missing, so nothing to fetch'"]) {
    assert.ok(!admin.includes(old), `${old} is gone`);
  }
  assert.match(read('../index.html'), /id="imp-retry" hidden>Look for copies again</);
});

test('Yandex Music has its mark in the sprite and on the dashboard, and the same four steps on the Family page', async () => {
  const marks = read('../icons.svg').split('\n')
    .filter(line => line.startsWith('<symbol id="b-svc-'))
    .map(line => /^<symbol id="b-svc-([^"]+)"/.exec(line)[1]);
  const badges = /\nconst IMP_BADGES = new Set\(\[([^\]]*)\]\);\n/.exec(read('../admin.js'))[1]
    .split(',').map(id => id.trim().replace(/^'|'$/g, ''));
  assert.ok(marks.includes('yandex-music'), 'b-svc-yandex-music is in the sprite');
  assert.deepEqual([...badges].sort(), [...marks].sort(), 'every service mark in the sprite has its dashboard badge');
  assert.match(read('../icons.svg'), /\n<symbol id="b-svc-yandex-music" viewBox="0 0 48 48"><path fill="#FFBC0D" d="M [^"]+ Z"\/><\/symbol>\n/);

  const yandex = { id: 'yandex-music', name: 'Yandex Music', tile: 'Yandex Music', exportUrl: 'https://www.tunemymusic.com/transfer/yandex-music-to-file' };
  const p = await importPage({ services: [yandex] });
  const tiles = all(p.main, '.imp-svc');
  assert.deepEqual(tiles.map(tile => words(tile)), ['Yandex Music']);
  assert.equal(tiles[0].querySelector('.imp-svc-mark use').getAttribute('href'), '#b-svc-yandex-music');
  tiles[0].click();
  const sheet = p.sheets[0];
  assert.equal(sheet.title[1], 'Bring your Yandex Music');
  assert.equal(sheet.title[0].querySelector('use').getAttribute('href'), '#b-svc-yandex-music');
  assert.deepEqual(all(sheet.body, 'li').map(words), [
    'Tap Let’s Start, then pick Yandex Music.',
    'Sign in to Yandex Music, then choose the playlists and liked songs to bring.',
    'Pick Export to file, choose CSV, then tap Export.',
    'Save the file, then come back to Octo.',
  ]);
  assert.equal(sheet.options.foot[1].getAttribute('href'), yandex.exportUrl);
});
