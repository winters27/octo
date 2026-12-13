// Runs the dashboard's Radio status block (from `loadRadioStatus` to the person picker's listener
// in admin.js) against a scripted answer from `/api/admin/lastfm/radio`.
//
//   node --test wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const contract = JSON.parse(readFileSync(new URL('./fixtures/contract/lastfm-radio.json', import.meta.url), 'utf8'));

function block(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const errors = block('// ── Errors', '// ── end Errors');
const status = block('async function loadRadioStatus()', "document.getElementById('radio-user')?.addEventListener");
const escape = block('function escapeHtml(s)', '\n}\n') + '\n}\n';

function element(extra = {}) {
  return { value: '', hidden: false, disabled: false, innerHTML: '', textContent: '', ...extra };
}

const IDS = [
  'radio-status', 'radio-user', 'radio-listener-summary', 'radio-reset', 'radio-reset-title',
  'radio-lastfm-line', 'mix-artist-nokey', 'radio-tag-note', 'radio-artist-genre-note', 'radio-newshare-line',
];

// `answer` is the whole reply; `reply` can replace the response object instead.
async function render(answer, { reply = null, share = 20 } = {}) {
  const byId = Object.fromEntries(IDS.map(id => [id, element()]));
  const context = {
    document: { getElementById: id => byId[id] ?? null },
    currentSettings: { GeneratedPlaylists: { NewShare: share } },
    console: { warn() {}, log() {} },
    encodeURIComponent,
  };
  vm.createContext(context);
  vm.runInContext(`${errors}\n${escape}\n${status}`, context);
  context.api = async () => reply ?? { ok: true, status: 200, json: async () => answer, clone() { return this; } };
  await vm.runInContext('loadRadioStatus()', context);
  return { byId, html: byId['radio-status'].innerHTML, text: byId['radio-status'].textContent };
}

const learned = {
  plays: 12,
  needed: 0,
  refreshing: false,
  lastRefreshError: null,
  carriedNote: null,
  carriedRetryMinutes: 15,
};
const note = "Couldn't update Discovery Radio, so it kept its songs";
const base = {
  ...contract,
  enabled: true,
  hasApiKey: true,
  keyUsable: true,
  selectedUser: 'alice',
  users: [{ username: 'alice' }],
  stations: [{ name: 'Discovery Radio', kind: 'Discovery', trackCount: 25, preview: [] }],
};

test('the contract fixture has what the page reads', () => {
  assert.equal(typeof contract.hasApiKey, 'boolean');
  assert.equal(typeof contract.keyUsable, 'boolean');
  for (const name of ['tag', 'artistGenre', 'discovery']) assert.ok(name in contract.notes, `notes.${name}`);
});

test('a refresh that kept stations gets its own line and never reads as failed', async () => {
  const { html } = await render({ ...base, learning: { ...learned, lastRefreshError: note, carriedNote: note } });
  assert.match(html, /<p class="radio-state-copy">12 songs played to the end\.<\/p>/);
  assert.match(
    html,
    /<p class="radio-carried-note">Couldn&#39;t update Discovery Radio, so it kept its songs\. Octo tries again every 15 minutes\.<\/p>/,
  );
  assert.doesNotMatch(html, /failed/);
});

test('the kept line shows while radio is still learning, with the wait the server says', async () => {
  const { html } = await render({ ...base, learning: { ...learned, plays: 4, needed: 6, lastRefreshError: note, carriedNote: note, carriedRetryMinutes: 20 } });
  assert.match(html, /4 songs played to the end · 6 more before Your Radio\./);
  assert.match(html, /Octo tries again every 20 minutes\./);
});

test('a real failure reads as failed, beside the kept line', async () => {
  const { html } = await render({ ...base, learning: { ...learned, lastRefreshError: 'Provider returned no usable replacement stations', carriedNote: note } });
  assert.match(html, /Last refresh failed: Provider returned no usable replacement stations/);
  assert.match(html, /Octo tries again every 15 minutes\./);
});

test('a failure that reads as engine text gives fixed words, never the engine text', async () => {
  const { html } = await render({ ...base, learning: { ...learned, lastRefreshError: 'HTTP 502 from the provider' } });
  assert.match(html, /The last refresh failed\. Octo tries again on its own\./);
  assert.doesNotMatch(html, /HTTP/);
});

test('nothing kept, no kept line', async () => {
  const { html } = await render({ ...base, learning: learned });
  assert.doesNotMatch(html, /tries again/);
});

test('the state line says what is true: off, no key, refused key, not started, refreshing', async () => {
  const line = async (changes, learning = learned) => (await render({ ...base, ...changes, learning })).html.match(/<p class="radio-state-copy">([^<]*)<\/p>/)[1];
  assert.equal(await line({ enabled: false }), 'Radio is off. Stations and their history are kept.');
  assert.equal(await line({ hasApiKey: false, keyUsable: false }), '12 songs played to the end.');
  assert.equal(await line({ hasApiKey: false, keyUsable: false }, { ...learned, plays: 4, needed: 6 }), '4 songs played to the end · 6 more before Your Radio.');
  assert.equal(await line({ hasApiKey: true, keyUsable: false }), 'Last.fm refused the saved key, so stations use your other radio sources.');
  assert.equal(await line({}, null), 'Waiting for the first song played to the end.');
  assert.equal(await line({}, { ...learned, refreshing: true }), 'Refreshing now. The last good songs stay playable.');
});

test('the Last.fm line follows the key, and the Mixes line under artist mixes the server note', async () => {
  const quiet = { tag: null, artistGenre: null, discovery: null, artistMix: null };
  const ok = await render({ ...base, learning: learned, notes: quiet });
  assert.equal(ok.byId['radio-lastfm-line'].innerHTML, "On: Last.fm's suggestions join the blend.");
  assert.equal(ok.byId['mix-artist-nokey'].hidden, true);

  const missing = await render({ ...base, hasApiKey: false, keyUsable: false, learning: learned });
  assert.match(missing.byId['radio-lastfm-line'].innerHTML, /^Off: no Last\.fm key\. Add one on the <button type="button" class="link-button" data-open-tab="lastfm">Last\.fm page<\/button>; a key needs Last\.fm Pro\.$/);
  assert.equal(missing.byId['mix-artist-nokey'].hidden, false);
  assert.equal(missing.byId['mix-artist-nokey'].textContent, contract.notes.artistMix);

  const refused = await render({ ...base, keyUsable: false, learning: learned, notes: quiet });
  assert.match(refused.byId['radio-lastfm-line'].innerHTML, /^Off: Last\.fm refused the saved key\. Check it on the <button[^>]*data-open-tab="lastfm"[^>]*>Last\.fm page<\/button>\.$/);
  assert.equal(refused.byId['mix-artist-nokey'].hidden, true);

  const unknown = await render({ ...base, keyUsable: undefined, learning: learned, notes: {} });
  assert.equal(unknown.byId['radio-lastfm-line'].innerHTML, 'Used while a Last.fm key works.');
  assert.equal(unknown.byId['mix-artist-nokey'].hidden, true);
});

test('the server notes show under their rows, and a note that reads as engine text does not', async () => {
  const shown = await render({ ...base, learning: learned, notes: { tag: 'Tag stations use plays and ListenBrainz.', artistGenre: 'Needs the ListenBrainz token.', discovery: 'Discovery uses your library only.' } });
  assert.equal(shown.byId['radio-tag-note'].textContent, 'Tag stations use plays and ListenBrainz.');
  assert.equal(shown.byId['radio-tag-note'].hidden, false);
  assert.equal(shown.byId['radio-artist-genre-note'].textContent, 'Needs the ListenBrainz token.');
  assert.match(shown.byId['radio-newshare-line'].innerHTML, /Discovery uses your library only\.$/);

  const none = await render({ ...base, learning: learned, notes: { tag: null, artistGenre: '{"error":1}' } });
  assert.equal(none.byId['radio-tag-note'].hidden, true);
  assert.equal(none.byId['radio-artist-genre-note'].hidden, true);
  assert.doesNotMatch(none.byId['radio-newshare-line'].innerHTML, /error/);
});

test('the listener line, the forget row and the station words', async () => {
  const one = await render({ ...base, learning: learned });
  assert.equal(one.byId['radio-listener-summary'].textContent, "Radio learns from alice's plays.");
  assert.equal(one.byId['radio-reset-title'].textContent, 'Forget what radio learned about alice');
  assert.equal(one.byId['radio-reset'].disabled, false);
  assert.match(one.html, /Discovery · 25 songs/);
  assert.match(one.html, /No songs to show yet\./);

  const none = await render({ ...base, users: [], selectedUser: '', stations: [], learning: null });
  assert.equal(none.byId['radio-listener-summary'].textContent, 'Shows up once someone plays music through Octo.');
  assert.equal(none.byId['radio-reset-title'].textContent, 'Forget what radio learned');
  assert.equal(none.byId['radio-reset'].disabled, true);
  assert.match(none.html, /No stations yet\. They appear as Octo learns what is played\./);

  const several = await render({ ...base, users: [{ username: 'alice' }, { username: 'bo' }], learning: learned });
  assert.equal(several.byId['radio-listener-summary'].textContent, 'Choose whose stations to see.');
});

test('a read that fails says so in words, never with a status or engine text', async () => {
  const refused = await render(null, { reply: { ok: false, status: 500, json: async () => ({}), clone() { return this; } } });
  assert.equal(refused.text, "Octo couldn't read the radio stations. Try again in a moment.");

  const own = await render(null, { reply: { ok: false, status: 500, json: async () => ({ error: 'Radio is starting up.' }), clone() { return this; } } });
  assert.equal(own.text, 'Radio is starting up.');

  const noAnswer = await render(null, { reply: { ok: false, status: 503, json: async () => { throw new Error('not json'); }, clone() { return this; } } });
  assert.doesNotMatch(noAnswer.text, /HTTP|503/);
});
