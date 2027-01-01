// The settings fields that changed page when the dashboard's pages were rearranged: each is in
// the form and pane the page map names, nothing was left behind, and the ids the page's scripts
// look up are still one element each.
//
//   node --test wwwroot/admin/tests/moved_fields.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { closest, formOf, paneOf, parseHtml, walk } from './lib/html_tree.mjs';
import { atLeast } from './lib/source_text.mjs';

const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
const page = parseHtml(html);

const withName = name => page.all.filter(n => n.attrs.name === name);
const withId = id => page.all.filter(n => n.attrs.id === id);
const sectionOf = node => formOf(node)?.attrs['data-section'] ?? null;
const paneNameOf = node => paneOf(node)?.attrs['data-pane'] ?? null;
const namesInForm = section => page.all
  .filter(n => n.tag === 'form' && n.attrs['data-section'] === section)
  .flatMap(form => [...walk(form)].filter(n => n.attrs.name).map(n => n.attrs.name));

// [pane, form, the stored keys that live in it]
const MOVES = [
  ['radio', 'lastfm-radio', ['LastFm.EnableRadio', 'LastFm.RadioTrackCount', 'LastFm.RadioCacheDurationHours', 'LastFm.StarterPublishTimeoutSeconds', 'LastFm.RadioLoudnessTargetLufs', 'LastFm.RefreshIntervalHours']],
  ['radio', 'lastfm-publication', ['LastFm.ExposeRadioAsPlaylists', 'LastFm.ExposeRadioAsStreams', 'LastFm.RadioStreamBitrateKbps', 'LastFm.EnableIcyMetadata']],
  ['radio', 'lastfm-personalized', ['LastFm.EnablePersonalizedStations', 'LastFm.EnableYourMix', 'LastFm.EnableDiscoveryMix', 'LastFm.ArtistStationCount', 'LastFm.GenreStationCount', 'LastFm.DiscoveryPercent', 'LastFm.MinimumPlays', 'LastFm.HistoryRetentionDays']],
  ['radio', 'radio-sources', ['RadioSources.YouTubeMusic', 'RadioSources.ListenBrainz', 'RadioSources.ListenBrainzRadioMode', 'RadioSources.SoundsAlike', 'RadioSources.YouTubeMusicWeight', 'RadioSources.LastFmWeight', 'RadioSources.ListenBrainzWeight', 'RadioSources.SoundsAlikeWeight', 'RadioSources.LearnFromListening']],
  ['radio', 'lastfm-discovery', ['LastFm.EnableDiscoveryStations', 'LastFm.DiscoveryStations']],
  ['search', 'subsonic-behavior', ['Subsonic.EnableDeepSearch', 'Subsonic.ExplicitFilter', 'Subsonic.EnableExternalPlaylists', 'Subsonic.WaitForSearchDurations', 'Subsonic.SearchLibraryOnlyUpTo', 'Subsonic.EnableSyncCatalog', 'Subsonic.CoverBadge', 'Subsonic.SyncCatalogClients', 'Subsonic.SyncCatalogMaxSongs', 'Subsonic.SizeFlagClients']],
  ['downloads', 'downloads', ['Subsonic.HeartDownloadSources', 'YouTube.ShimUrl', 'Subsonic.DownloadAlbumOnSongStar', 'Subsonic.SkipOwnedSongs', 'Subsonic.StarDownloadsForRequester', 'Subsonic.RecordRequestedBy']],
  ['lidarr', 'lidarr-gets', ['Lidarr.KeepsAlbums', 'Subsonic.LidarrAlbumOnPlay', 'Lidarr.CompletionMode', 'Lidarr.ImportTimeoutSeconds', 'Lidarr.WebhookSecret']],
  ['checks', 'checks-account', ['Soulseek.AcoustIdUserApiKey', 'Soulseek.AcoustIdApiKey']],
  ['checks', 'soulseek-verify', ['Soulseek.VerifyDownloads', 'Soulseek.SkipCoversAndInstrumentals', 'Soulseek.MinMatchScore', 'Soulseek.TagFromMusicBrainz', 'Soulseek.NameFromMatch', 'Soulseek.DetectTranscodes', 'Soulseek.SubmitConfirmedFingerprints']],
];

test('each moved key has one control, in the form and pane of its new page', () => {
  atLeast('moved keys', MOVES.flatMap(move => move[2]), 50);
  for (const [pane, section, keys] of MOVES) {
    assert.equal(page.all.filter(n => n.tag === 'form' && n.attrs['data-section'] === section).length, 1, `${section} is one form`);
    for (const key of keys) {
      const found = withName(key);
      assert.equal(found.length, 1, `${key} is one control`);
      assert.equal(sectionOf(found[0]), section, `${key} is in ${section}`);
      assert.equal(paneNameOf(found[0]), pane, `${key} is on ${pane}`);
    }
  }
});

test('Deep Search is one switch on the Search page with its warning', () => {
  const found = withName('Subsonic.EnableDeepSearch');
  assert.equal(found.length, 1);
  assert.equal(found[0].attrs.type, 'checkbox');
  assert.equal(found[0].attrs.id, 'f-deep-search');
  assert.equal(sectionOf(found[0]), 'subsonic-behavior');
  assert.equal(paneNameOf(found[0]), 'search');
  assert.match(
    html,
    /Deep Search[\s\S]{0,400}Searches more sources to find obscure or hard-to-find music\. May harm search results overall/,
  );
});

test('nothing moved is left in the form it came from', () => {
  const left = ['YouTube.ShimUrl', 'Subsonic.DownloadAlbumOnSongStar', 'Subsonic.SkipOwnedSongs', 'Subsonic.StarDownloadsForRequester', 'Subsonic.RecordRequestedBy', 'Subsonic.LidarrAlbumOnPlay', 'Subsonic.SizeFlagClients'];
  const playback = namesInForm('playback-source');
  atLeast('fields of the Playing songs form', playback, 3);
  for (const key of left) assert.equal(playback.includes(key), false, `${key} left playback-source`);
  const defaults = namesInForm('lidarr-defaults');
  atLeast('fields of the Album defaults form', defaults, 3);
  for (const key of ['Lidarr.CompletionMode', 'Lidarr.ImportTimeoutSeconds', 'Lidarr.WebhookSecret']) {
    assert.equal(defaults.includes(key), false, `${key} left lidarr-defaults`);
  }
  const verify = namesInForm('soulseek-verify');
  for (const key of ['Soulseek.AcoustIdUserApiKey', 'Soulseek.AcoustIdApiKey']) {
    assert.equal(verify.includes(key), false, `${key} left soulseek-verify`);
  }
});

test('the YouTube helper address is never hidden by the playback source', () => {
  const [field] = withName('YouTube.ShimUrl');
  assert.equal(field.attrs['data-restart'], 'true');
  assert.ok(closest(field, n => 'data-stream-source' in n.attrs) === null, 'no row around it follows the playback source');
});

test('the Playlists folder control is gone and its key is not in index.html', () => {
  assert.equal(html.includes('Subsonic.PlaylistsDirectory'), false);
  assert.equal(withId('f-playlists-dir').length, 0);
});

test('the ids the page scripts look up are still one element each, in the same form', () => {
  const homes = [
    ['acoustid-link', 'checks-account'],
    ['acoustid-paste', 'checks-account'],
    ['acoustid-own-app', 'checks-account'],
    ['recheck-offer', 'soulseek-verify'],
    ['rejected-peers-clear', 'soulseek-verify'],
    ['lidarr-webhook-address', 'lidarr-gets'],
    ['copy-lidarr-webhook-address', 'lidarr-gets'],
    ['f-lidarr-completion', 'lidarr-gets'],
    ['lidarr-options-status', 'lidarr-defaults'],
    ['f-lidarr-root', 'lidarr-defaults'],
    ['f-yt-url', 'downloads'],
    ['f-size-flag-clients', 'subsonic-behavior'],
    ['f-record-requested-by', 'downloads'],
    ['f-lidarr-album-on-play', 'lidarr-gets'],
    ['radio-discovery-json', 'lastfm-discovery'],
  ];
  for (const [id, section] of homes) {
    const found = withId(id);
    assert.equal(found.length, 1, `#${id} is one element`);
    assert.equal(sectionOf(found[0]), section, `#${id} is in ${section}`);
  }
});

// ── Download checks, Soulseek, Mornye and Lidarr pages ──
import assert2c from 'node:assert/strict';
import { readFileSync as readFile2c } from 'node:fs';
import { test as test2c } from 'node:test';
import vm2c from 'node:vm';

const source2c = readFile2c(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html2c = readFile2c(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

// The tags open around the first element matching `pattern`: its own tag text and the tags above it.
function placed2c(pattern) {
  const blank = text => text.replace(/<!--[\s\S]*?-->/g, m => ' '.repeat(m.length))
    .replace(/<script[\s\S]*?<\/script>/g, m => ' '.repeat(m.length));
  const page = blank(html2c);
  const match = pattern.exec(page);
  assert2c.ok(match, `${pattern} is in index.html`);
  const open = [];
  const tags = /<(\/?)([a-zA-Z][a-zA-Z0-9-]*)([^>]*)>/g;
  const voids = new Set(['input', 'br', 'img', 'hr', 'link', 'meta', 'use', 'path', 'circle', 'rect']);
  let found;
  while ((found = tags.exec(page)) && found.index < match.index) {
    const [text, closing, name, rest] = found;
    if (voids.has(name) || rest.endsWith('/')) continue;
    if (closing) {
      const at = open.map(item => item.name).lastIndexOf(name);
      if (at !== -1) open.length = at;
    } else open.push({ name, text });
  }
  return { tag: match[0], above: open.map(item => item.text), until: match.index, page };
}
const formOf2c = placed2c_ => (placed2c_.above.filter(text => text.startsWith('<form')).at(-1)?.match(/data-section="([^"]+)"/) ?? [])[1] ?? null;

test2c('the Mornye switch for Asian scripts is an unchecked switch in the Mornye downloads card', () => {
  const found = placed2c(/<input[^>]*name="Spotiflac\.AsianScriptsFirst"[^>]*>/);
  assert2c.ok(found.tag.includes('type="checkbox"') && found.tag.includes('id="f-mornye-asian"'), found.tag);
  assert2c.ok(!/\schecked[\s/>]/.test(found.tag), 'a switch carries no checked attribute');
  assert2c.equal(formOf2c(found), 'spotiflac-downloads');
});

test2c('Use Soulseek is the first row of the Connection card, a restart switch with its spot', () => {
  const found = placed2c(/<input[^>]*name="Soulseek\.Enabled"[^>]*>/);
  assert2c.ok(found.tag.includes('type="checkbox"') && found.tag.includes('id="f-slskd-enabled"') && found.tag.includes('data-restart="true"'), found.tag);
  assert2c.equal(formOf2c(found), 'soulseek-conn');
  const row = found.above.at(-2) ?? '';
  assert2c.ok(row.includes('data-spot="use-soulseek"'), `the row above the switch: ${row}`);
});

test2c('the port check switch is in no card, so it saves on its own', () => {
  const found = placed2c(/<input[^>]*name="Soulseek\.CheckListenPort"[^>]*>/);
  assert2c.equal(formOf2c(found), null);
});

test2c('the Searching card has no side by side pair of fields', () => {
  const start = html2c.indexOf('<form data-section="soulseek-search"');
  const end = html2c.indexOf('</form>', start);
  assert2c.ok(start > 0 && end > start, 'the Searching card is in index.html');
  assert2c.ok(!html2c.slice(start, end).includes('set-grid2'));
});

test2c('the tag, rename and score rows are not held by any switch above them', () => {
  for (const name of ['Soulseek.TagFromMusicBrainz', 'Soulseek.NameFromMatch', 'Soulseek.MinMatchScore']) {
    const found = placed2c(new RegExp(`<input[^>]*name="${name.replace('.', '\\.')}"[^>]*>`));
    assert2c.deepEqual(found.above.filter(text => text.includes('data-depends-on')), [], name);
  }
});

test2c('the Asian scripts switch is held when Mornye is already above Soulseek in the saved order', () => {
  const start = source2c.indexOf('function syncAsianScriptsHold() {');
  const end = source2c.indexOf('\n}\n', start);
  assert2c.ok(start > 0 && end > start, 'syncAsianScriptsHold is in admin.js');
  const holds = [];
  const box = { id: 'f-mornye-asian' };
  const run = steps => {
    holds.length = 0;
    const context = {
      document: { getElementById: id => (id === box.id ? box : null) },
      holdControl: (el, held, note) => holds.push({ held, note }),
      currentSettings: { Subsonic: { HeartDownloadSources: steps } },
    };
    vm2c.createContext(context);
    vm2c.runInContext(source2c.slice(start, end + 3), context);
    context.syncAsianScriptsHold();
    return JSON.parse(JSON.stringify(holds));
  };
  const row = Source => ({ Source, SongEnabled: true, AlbumEnabled: true });
  const note = 'Mornye is already above Soulseek in Streams & hearts.';
  assert2c.deepEqual(run([row('Soulseek'), row('Mornye'), row('Lidarr'), row('YouTube')]), [{ held: false, note }]);
  assert2c.deepEqual(run([row('Mornye'), row('Soulseek'), row('Lidarr'), row('YouTube')]), [{ held: true, note }]);
  assert2c.deepEqual(run([row('Soulseek'), row('Lidarr')]), [{ held: false, note }], 'no Mornye row, nothing to hold');
  assert2c.deepEqual(run(undefined), [{ held: false, note }], 'no saved order yet');
});

test2c('saving the downloads card or the Lidarr connection card runs the follow-ups for them', () => {
  const lines = ["if (form.dataset.section === 'downloads') syncAsianScriptsHold();", "if (form.dataset.section === 'lidarr-connection') syncLidarrGets();"];
  const ran = [];
  for (const line of lines) {
    assert2c.ok(source2c.includes(line), line);
    for (const section of ['downloads', 'lidarr-connection', 'spotiflac-downloads']) {
      const context = { form: { dataset: { section } }, syncAsianScriptsHold: () => ran.push([section, 'asian']), syncLidarrGets: () => ran.push([section, 'gets']) };
      vm2c.runInNewContext(line, context);
    }
  }
  assert2c.deepEqual(ran, [['downloads', 'asian'], ['lidarr-connection', 'gets']]);
});

import moved2dAssert from 'node:assert/strict';
import { readFileSync as moved2dRead } from 'node:fs';
import { test as moved2dTest } from 'node:test';
import { closest as moved2dClosest, hasClass as moved2dHasClass, paneOf as moved2dPaneOf, parseHtml as moved2dParse, textOf as moved2dText, walk as moved2dWalk } from './lib/html_tree.mjs';

const moved2dPage = moved2dParse(moved2dRead(new URL('../index.html', import.meta.url), 'utf8'));
const moved2dById = id => moved2dPage.all.filter(n => n.attrs.id === id);
const moved2dPaneName = node => moved2dPaneOf(node)?.attrs['data-pane'] ?? null;
const moved2dInPane = name => moved2dPage.all.filter(n => moved2dPaneName(n) === name);

moved2dTest('Search: the apps that hide songs without a size end the App lists fold', () => {
  const found = moved2dPage.all.filter(n => n.attrs.name === 'Subsonic.SizeFlagClients');
  moved2dAssert.equal(found.length, 1);
  moved2dAssert.equal(moved2dPaneName(found[0]), 'search');
  const fold = moved2dClosest(found[0], n => n.tag === 'details' && moved2dHasClass(n, 'set-more'));
  moved2dAssert.ok(fold, 'the row sits in a fold');
  const summary = fold.children.find(n => n.tag === 'summary');
  moved2dAssert.equal(moved2dText(moved2dPage, summary), 'App lists');
});

moved2dTest('Mixes: no two-column grid is left on the page', () => {
  moved2dAssert.ok(moved2dInPane('mixes').length > 20, 'the Mixes pane is read');
  moved2dAssert.deepEqual(moved2dInPane('mixes').filter(n => moved2dHasClass(n, 'set-grid2')), []);
});

moved2dTest('ListenBrainz: the editor rows are outside every field the card sends, and the field it feeds is outside them', () => {
  const rows = moved2dById('lb-token-rows');
  moved2dAssert.equal(rows.length, 1);
  moved2dAssert.equal(rows[0].attrs['data-json-rows'], 'f-lb-user-tokens');
  moved2dAssert.deepEqual([...moved2dWalk(rows[0])].filter(n => 'name' in n.attrs), [], 'nothing inside the rows has a name, so the card sends none of it');
  const field = moved2dById('f-lb-user-tokens');
  moved2dAssert.equal(field.length, 1);
  moved2dAssert.equal(moved2dClosest(field[0], n => n === rows[0]), null, 'the JSON field is not inside the rows');
  moved2dAssert.equal(field[0].attrs.name, 'ListenBrainz.UserTokens');
  moved2dAssert.equal(moved2dPaneName(field[0]), 'listenbrainz');
});

moved2dTest('the lines this card writes sit on their own pages', () => {
  const where = { 'radio-lastfm-line': 'radio', 'radio-newshare-line': 'radio', 'radio-tag-note': 'radio', 'radio-artist-genre-note': 'radio', 'radio-reset-title': 'radio', 'mix-artist-nokey': 'mixes', 'lastfm-key-words': 'lastfm', 'lb-token-check': 'listenbrainz' };
  for (const [id, pane] of Object.entries(where)) {
    const found = moved2dById(id);
    moved2dAssert.equal(found.length, 1, `${id} is one element`);
    moved2dAssert.equal(moved2dPaneName(found[0]), pane, `${id} is on ${pane}`);
  }
});

moved2dTest('every row that waits on a switch waits on a switch on its own page', () => {
  let checked = 0;
  for (const pane of ['radio', 'search', 'mixes', 'listenbrainz']) {
    for (const node of moved2dInPane(pane).filter(n => 'data-depends-on' in n.attrs)) {
      const parents = moved2dById(node.attrs['data-depends-on']);
      moved2dAssert.equal(parents.length, 1, `${node.attrs['data-depends-on']} is one element`);
      moved2dAssert.equal(moved2dPaneName(parents[0]), pane, `${node.attrs['data-depends-on']} is on ${pane}`);
      checked += 1;
    }
  }
  moved2dAssert.ok(checked >= 20, 'the rows were read');
});
