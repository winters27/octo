// Reads index.html as the dashboard's page map: the Getting songs and Radio & discovery sidebar
// groups, the three panes those groups gained (Download checks, Radio, Search), the pane each
// moved form sits in, the new panes' headers, the three holders for the source use line, and the
// six spots this page map adds.
//
//   node --test octo/wwwroot/admin/tests/page_map.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { closest, formOf, hasClass, paneOf, parseHtml, textOf, walk } from './lib/html_tree.mjs';
import { atLeast } from './lib/source_text.mjs';

const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
const sprite = readFileSync(new URL('../icons.svg', import.meta.url), 'utf8');
const icons = JSON.parse(readFileSync(new URL('../../../../scripts/admin-icons/icons.json', import.meta.url), 'utf8'));

const page = parseHtml(html);
const panes = page.all.filter(n => n.tag === 'section' && 'data-pane' in n.attrs);
const paneNames = panes.map(p => p.attrs['data-pane']);
const paneNamed = name => panes.find(p => p.attrs['data-pane'] === name);
const forms = page.all.filter(n => n.tag === 'form' && n.attrs['data-section']);
const formNamed = section => forms.filter(f => f.attrs['data-section'] === section);
const formsIn = name => forms.filter(f => paneOf(f) === paneNamed(name)).map(f => f.attrs['data-section']);

const GETTING_SONGS = [
  { tab: 'downloads', icon: '#i-heart', label: 'Streams & hearts' },
  { tab: 'checks', icon: '#i-seal-check', label: 'Download checks' },
  { tab: 'soulseek', icon: '#b-slskd', label: 'Soulseek' },
  { tab: 'spotiflac', icon: '#i-plugs-connected', label: 'Mornye (SpotiFLAC)' },
  { tab: 'lidarr', icon: '#b-lidarr', label: 'Lidarr' },
  { tab: 'imports', icon: '#i-file-arrow-up', label: 'Import playlists' },
];
const RADIO_AND_DISCOVERY = [
  { tab: 'radio', icon: '#i-radio', label: 'Radio' },
  { tab: 'search', icon: '#i-magnifying-glass', label: 'Search' },
  { tab: 'mixes', icon: '#i-playlist', label: 'Mixes' },
  { tab: 'lastfm', icon: '#b-lastfm', label: 'Last.fm' },
  { tab: 'listenbrainz', icon: '#b-listenbrainz', label: 'ListenBrainz' },
];

function group(label) {
  const section = page.all.find(n => hasClass(n, 'sidebar-nav-section') && textOf(page, n.children[0]) === label);
  assert.ok(section, `the sidebar has a ${label} group`);
  return section.children.filter(c => hasClass(c, 'sidebar-nav-item')).map(button => ({
    tab: button.attrs['data-tab'],
    icon: button.children.find(c => c.tag === 'svg').children[0].attrs.href,
    label: textOf(page, button.children.find(c => c.tag === 'span')),
  }));
}

function header(name) {
  const head = paneNamed(name).children.find(c => c.tag === 'header');
  assert.ok(head, `${name} has a header`);
  const inside = [...walk(head)];
  return {
    h1: textOf(page, inside.find(n => n.tag === 'h1')),
    p: textOf(page, inside.find(n => n.tag === 'p')),
  };
}

test('the reader finds a pane and a form in a small page', () => {
  const small = parseHtml('<section data-pane="a"><!-- <form data-section="no"> --><form data-section="f"><input name="X.y"></form></section>');
  assert.equal(small.balanced, true);
  const input = small.all.find(n => n.tag === 'input');
  assert.equal(paneOf(input).attrs['data-pane'], 'a');
  assert.equal(formOf(input).attrs['data-section'], 'f');
  assert.equal(small.all.filter(n => n.tag === 'form').length, 1, 'a commented-out form is not a form');
});

test('index.html is read to the end with every tag closed, and every pane is found', () => {
  assert.equal(page.balanced, true);
  atLeast('panes in index.html', panes, 25);
  atLeast('settings forms in index.html', forms, 40);
});

test('Getting songs and Radio & discovery list their pages in the page-map order', () => {
  assert.deepEqual(group('Getting songs'), GETTING_SONGS);
  assert.deepEqual(group('Radio & discovery'), RADIO_AND_DISCOVERY);
});

test('every sidebar page has its pane, and every icon it draws is in the sprite', () => {
  const buttons = page.all.filter(n => hasClass(n, 'sidebar-nav-item') && n.attrs['data-tab']);
  atLeast('sidebar pages', buttons, 25);
  for (const button of buttons) {
    assert.ok(paneNamed(button.attrs['data-tab']), `${button.attrs['data-tab']} has a pane`);
  }
  for (const { icon } of [...GETTING_SONGS, ...RADIO_AND_DISCOVERY]) {
    assert.ok(sprite.includes(`id="${icon.slice(1)}"`), `${icon} is in icons.svg`);
  }
});

test('the seal-check icon is listed between radio and sign-in, and drawn in the sprite', () => {
  const regular = icons.phosphor.regular;
  assert.ok(regular.includes('seal-check'));
  assert.ok(regular.indexOf('seal-check') > regular.indexOf('radio'));
  assert.ok(regular.indexOf('seal-check') < regular.indexOf('sign-in'));
  assert.ok(sprite.includes('id="i-seal-check"'));
});

test('Download checks sits before Music server, Radio after Last.fm, Search before Mixes', () => {
  assert.equal(paneNames.indexOf('checks') + 1, paneNames.indexOf('subsonic'));
  assert.equal(paneNames.indexOf('radio'), paneNames.indexOf('lastfm') + 1);
  assert.equal(paneNames.indexOf('search') + 1, paneNames.indexOf('mixes'));
});

test('the three new panes carry the header words of the page map', () => {
  assert.deepEqual(header('checks'), {
    h1: 'Download checks',
    p: 'Checks that each download is the song you asked for before it joins your library, whichever source it came from.',
  });
  assert.deepEqual(header('radio'), {
    h1: 'Radio',
    p: 'Song radio (Start radio in an app) and your stations, in every app. Works without a Last.fm key.',
  });
  assert.deepEqual(header('search'), {
    h1: 'Search',
    p: "How songs you don't own show up in your apps: in search, on covers, and in apps that search offline.",
  });
});

test('each moved form sits in the pane the page map gives it, once', () => {
  const homes = {
    'lastfm-radio': 'radio',
    'lastfm-publication': 'radio',
    'lastfm-personalized': 'radio',
    'radio-sources': 'radio',
    'lastfm-discovery': 'radio',
    'subsonic-behavior': 'search',
    'checks-account': 'checks',
    'soulseek-verify': 'checks',
    'lidarr-gets': 'lidarr',
  };
  for (const [section, pane] of Object.entries(homes)) {
    const found = formNamed(section);
    assert.equal(found.length, 1, `${section} is one form`);
    assert.equal(paneOf(found[0]).attrs['data-pane'], pane, `${section} is on ${pane}`);
  }
  assert.deepEqual(formsIn('lastfm'), ['lastfm', 'lastfm-scrobble']);
  assert.deepEqual(formsIn('checks'), ['checks-account', 'soulseek-verify']);
  assert.equal(formsIn('soulseek').includes('soulseek-verify'), false);
  assert.equal(formsIn('subsonic').includes('subsonic-behavior'), false);
  assert.equal(formsIn('lidarr').includes('lidarr-gets'), true);
});

test('Radio holds Station status, the song analysis controls and the station list', () => {
  for (const id of ['radio-status', 'radio-user', 'radio-reset', 'sonic-status', 'radio-discovery-list', 'radio-outcomes']) {
    const found = page.all.filter(n => n.attrs.id === id);
    assert.equal(found.length, 1, `#${id} is one element`);
    assert.equal(paneOf(found[0]).attrs['data-pane'], 'radio', `#${id} is on Radio`);
  }
});

test('the AcoustID account and the checks sit on Download checks, the account first in its own card', () => {
  const sections = paneNamed('checks').children.filter(c => hasClass(c, 'set-section'));
  assert.equal(sections.length, 2);
  const titles = sections.map(s => textOf(page, [...walk(s)].find(n => n.tag === 'h3')));
  assert.deepEqual(titles, ['Song check account (AcoustID)', 'Checks']);
  assert.equal(sections[0].attrs['data-spot'], 'acoustid-account');
  const account = formNamed('checks-account')[0];
  assert.equal(account.attrs.id, 'checks-account-form');
  assert.ok(closest(account, n => n === sections[0]) === sections[0], 'the account form is in the account card');
  for (const id of ['acoustid-link', 'acoustid-paste', 'acoustid-own-app']) {
    const found = page.all.filter(n => n.attrs.id === id);
    assert.equal(found.length, 1, `#${id} is one element`);
    assert.ok(formOf(found[0]) === account, `#${id} is in the account form`);
  }
  for (const id of ['recheck-offer', 'rejected-peers-clear']) {
    const found = page.all.filter(n => n.attrs.id === id);
    assert.equal(found.length, 1, `#${id} is one element`);
    assert.equal(paneOf(found[0]).attrs['data-pane'], 'checks');
    assert.equal(formOf(found[0]).attrs['data-section'], 'soulseek-verify');
  }
  assert.equal(html.includes('<h3 class="set-title">Verify downloads</h3>'), false, 'the old Verify downloads card is gone');
});

test('Soulseek, Mornye and Lidarr open with a hidden holder for the source use line', () => {
  for (const [pane, id] of [['soulseek', 'source-use-soulseek'], ['spotiflac', 'source-use-mornye'], ['lidarr', 'source-use-lidarr']]) {
    const children = paneNamed(pane).children;
    assert.equal(children[0].tag, 'header');
    const holder = children[1];
    assert.equal(holder.tag, 'div');
    assert.equal(holder.attrs.class, 'source-use');
    assert.equal(holder.attrs.id, id);
    assert.ok('hidden' in holder.attrs, `#${id} starts hidden`);
    assert.equal(holder.children.length, 0);
  }
});

test('the six spots of this page map each sit on one element of the right pane', () => {
  const spots = {
    'download-sources': 'downloads',
    'songs-you-dont-own': 'downloads',
    'downloads-at-once': 'soulseek',
    'acoustid-account': 'checks',
    'sound-analysis': 'radio',
    'mix-new-share': 'mixes',
  };
  for (const [spot, pane] of Object.entries(spots)) {
    const found = page.all.filter(n => n.attrs['data-spot'] === spot);
    assert.equal(found.length, 1, `${spot} is one element`);
    assert.equal(paneOf(found[0]).attrs['data-pane'], pane, `${spot} is on ${pane}`);
  }
  const named = (spot, name) => [...walk(page.all.find(n => n.attrs['data-spot'] === spot))]
    .some(n => n.attrs.name === name || n.attrs.id === name);
  assert.ok(hasClass(page.all.find(n => n.attrs['data-spot'] === 'songs-you-dont-own'), 'playback-source-row'));
  assert.ok(hasClass(page.all.find(n => n.attrs['data-spot'] === 'download-sources'), 'set-section'));
  assert.ok(named('downloads-at-once', 'Soulseek.ParallelDownloads'));
  assert.ok(named('sound-analysis', 'sonic-status'));
  assert.ok(named('mix-new-share', 'GeneratedPlaylists.NewShare'));
  assert.ok(named('download-sources', 'Subsonic.HeartDownloadSources'));
});
