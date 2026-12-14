// Runs the download source list's code (`normalizeHeartSourceSteps`, `renderHeartSourceOrder`,
// `syncHeartSourceInput`) and the Mornye row's paused look (`syncHeartSourcePaused`) over a fake
// page, and reads the page words and styles.
//
//   node --test "wwwroot/admin/tests/*.test.mjs"

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');
const css = read('admin.css');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const esc = new Function(`${slice('const esc = (s)', '\n\n')}\nreturn esc;`)();
const icon = name => `<svg data-icon="${name}"></svg>`;
const metaText = slice('const heartSourceMeta = {', 'function renderHeartSourceOrder(');
const renderText = slice('function renderHeartSourceOrder(', '// The YouTube format each download');
const inputText = slice('function syncHeartSourceInput() {', 'function moveHeartSource(');
const useBlock = slice('// ── Source use', '// ── end Source use');

class FakeEvent {
  constructor(type) { this.type = type; }
}

const UNKNOWN_NOTE = 'Not known to this page. Reload to change it.';
const rows = (...list) => list.map(([Source, SongEnabled, AlbumEnabled]) => ({ Source, SongEnabled, AlbumEnabled }));

function world({ settings = null, status = null, albumOn = false } = {}) {
  const list = {
    innerHTML: '',
    querySelectorAll(selector) {
      if (!selector.includes('data-unknown')) return [];
      const unknownRows = (this.innerHTML.match(/data-unknown/g) ?? []).length;
      return Array.from({ length: unknownRows * 2 }, (_, index) => ({ id: `switch-${index}` }));
    },
  };
  const hiddenInput = { value: '', dispatchEvent() { return true; } };
  const help = { hidden: true, textContent: '' };
  const warning = { hidden: true };
  const albumSwitch = { checked: albumOn, addEventListener() {} };
  const classes = new Set();
  const detail = { textContent: '' };
  const requested = [];
  const mornyeRow = {
    classList: { toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)) },
    querySelector(selector) {
      requested.push(selector);
      return selector === '.source-detail' ? detail : null;
    },
  };
  const byId = {
    'heart-source-order': list,
    'f-heart-download-sources': hiddenInput,
    'heart-source-order-help': help,
    'album-on-song-warning': warning,
    'f-download-album-on-song-star': albumSwitch,
  };
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: selector => (selector === '.source-priority-row[data-source="Mornye"]' ? mornyeRow : null),
  };
  const holds = [];
  const calls = [];
  const api = new Function('document', 'esc', 'icon', 'Event', 'youTubeSourceDetail', 'holdControl', 'syncDependents', `
    let currentSettings = null;
    let lastStatus = null;
    ${metaText}
    ${renderText}
    ${inputText}
    ${useBlock}
    return {
      normalizeHeartSourceSteps, renderHeartSourceOrder, syncHeartSourcePaused, syncHeartSourceInput,
      steps: () => heartSourceSteps,
      setSettings(value) { currentSettings = value; },
      setStatus(value) { lastStatus = value; },
    };
  `)(document, esc, icon, FakeEvent, () => 'Opus, kept as YouTube sends it',
    (el, held, note) => holds.push([el.id, held, note]), () => calls.push('syncDependents'));
  api.setSettings(settings);
  api.setStatus(status);
  return { api, list, hiddenInput, help, warning, classes, detail, requested, holds, calls };
}

test('four rows keep the order sent, an unknown source stays in place, a missing known one goes last and off', () => {
  const { api } = world();
  const sources = list => list.map(step => step.Source);

  const all = api.normalizeHeartSourceSteps(rows(['YouTube', true, false], ['Mornye', false, false], ['Soulseek', true, true], ['Lidarr', false, false]));
  assert.deepEqual(sources(all), ['YouTube', 'Mornye', 'Soulseek', 'Lidarr']);
  assert.ok(all.every(step => !('unknown' in step)));

  const legacy = api.normalizeHeartSourceSteps(rows(['Soulseek', true, true], ['YouTube', false, false], ['Lidarr', false, false]));
  assert.deepEqual(sources(legacy), ['Soulseek', 'YouTube', 'Lidarr', 'Mornye']);
  assert.deepEqual(legacy.at(-1), { Source: 'Mornye', SongEnabled: false, AlbumEnabled: false });

  const odd = api.normalizeHeartSourceSteps([
    ...rows(['Soulseek', true, true]),
    { Source: 'Napster', Enabled: true },
    ...rows(['Soulseek', false, false], ['YouTube', true, true]),
  ]);
  assert.deepEqual(sources(odd), ['Soulseek', 'Napster', 'YouTube', 'Mornye', 'Lidarr']);
  assert.deepEqual(odd[1], { Source: 'Napster', SongEnabled: true, AlbumEnabled: true, unknown: true });
  assert.equal(odd[0].SongEnabled, true, 'the first row for a source wins');

  assert.equal(api.normalizeHeartSourceSteps([{ Source: '__proto__', SongEnabled: true }])[0].unknown, true);
  assert.deepEqual(sources(api.normalizeHeartSourceSteps('x')), ['Soulseek', 'Mornye', 'YouTube', 'Lidarr']);
  assert.deepEqual(sources(api.normalizeHeartSourceSteps(undefined)), ['Soulseek', 'Mornye', 'YouTube', 'Lidarr']);
});

test('the list shows four rows in order, Mornye with its own mark, no ", with Mornye" and no tooltip', () => {
  const { api, list, hiddenInput, calls } = world();
  api.renderHeartSourceOrder(rows(['Soulseek', true, true], ['Mornye', false, false], ['YouTube', true, false], ['Lidarr', false, false]));
  const out = list.innerHTML;

  const at = name => out.indexOf(`data-source="${name}"`);
  assert.ok(at('Soulseek') >= 0 && at('Soulseek') < at('Mornye') && at('Mornye') < at('YouTube') && at('YouTube') < at('Lidarr'));
  assert.doesNotMatch(out, /with Mornye/);
  assert.doesNotMatch(out, /data-tooltip|source-info/);
  assert.match(out, /<svg data-icon="i-plugs-connected"><\/svg>Mornye<\/span>/);
  assert.ok(out.includes('FLAC from Soulseek'));
  assert.ok(out.includes('FLAC through your Mornye server'));
  assert.ok(out.includes('Opus, kept as YouTube sends it'));
  assert.ok(out.includes('Whole albums, through your Lidarr. A song heart brings its album.'));
  assert.match(out, /class="source-priority-row is-disabled"\s+data-source="Mornye"/);
  assert.doesNotMatch(out, /class="source-priority-row"\s+data-source="Mornye"/);
  assert.deepEqual(JSON.parse(hiddenInput.value).map(step => step.Source), ['Soulseek', 'Mornye', 'YouTube', 'Lidarr']);
  assert.deepEqual(calls, ['syncDependents'], 'the render ends with one dependents sync');
});

test('an unknown source draws escaped, holds its two switches, and still saves as it came', () => {
  const { api, list, hiddenInput, holds } = world();
  api.renderHeartSourceOrder(rows(['Soulseek', true, true], ['<b>x</b>', true, false], ['YouTube', false, false], ['Lidarr', false, false]));
  assert.match(list.innerHTML, /data-unknown/);
  assert.ok(list.innerHTML.includes('&lt;b&gt;x&lt;/b&gt;'));
  assert.doesNotMatch(list.innerHTML, /<b>x<\/b>/);
  assert.ok(list.innerHTML.includes(UNKNOWN_NOTE));
  assert.equal(holds.length, 2);
  assert.ok(holds.every(([, held, note]) => held === true && note === UNKNOWN_NOTE));
  const saved = JSON.parse(hiddenInput.value);
  assert.equal(saved.length, 5);
  assert.deepEqual(saved[1], { Source: '<b>x</b>', SongEnabled: true, AlbumEnabled: false });
  assert.ok(saved.every(step => !('unknown' in step)));

  const known = world();
  known.api.renderHeartSourceOrder(rows(['Soulseek', true, true]));
  assert.equal(known.holds.length, 0);
});

test('the no-sources words show while every switch is off and clear when one is on', () => {
  const off = world();
  off.api.renderHeartSourceOrder(rows(['Soulseek', false, false], ['Mornye', false, false], ['YouTube', false, false], ['Lidarr', false, false]));
  assert.equal(off.help.hidden, false);
  assert.equal(off.help.textContent, 'Every source is off, so a heart downloads nothing.');
  const on = world();
  on.api.renderHeartSourceOrder(rows(['Soulseek', false, true]));
  assert.equal(on.help.hidden, true);
  assert.equal(on.help.textContent, '');
});

const mornyeOff = { heartSources: [{ source: 'Mornye', why: 'mornyeOff' }] };
const mornyeReady = { heartSources: [{ source: 'Mornye', why: null }] };
const ADDRESS_FIRST = "Set Mornye's address first";
const IS_OFF = 'Use Mornye is off on its page';
const READY = 'FLAC through your Mornye server';

test('the Mornye row detail and paused look follow the status and the saved settings', () => {
  const cases = [
    ['off in status, Use Mornye on, no address', mornyeOff, { Spotiflac: { Enabled: true, Url: '' } }, ADDRESS_FIRST, true],
    ['off in status, Use Mornye on, address missing from settings', mornyeOff, { Spotiflac: { Enabled: true } }, ADDRESS_FIRST, true],
    ['off in status, Use Mornye on, spaces only', mornyeOff, { Spotiflac: { Enabled: true, Url: '   ' } }, ADDRESS_FIRST, true],
    ['off in status, Use Mornye off', mornyeOff, { Spotiflac: { Enabled: false, Url: 'http://mornye:8000' } }, IS_OFF, true],
    ['off in status, no Spotiflac settings', mornyeOff, {}, IS_OFF, true],
    ['no status read, Use Mornye off', null, { Spotiflac: { Enabled: false } }, IS_OFF, true],
    ['no status read, no settings', null, null, IS_OFF, true],
    ['status without a Mornye entry, Use Mornye off', { heartSources: [] }, { Spotiflac: { Enabled: false } }, IS_OFF, true],
    ['no status read, Use Mornye on', null, { Spotiflac: { Enabled: true, Url: '' } }, READY, false],
    ['Mornye in use', mornyeReady, { Spotiflac: { Enabled: true, Url: 'http://mornye:8000' } }, READY, false],
    ['both row switches off, Mornye itself on', { heartSources: [{ source: 'Mornye', why: 'switchedOff' }] }, { Spotiflac: { Enabled: true, Url: 'http://mornye:8000' } }, READY, false],
  ];
  for (const [name, status, settings, detail, paused] of cases) {
    const w = world({ settings, status });
    w.api.syncHeartSourcePaused();
    assert.equal(w.detail.textContent, detail, name);
    assert.equal(w.classes.has('is-paused'), paused, name);
    assert.equal(w.classes.has('is-disabled'), false, `${name}: never is-disabled`);
    assert.deepEqual(w.requested, ['.source-detail'], `${name}: nothing but the detail is read`);
    assert.equal(w.hiddenInput.value, '', `${name}: no input is written`);
    assert.equal(w.list.innerHTML, '', `${name}: no row is drawn`);
    assert.equal(w.holds.length, 0, `${name}: no switch is held`);
  }
});

test('syncHeartSourcePaused takes the status it is given, and a redraw sets the paused look', () => {
  const w = world({ settings: { Spotiflac: { Enabled: true, Url: '' } }, status: mornyeReady });
  w.api.syncHeartSourcePaused(mornyeOff);
  assert.equal(w.detail.textContent, ADDRESS_FIRST);
  w.api.syncHeartSourcePaused(mornyeReady);
  assert.equal(w.detail.textContent, READY);
  assert.equal(w.classes.has('is-paused'), false);

  const redraw = world({ settings: { Spotiflac: { Enabled: false } }, status: mornyeOff });
  redraw.api.renderHeartSourceOrder(rows(['Soulseek', true, true], ['Mornye', true, true]));
  assert.equal(redraw.classes.has('is-paused'), true, 'the list redraw ends with the paused sync');
  assert.equal(redraw.detail.textContent, IS_OFF);
});

test('the downloads page says Source order, Download sources, the helper address and the fold, and no old words', () => {
  const start = html.indexOf('<section data-pane="downloads"');
  const end = html.indexOf('</section>', start);
  assert.ok(start > 0 && end > start, 'the downloads pane is in index.html');
  const pane = html.slice(start, end);
  const text = pane.replace(/<[^>]*>/g, ' ');

  for (const words of [
    'Source order', 'Download sources', 'Where a heart finds a copy to keep.', 'YouTube helper address',
    'The yt-dlp helper that finds, streams and downloads YouTube songs. The default works in Octo\'s docker-compose.',
    'Songs you don\'t own play from', 'YouTube starts at once. A FLAC download plays once it lands.',
    'Wait for the FLAC', 'After this, the song plays from YouTube while the download carries on. 0 waits as long as it takes.',
    'Downloads each song you play that is not in your library yet, radio included, from your first download source.',
    'Where a heart gets its song, and how songs you don\'t own play. To follow a heart, open',
  ]) {
    assert.ok(text.includes(words), words);
  }
  for (const old of ['Heart download priority', 'Soulseek connection', 'Open Soulseek settings', 'YouTube shim URL', 'Lossless wait', 'When a song is missing']) {
    assert.ok(!text.includes(old), `${old} is gone`);
  }
  assert.ok(!/Hearts\s+Where Octo looks/.test(text), 'the old Hearts section head is gone');
  assert.doesNotMatch(text, /lossless/i);
  assert.match(pane, /<option value="YouTube">YouTube, right away<\/option>/);
  assert.match(pane, /<option value="Soulseek">A FLAC download, after a wait<\/option>/);
  assert.match(pane, /aria-label="Where songs you don't own play from"/);

  const fold = pane.indexOf('<summary>More options</summary>');
  const fav = pane.indexOf('Favorite downloads when they land');
  const who = pane.indexOf('Show who asked');
  const folded = pane.indexOf('</details>', who);
  assert.ok(fold > 0 && fold < fav && fav < who && who < folded, 'both rows sit in the More options fold');
  assert.ok(pane.indexOf('Skip songs you already have') < fold, 'Skip songs you already have stays above the fold');
  assert.ok(pane.indexOf('YouTube helper address') < pane.indexOf('Heart a song, get its album'));
  assert.ok(pane.indexOf('YouTube format') < pane.indexOf('YouTube helper address'));
});

test('the paused look dims the title and detail only and never reaches a switch', () => {
  const selectors = css.split('}').map(chunk => chunk.slice(0, chunk.lastIndexOf('{')).trim()).filter(text => text.includes('is-paused'));
  assert.ok(selectors.some(text => text.includes('.source-priority-row.is-paused .source-title')), 'the paused rule exists');
  for (const text of selectors) {
    assert.doesNotMatch(text, /switch|sw-track|sw-thumb/, text);
    assert.doesNotMatch(text, /is-disabled|is-held/, text);
  }
  const held = css.split('}').map(chunk => chunk.slice(0, chunk.lastIndexOf('{'))).filter(text => text.includes('is-held') && text.includes('source-priority-row'));
  assert.deepEqual(held, [], 'no hold rule matches a source row');
});

test('with Leave hearted albums to Lidarr on, Lidarr album switch is held with explanation', () => {
  const lidarrDetail = { textContent: '' };
  const lidarrAlbum = { id: 'lidarr-album-switch' };
  const byId = {
    'heart-source-order-help': { hidden: true, textContent: '' },
  };
  const holds = [];
  const document = {
    getElementById: id => byId[id] ?? null,
    querySelector: selector => {
      if (selector === '.source-priority-row[data-source="Lidarr"] .source-detail') return lidarrDetail;
      if (selector === '.source-priority-row[data-source="Lidarr"] [data-heart-kind="AlbumEnabled"]') return lidarrAlbum;
      return null;
    },
  };
  const api = new Function('document', 'esc', 'icon', 'Event', 'youTubeSourceDetail', 'holdControl', 'syncDependents', `
    let currentSettings = { Lidarr: { KeepsAlbums: true, BaseUrl: 'http://lidarr:8686', ApiKey: 'k' } };
    let lastStatus = null;
    ${metaText}
    ${renderText}
    ${inputText}
    ${useBlock}
    return { syncHeartSourcePaused, setSettings(v) { currentSettings = v; } };
  `)(document, esc, icon, FakeEvent, () => '', (el, held, note) => holds.push([el.id, held, note]), () => {});

  api.syncHeartSourcePaused();
  assert.match(lidarrDetail.textContent, /Gets every hearted album first and keeps it/);
  assert.deepEqual(holds, [[
    'lidarr-album-switch',
    true,
    'Controlled by Leave hearted albums to Lidarr on the Lidarr page.',
  ]]);

  api.setSettings({ Lidarr: { KeepsAlbums: false, BaseUrl: 'http://lidarr:8686', ApiKey: 'k' } });
  api.syncHeartSourcePaused();
  assert.deepEqual(holds.at(-1), [
    'lidarr-album-switch',
    false,
    'Controlled by Leave hearted albums to Lidarr on the Lidarr page.',
  ]);
});
