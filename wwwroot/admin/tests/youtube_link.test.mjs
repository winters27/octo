// Import playlists by link from YouTube and YouTube Music, beside Spotify (issue #166): the link
// box shows for those three services with each one's own words, hides for the others, and a list
// read from a YouTube link wears the YouTube badge. Runs the page's own code (the import service
// constants, renderImportServices, renderImportPanel and renderImportLists of admin.js) against a
// small fake of the page.
//
//   node --test octo/wwwroot/admin/tests/youtube_link.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { El, makeDocument } from './lib/fake_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('../admin.js');
const indexHtml = read('../index.html');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js, before ${to}`);
  return source.slice(start, end);
}
// A top-level function, through its closing brace.
const fn = head => `${between(head, '\n}\n')}\n}\n`;

// IMP_BADGES, IMP_OTHER and IMP_LINK_WAYS, through the closing brace of the last.
const constants = `${between('const IMP_BADGES', '\n};\n')}\n};\n`;
const CODE = [
  constants,
  fn('function impExportUrl(url) {'),
  fn('function impLogo(id, extraClass = \'\') {'),
  fn('function renderImportServices() {'),
  fn('function renderImportPanel() {'),
  fn('function renderImportLists() {'),
];

const SERVICES = [
  { id: 'spotify', name: 'Spotify', tile: 'Spotify', exportUrl: 'https://www.tunemymusic.com/transfer/spotify-to-file' },
  { id: 'youtube-music', name: 'YouTube Music', tile: 'YouTube Music', exportUrl: 'https://www.tunemymusic.com/transfer/youtube-music-to-file' },
  { id: 'youtube', name: 'YouTube', tile: 'YouTube', exportUrl: 'https://www.tunemymusic.com/transfer/youtube-to-file' },
  { id: 'apple-music', name: 'Apple Music', tile: 'Apple Music', exportUrl: 'https://www.tunemymusic.com/transfer/apple-music-to-file' },
];

function page() {
  const doc = makeDocument();
  const add = (tag, id) => doc.add(new El(tag, id));
  for (const id of ['imp-services', 'imp-panel', 'imp-panel-logo', 'imp-panel-title', 'imp-panel-sub', 'imp-spotify',
    'imp-link-title', 'imp-link-desc', 'imp-paste-box', 'imp-drop', 'imp-guide-list', 'imp-drop-hint', 'imp-lists']) add('div', id);
  const link = add('input', 'imp-link');
  add('a', 'imp-guide-open').append(new El('span'));
  const context = {
    document: doc,
    icon: (name, cls = '') => `<svg data-icon="${name}" class="${cls}"></svg>`,
    esc: text => String(text ?? ''),
    stateBlock: (kind, message) => `${kind}: ${message}`,
    impWhen: () => '10:00',
    impSourceWords: { spotifyLiked: 'Spotify', spotifyPlaylist: 'Spotify', link: 'Spotify link', file: 'File' },
    impForName: () => 'Anna',
    impAutoRefreshCell: () => '',
    inlineBusy: () => false,
    IMP_SWITCH_KINDS: [],
    URL,
    imp: { services: SERVICES, choice: null, view: null, open: null, forUser: null },
  };
  context.impEl = id => doc.getElementById(id);
  vm.createContext(context);
  vm.runInContext(CODE.join('\n'), context);
  const run = text => vm.runInContext(text, context);
  const el = id => doc.getElementById(id);
  return { context, run, el, link };
}

const choose = (p, choice) => {
  p.context.imp.choice = choice;
  p.run('renderImportServices()');
};

test('the link box keeps its ids and has a title and a description to fill', () => {
  for (const id of ['imp-spotify', 'imp-link', 'imp-link-add', 'imp-link-title', 'imp-link-desc']) {
    assert.ok(indexHtml.includes(`id="${id}"`), `${id} is in index.html`);
  }
});

test('the link box shows with Spotify\'s own words for Spotify', () => {
  const p = page();
  choose(p, 'spotify');
  assert.equal(p.el('imp-spotify').hidden, false);
  assert.equal(p.el('imp-link-title').textContent, 'Or a public playlist or album');
  assert.equal(p.el('imp-link-desc').textContent, 'Share, then Copy link, on Spotify. No sign-in needed, and Octo reads every song on it. A private playlist comes in as a file, above.');
  assert.equal(p.link.placeholder, 'https://open.spotify.com/playlist/…');
  assert.equal(p.link.getAttribute('aria-label'), 'Spotify playlist or album link');
});

test('the link box shows with YouTube Music\'s own words for YouTube Music', () => {
  const p = page();
  choose(p, 'youtube-music');
  assert.equal(p.el('imp-spotify').hidden, false);
  assert.equal(p.el('imp-link-title').textContent, 'Or a public or unlisted playlist link');
  const desc = p.el('imp-link-desc').textContent;
  assert.match(desc, /YouTube Music playlist link/);
  assert.match(desc, /No sign-in needed/);
  assert.match(desc, /exact video as its preview/);
  assert.match(desc, /follow the playlist as it changes/);
  assert.equal(p.link.placeholder, 'https://music.youtube.com/playlist?list=…');
  assert.equal(p.link.getAttribute('aria-label'), 'YouTube Music playlist link');
  assert.match(p.el('imp-panel-sub').textContent, /One public or unlisted playlist can also come in by its link\.$/);
});

test('the link box shows with YouTube\'s own words for YouTube', () => {
  const p = page();
  choose(p, 'youtube');
  assert.equal(p.el('imp-spotify').hidden, false);
  assert.equal(p.el('imp-link-title').textContent, 'Or a public or unlisted playlist link');
  const desc = p.el('imp-link-desc').textContent;
  assert.match(desc, /^Paste a YouTube playlist link\./);
  assert.match(desc, /No sign-in needed/);
  assert.match(desc, /exact video as its preview/);
  assert.equal(p.link.placeholder, 'https://www.youtube.com/playlist?list=…');
  assert.equal(p.link.getAttribute('aria-label'), 'YouTube playlist link');
});

test('switching from YouTube back to Spotify brings Spotify\'s words back', () => {
  const p = page();
  choose(p, 'youtube');
  choose(p, 'spotify');
  assert.equal(p.el('imp-link-title').textContent, 'Or a public playlist or album');
  assert.equal(p.link.placeholder, 'https://open.spotify.com/playlist/…');
  assert.equal(p.link.getAttribute('aria-label'), 'Spotify playlist or album link');
});

test('the link box stays hidden for Apple Music, a file and a pasted list', () => {
  for (const choice of ['apple-music', 'file', 'paste']) {
    const p = page();
    choose(p, choice);
    assert.equal(p.el('imp-spotify').hidden, true, `hidden for ${choice}`);
  }
  const p = page();
  choose(p, 'apple-music');
  assert.doesNotMatch(p.el('imp-panel-sub').textContent, /by its link/, 'Apple Music does not promise a link');
});

test('a list from a YouTube link wears the YouTube badge, a Spotify link Spotify\'s, a file the file glyph', () => {
  const p = page();
  const list = (id, source) => ({ id, name: id, source, total: 1, have: 1, missing: 0, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, readUtc: null });
  p.context.imp.view = { lists: [
    list('link-youtube-PL123', 'link'),
    list('link-playlist-abc', 'link'),
    list('file-42', 'file'),
  ] };
  p.run('renderImportLists()');
  const rows = p.el('imp-lists').innerHTML.split('data-imp-row=').slice(1);
  const badgeOf = id => /data-icon="([^"]*)"/.exec(rows.find(row => row.startsWith(`"${id}"`)) ?? '')?.[1];
  assert.equal(badgeOf('link-youtube-PL123'), 'b-svc-youtube');
  assert.equal(badgeOf('link-playlist-abc'), 'b-svc-spotify');
  assert.equal(badgeOf('file-42'), 'i-file-arrow-up');
  const youtubeRow = rows.find(row => row.startsWith('"link-youtube-PL123"'));
  assert.ok(youtubeRow.includes('YouTube link'), 'a YouTube list says where it came from');
  assert.ok(!youtubeRow.includes('Spotify link'), 'and does not call itself a Spotify link');
});

test('the new words hold no em dash', () => {
  assert.ok(!constants.includes('\u{2014}'));
});
