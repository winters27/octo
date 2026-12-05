// The settings fields that changed page when the dashboard's pages were rearranged: each is in
// the form and pane the page map names, nothing was left behind, and the ids the page's scripts
// look up are still one element each.
//
//   node --test octo/wwwroot/admin/tests/moved_fields.test.mjs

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
  ['search', 'subsonic-behavior', ['Subsonic.ExplicitFilter', 'Subsonic.EnableExternalPlaylists', 'Subsonic.WaitForSearchDurations', 'Subsonic.SearchLibraryOnlyUpTo', 'Subsonic.EnableSyncCatalog', 'Subsonic.CoverBadge', 'Subsonic.SyncCatalogClients', 'Subsonic.SyncCatalogMaxSongs', 'Subsonic.SizeFlagClients']],
  ['downloads', 'downloads', ['Subsonic.HeartDownloadSources', 'YouTube.ShimUrl', 'Subsonic.DownloadAlbumOnSongStar', 'Subsonic.SkipOwnedSongs', 'Subsonic.StarDownloadsForRequester', 'Subsonic.RecordRequestedBy']],
  ['lidarr', 'lidarr-gets', ['Subsonic.LidarrAlbumOnPlay', 'Lidarr.CompletionMode', 'Lidarr.ImportTimeoutSeconds', 'Lidarr.WebhookSecret']],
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
