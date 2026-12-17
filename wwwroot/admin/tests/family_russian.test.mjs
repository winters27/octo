// The Family page in Russian, state by state: the whole page (index.html, its scripts in order,
// the real words loader and the catalogs on disk) runs in the node test DOM against a fake server
// that answers in Russian, and every text node, title, aria-label, placeholder and alt a person
// can read, every sheet title and every toast holds no Latin word beyond the brand list and the
// seed data below. The same page switches from English to Russian in place, and the loader warns
// about no missing key or value on the way. These run with the 1.18.0 English pin lifted (PLAN
// §4.15); the last test opens the page as shipped: English, with no language control.
//
//   node --test wwwroot/admin/tests/family_russian.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { familyPage } from './lib/family_page.mjs';

const BRANDS = JSON.parse(readFileSync(new URL('../../../crates/octo-core/i18n/brands.json', import.meta.url), 'utf8'));
const SEEDS = [
  'English', 'alex', 'anya', 'boris', 'kira', 'music.example.com', 'https://music.example.com', 'http://192.168.1.20:5274',
  'https://winters27.github.io/octo/fdroid/repo', 'alex-topic', '/members', 'Europe/Moscow', '/music', 'https://api.listenbrainz.org',
  'https://music.example.com/family/join#t=abc', 'http://192.168.1.20:5274/family/join#t=abc',
];
const LATIN = /[A-Za-z]{2,}/;
const ADDRESS_PIECE = /^[\w.~:/?#=&%-]*[/#:][\w.~:/?#=&%-]*$/;

function latinLeft(text) {
  if (ADDRESS_PIECE.test(text)) return null;
  let left = text;
  for (const name of [...BRANDS, ...SEEDS].sort((a, b) => b.length - a.length)) left = left.split(name).join(' ');
  return LATIN.test(left) ? left : null;
}

function english(page, state) {
  return page.shown().filter(item => latinLeft(item.text)).map(item => `${state}: ${item.where}: ${item.text}`);
}

const NOW = Date.now();
const ago = minutes => new Date(NOW - minutes * 60000).toISOString();

const ABILITIES = {
  addToLibrary: 'Request', musicGoesTo: 'Own', requestQuality: 'Best', autoApprove: false, weeklyRequestLimit: 10, streamCap: 320,
  away: true, awayCap: 160, devicesAtOnce: 2, offlineCopies: true, downloadFiles: false, share: false, importPlaylists: true,
  cleanOnly: false, familyPlaylistsEdit: true, manageFamily: false, approveRequests: false, storageLimitGb: 50, instantFromFamily: true,
};
const MEMBER = { username: 'alex', displayName: 'Алекс', role: 'Member', managed: true, familyEnabled: true, owner: false, manager: false, approver: false, importPlaylists: true };
const OWNER = { username: 'boris', displayName: 'Борис', role: 'Owner', managed: false, familyEnabled: true, owner: true, manager: true, approver: true, publicUrl: 'https://music.example.com', dashboardPort: null };
const LOGIN = { username: 'alex', awayAllowed: true, anywhereAvailable: true, servers: { home: 'http://192.168.1.20:5274', anywhere: 'https://music.example.com' } };
const SONG = { id: 's1', title: 'Группа крови', artist: 'Кино', album: 'Группа крови', size: 8400000, coverArt: '' };
const DEVICES = [
  { id: 'd1', name: 'Телефон', app: 'Octo', username: 'alex', lastSeen: ago(3), firstSeen: ago(60 * 24), place: 'Away', quality: 'Account', playing: { title: 'Кукушка', artist: 'Кино' } },
  { id: 'd2', name: '', app: 'Symfonium', username: 'alex', lastSeen: ago(60 * 30), firstSeen: ago(60 * 24 * 2), place: 'Home', quality: 'App', playing: null },
];
const REQUESTS = [
  { id: 'r1', state: 'Pending', title: 'Звезда по имени Солнце', artist: 'Кино', album: 'Звезда', created: ago(90), quality: 'Best', username: 'alex', displayName: 'Алекс', kind: 'Song', note: 'Очень нужно' },
  { id: 'r2', state: 'Done', title: 'Кукушка', artist: 'Кино', created: ago(60 * 26), quality: 'Flac', username: 'alex', displayName: 'Алекс' },
  { id: 'r3', state: 'Failed', title: 'Восьмиклассница', artist: 'Кино', created: ago(60 * 50), quality: 'Mp3', failure: 'Копия не найдена.', username: 'alex', displayName: 'Алекс' },
  { id: 'r4', state: 'Approved', title: 'Пачка сигарет', artist: 'Кино', created: ago(5), quality: 'Best', username: 'anya', displayName: 'Аня', kind: 'Fix', fix: { issue: 'wrongVersion', mismatch: 'clean' } },
  { id: 'r5', state: 'Pending', kind: 'Import', target: 'imports:all', title: '12 songs from 3 lists', titleWords: '12 треков, плейлистов: 3', created: ago(10), quality: 'Best', username: 'alex', displayName: 'Алекс' },
];
const ME = {
  username: 'alex', displayName: 'Алекс', role: 'Member', managed: true, ownerName: 'Борис', listsImported: 2, songsWaiting: 5573, storageUsedBytes: 3.1e9,
  requestsThisWeek: 3, outsideMusic: 'StreamAndSave', ntfyTopic: 'alex-topic', mayLeave: true, abilities: ABILITIES,
  quality: { home: 'Original', away: 'Standard', familyLimitKbps: 320, familyAwayLimitKbps: 160 },
};
const ZERO = { onServer: 0, playsFromWeb: 0, waiting: 0, keepable: 0, noCopy: 0, saving: 0, etaHoursIfAll: null, etaHoursLeft: null, destination: 'own', spaceUsedBytes: 0, spaceLimitBytes: 0, roomFor: 0 };
const IMPORTS = {
  services: [
    { id: 'apple-music', name: 'Apple Music', tile: 'Apple Music', exportUrl: 'https://www.tunemymusic.com/ru/transfer/apple-music-to-file' },
    { id: 'yandex-music', name: 'Яндекс Музыка', tile: 'Яндекс Музыка', exportUrl: 'https://www.tunemymusic.com/ru/transfer/yandex-music-to-file' },
  ],
  lists: [
    { id: 'oi1', name: 'В дорогу', total: 5661, have: 88, missing: 5573, queued: 0, downloading: 0, done: 0, notFound: 12, getMissing: false, streamWithoutDownloading: true, matchedUtc: ago(30) },
    { id: 'oi2', name: 'Любимые треки из Spotify', total: 120, have: 100, missing: 0, queued: 10, downloading: 2, done: 8, notFound: 0, getMissing: true, streamWithoutDownloading: false, matchedUtc: ago(300) },
  ],
  totals: { ...ZERO, onServer: 188, playsFromWeb: 5573, keepable: 5573, etaHoursIfAll: 279, spaceUsedBytes: 3.1e9, spaceLimitBytes: 50e9, roomFor: 1900 },
  trickle: { state: 'running', label: 'Сохраняем копии', perHour: 20, done: 10, notFound: 1 },
  approval: { needed: true, by: 'Борис', askedUtc: ago(60 * 24) },
};
const ROLLUP = {
  plays: 412, hours: 23.5, uniqueSongs: 180, days: 30, libraryShare: 0.8, hearted: [{ title: 'Кукушка', artist: 'Кино', songId: 's2', coverId: '' }], hoursBefore: 20.1,
  change: { kind: 'up', percent: 17, since: '2026-11-01' }, firstPlay: '2026-10-01', currentStreak: 3, bestStreak: 9,
  longestSession: { minutes: 95, start: '2026-12-10T19:00:00Z', songs: 21 },
  perDay: Array.from({ length: 30 }, (_, i) => ({ day: `2026-11-${String(i + 1).padStart(2, '0')}`, hours: (i % 5) * 0.4 })),
  grid: Array.from({ length: 7 }, (_, day) => Array.from({ length: 24 }, (__, hour) => (day + hour) % 4)),
  topArtists: [{ name: 'Кино', plays: 120, coverId: '' }], topSongs: [{ title: 'Кукушка', artist: 'Кино', plays: 40, songId: 's2' }],
  artists: 12, genres: [{ name: 'Рок', hours: 10 }], untaggedHours: 1.5,
  apps: [{ name: 'Octo', platform: 'android', share: 0.7 }, { name: 'Internet radio', platform: '', share: 0.3 }],
};
const LISTENING = { recording: true, keepDays: 90, ranges: [7, 30, 90], timeZone: 'Europe/Moscow', timeZoneName: 'Europe/Moscow', utcOffsetMinutes: 180, rollup: ROLLUP, people: [{ username: 'alex', name: 'Алекс', plays: 412, hours: 23.5, topArtist: 'Кино' }] };

const memberAnswers = {
  'GET /session': MEMBER,
  'GET /me': ME,
  'GET /me/devices': DEVICES,
  'GET /me/requests': REQUESTS,
  'GET /me/login': LOGIN,
  'GET /me/library': { songs: [SONG], total: 1, usedBytes: 3.1e9, limitBytes: 50e9 },
  'GET /me/saved': { songs: [{ ...SONG, id: 'ext-deezer-1' }], albums: [{ id: 'al1', name: 'Звезда по имени Солнце', artist: 'Кино', songCount: 10, coverArt: '' }] },
  'GET /me/imports': IMPORTS,
  'GET /me/keep-ready': { enabled: true, listeningOn: true, mostPlayed: true, lists: [{ id: 'p1', name: 'Вечер', kind: 'import', picked: true, outside: 40, flacReady: 12, previewsReady: 3, byMostPlayed: false }] },
  'GET /me/lastfm': { available: true, user: { connected: true, lastFmUser: 'alex' } },
  'GET /me/listenbrainz': { configured: true, enabled: true, libraryPlays: false, server: 'https://api.listenbrainz.org', servers: [], trouble: null },
  'GET /me/listening': LISTENING,
  'GET /playlists': [{ id: 'pl1', name: 'Семейный вечер', songCount: 21, createdBy: 'anya', approveAdditions: true }],
};

const MEMBERS = [
  { username: 'alex', displayName: 'Алекс', role: 'Member', joined: true, devices: 2, storageUsedBytes: 3.1e9, storageLimitGb: 50, pendingRequests: 1, playingNow: true, musicGoesTo: 'Own' },
  { username: 'anya', displayName: 'Аня', role: 'Kid', joined: false, devices: 0, storageUsedBytes: 0, storageLimitGb: 5, pendingRequests: 0, needsPassword: true },
  { username: 'kira', displayName: 'Кира', role: 'Listener', joined: true, devices: 1, storageUsedBytes: 0, storageLimitGb: 10, removeProblem: 'Папка с музыкой недоступна.' },
];
const ownerAnswers = {
  'GET /session': OWNER,
  'GET /me': { ...ME, username: 'boris', displayName: 'Борис', role: 'Owner', managed: false, abilities: { ...ABILITIES, manageFamily: true, approveRequests: true } },
  'GET /members': MEMBERS,
  'GET /devices': DEVICES,
  'GET /requests': REQUESTS,
  'GET /requests?state=Pending': REQUESTS.slice(0, 1),
  'GET /load': { streams: [{ username: 'alex', device: 'Телефон', songTitle: 'Кукушка', place: 'Away', kbps: 160 }], queue: [], shim: { active: 1, limit: 2, ytdlpRunning: 1 }, uploadKbps: 160 },
  'GET /unrated': { count: 2 },
  'GET /playlists': memberAnswers['GET /playlists'],
  'GET /listening': LISTENING,
  'GET /libraries': [{ id: 1, name: 'Медиатека', path: '/music' }],
  'GET /accounts': [],
  'POST /members/anya/invite': {
    inviteDays: 7, awayAllowed: true, anywhereAvailable: true, publicUrl: 'https://music.example.com', servers: { home: 'http://192.168.1.20:5274' },
    links: { anywhere: 'https://music.example.com/family/join#t=abc', home: 'http://192.168.1.20:5274/family/join#t=abc' },
  },
};

const MEMBER_VIEWS = ['overview', 'listening', 'devices', 'requests', 'saved', 'library', 'import', 'ready', 'quality', 'account'];
const OWNER_VIEWS = ['overview', 'members', 'inbox', 'all-devices', 'playlists', 'activity', 'everyone-listening'];

async function visit(page, views) {
  const found = [];
  for (const view of views) {
    await page.go(`#/${view}`);
    found.push(...english(page, view));
    assert.ok(page.doc.querySelector('main h1'), `${view} drew its page`);
  }
  return found;
}

test('every page a member opens is Russian, with no Latin word and no missing key', async () => {
  const page = await familyPage({ lang: 'ru', answers: memberAnswers, hash: '#/overview' });
  const found = await visit(page, MEMBER_VIEWS);
  assert.deepEqual(found, []);
  assert.deepEqual(page.warnings, []);
  assert.deepEqual(page.errors, []);
  assert.equal(page.doc.documentElement.getAttribute('lang'), 'ru');
  assert.ok(page.calls.filter(call => call.method !== 'NAVIGATE').every(call => call.headers['X-Octo-Language'] === 'ru'), 'every call asks for Russian');
  await page.go('#/requests');
  assert.ok(page.shown().some(item => item.text === '12 треков, плейлистов: 3'), 'an ask for every list shows the server\'s titleWords');
});

test('every page the owner opens is Russian, with no Latin word and no missing key', async () => {
  const page = await familyPage({ lang: 'ru', answers: ownerAnswers, hash: '#/overview' });
  const found = await visit(page, OWNER_VIEWS);
  assert.deepEqual(found, []);
  assert.deepEqual(page.warnings, []);
  assert.deepEqual(page.errors, []);
});

test('the sign-in card, a guest and Family turned off are Russian too', async () => {
  const signIn = await familyPage({ lang: 'ru', answers: { 'GET /session': { status: 401, data: { error: 'Войдите снова.' } } } });
  assert.deepEqual(english(signIn, 'sign-in'), []);
  assert.ok(signIn.doc.querySelector('.hz-stack .octo-globe'), 'the sign-in card has the language control');
  const guest = await familyPage({ lang: 'ru', answers: { 'GET /session': { ...MEMBER, managed: false, role: 'Unmanaged' }, 'GET /me/devices': DEVICES } });
  assert.deepEqual(english(guest, 'guest'), []);
  const off = await familyPage({ lang: 'ru', answers: { 'GET /session': { ...OWNER, familyEnabled: false }, 'GET /members': [] }, hash: '#/members' });
  assert.deepEqual(english(off, 'family off'), []);
  for (const page of [signIn, guest, off]) assert.deepEqual(page.warnings, []);
});

test('the sheets, dialogs and toasts a person opens are Russian', async () => {
  const page = await familyPage({ lang: 'ru', answers: { ...ownerAnswers, 'POST /members': { status: 409, data: { error: 'Такое имя уже занято.' } } }, hash: '#/members' });
  const found = [];
  const open = async (state, button) => {
    assert.ok(button, `${state}: its button is on the page`);
    await page.click(button);
    assert.ok(page.doc.getElementById('sheet').hasAttribute('open'), `${state} opened`);
    found.push(...english(page, state));
    page.doc.getElementById('sheet').close();
  };
  const byText = (selector, key, args) => [...page.doc.querySelectorAll(selector)].find(node => node.textContent.replace(/\s+/g, ' ').trim() === page.i18n.t(key, args));
  await open('add member', byText('button', 'family.members.add'));
  await open('invite', byText('button', 'family.member.send_link'));
  await page.go('#/account');
  found.push(...english(page, 'account as owner'));
  const member = await familyPage({
    lang: 'ru',
    answers: { ...memberAnswers, 'PUT /me/quality': body => ({ ...ME.quality, ...body }), 'POST /me/requests': { state: 'Pending' } },
    hash: '#/quality',
  });
  await member.click(member.doc.querySelector('main .fam-seg button:not(.active)'));
  assert.equal(member.toasts.length, 1, 'saving a quality says so');
  await member.go('#/import');
  await member.click(member.doc.querySelector('.imp-svc'));
  found.push(...english(member, 'heads-up sheet'));
  member.doc.getElementById('sheet').close();
  await member.go('#/account');
  const leave = [...member.doc.querySelectorAll('button')].find(node => node.textContent.trim() === member.i18n.t('family.leave.title'));
  await member.click(leave);
  found.push(...english(member, 'leave sheet'));
  found.push(...member.toasts.map(text => latinLeft(text) && `toast: ${text}`).filter(Boolean));
  assert.deepEqual(found, []);
  assert.deepEqual([...page.warnings, ...member.warnings], []);
  assert.deepEqual([...page.errors, ...member.errors], []);
});

test('the page switches from English to Russian in place, keeping the route, and every word follows', async () => {
  const page = await familyPage({ lang: 'en', answers: memberAnswers, hash: '#/import' });
  assert.equal(page.doc.querySelector('main h1').textContent, 'Bring your music');
  assert.ok(english(page, 'en').length > 20, 'the English page is English');
  const globe = page.doc.querySelector('.sidebar-footer .octo-globe-pick');
  assert.ok(globe, 'the language control sits in the sidebar');
  assert.ok(page.doc.querySelector('.fam-topbar .octo-globe-pick'), 'and in the phone top bar');
  assert.equal(await page.i18n.choose('ru'), true);
  await page.settle();
  assert.equal(page.doc.querySelector('main h1').textContent, 'Перенос музыки');
  assert.deepEqual(english(page, 'switched'), []);
  assert.equal(page.doc.documentElement.getAttribute('lang'), 'ru');
  assert.deepEqual(page.warnings, []);
});

test('as shipped in 1.18.0 the Family page stays English for a Russian reader and offers no language control', async () => {
  const page = await familyPage({ lang: 'ru', pinned: true, answers: memberAnswers, hash: '#/import' });
  assert.equal(page.i18n.pinned, true);
  assert.equal(page.doc.documentElement.getAttribute('lang'), 'en');
  assert.equal(page.doc.querySelector('main h1').textContent, 'Bring your music');
  assert.equal(page.doc.querySelector('.octo-globe'), null, 'no language control anywhere');
  assert.ok([...page.doc.querySelectorAll('.fam-lang')].every(node => node.childNodes.length === 0), 'the control\'s places stay empty');
  assert.equal(page.catalogs.some(url => url.endsWith('/ru.json')), false, 'no Russian is loaded');
  assert.ok(page.calls.filter(call => call.method !== 'NAVIGATE').every(call => call.headers['X-Octo-Language'] === 'en'), 'every call asks for English');
  assert.equal(await page.i18n.choose('ru'), false, 'the page stays English');
  const signIn = await familyPage({ lang: 'ru', pinned: true, answers: { 'GET /session': { status: 401, data: { error: 'Sign in again.' } } } });
  assert.equal(signIn.doc.querySelector('.octo-globe'), null, 'the sign-in card offers no language control');
  assert.equal(signIn.doc.querySelector('.hz-stack h1').textContent, signIn.i18n.t('family.signin.title'));
  assert.equal(signIn.i18n.lang, 'en');
  assert.deepEqual([...page.warnings, ...page.errors, ...signIn.warnings, ...signIn.errors], []);
});
