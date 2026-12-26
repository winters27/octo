// Radio stations: the add and edit form's checks (a name, an http or https stream, an optional
// home page), what Subsonic gets (homepageUrl, Navidrome's own spelling), listeners told only
// admins change stations without any write, and the admin's list with Listen, Edit and Delete.
//   node --test wwwroot/player/tests/radio-stations.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

function load() {
  const sandbox = { window: {}, URL, TextEncoder, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  for (const file of ['player-pages.js', 'radio-stations.js']) vm.runInContext(read(`../${file}`), sandbox, { filename: file });
  return sandbox.window;
}

test('a station needs a name and a web stream; the home page is optional', () => {
  const { OctoRadioStationsPage: R } = load();
  assert.equal(R.checkStation({ name: 'Night jazz', streamUrl: 'https://radio.test/jazz.mp3' }), null);
  assert.equal(R.checkStation({ name: 'Night jazz', streamUrl: 'http://radio.test:8000/live', homepageUrl: 'https://radio.test' }), null);
  const empty = R.checkStation({});
  assert.equal(empty.name, R.WORDS.nameMissing);
  assert.equal(empty.streamUrl, R.WORDS.streamMissing);
  for (const bad of ['radio.test/live', 'javascript:alert(1)', 'ftp://radio.test/a', '   ']) {
    assert.equal(R.checkStation({ name: 'x', streamUrl: bad }).streamUrl, R.WORDS.streamMissing, bad);
  }
  assert.equal(R.checkStation({ name: 'x', streamUrl: 'https://radio.test/a', homepageUrl: 'radio.test' }).homepageUrl, R.WORDS.homeBad);
  assert.equal(R.checkStation({ name: '  ', streamUrl: 'https://radio.test/a' }).name, R.WORDS.nameMissing);
});

test('create and update send Subsonic\'s spelling, homepageUrl, with the id only on an edit', () => {
  const { OctoRadioStationsPage: R } = load();
  const plain = v => JSON.parse(JSON.stringify(v));
  assert.deepEqual(plain(R.stationParams({ name: ' Night jazz ', streamUrl: ' https://radio.test/jazz ', homepageUrl: '' })),
    { name: 'Night jazz', streamUrl: 'https://radio.test/jazz', homepageUrl: '' });
  assert.deepEqual(plain(R.stationParams({ name: 'A', streamUrl: 'https://radio.test/a', homepageUrl: 'https://radio.test' }, 'ir_1')),
    { name: 'A', streamUrl: 'https://radio.test/a', homepageUrl: 'https://radio.test', id: 'ir_1' });
  assert.equal(R.isAdmin({ adminRole: true }), true);
  assert.equal(R.isAdmin({ adminRole: false }), false);
  assert.equal(R.isAdmin(null), false);
});

function fakeStage() {
  const listeners = [];
  return {
    innerHTML: '',
    listeners,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener: (type, fn) => listeners.push([type, fn]),
    removeEventListener: () => {},
  };
}

function pageCtx(stage, { stations = [], profile, live = { url: '', playing: false, loading: false, failed: false } }) {
  const calls = [];
  const played = [];
  return {
    calls,
    played,
    ctx: {
      stage: () => stage,
      esc: s => String(s ?? '').replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`),
      stateCard: (title, body, opts = {}) => `<div class="state-card"><h3>${title}</h3><p>${body}</p>${opts.action || ''}</div>`,
      setLoading: () => {},
      animateStage: () => {},
      toast: () => {},
      profile: async () => profile,
      live: () => true,
      signal: null,
      liveRadio: () => live,
      toggleRadio: () => played.push('toggle'),
      playRadio: station => played.push(station),
      client: {
        call: async (endpoint, params) => {
          calls.push([endpoint, params]);
          return { internetRadioStations: { internetRadioStation: stations } };
        },
      },
    },
  };
}

test('a listener is told only admins change stations, and nothing is asked of the server', async () => {
  const { OctoRadioStationsPage: R } = load();
  const stage = fakeStage();
  const { ctx, calls } = pageCtx(stage, { profile: { adminRole: false } });
  await R.render(ctx);
  assert.deepEqual(calls, []);
  assert.match(stage.innerHTML, new RegExp(R.WORDS.adminsOnlyTitle));
  assert.match(stage.innerHTML, /href="#\/explore"/);
  assert.doesNotMatch(stage.innerHTML, /data-rs-add/);
});

test("an admin sees every station with Listen, Edit and Delete, and the playing one says so", async () => {
  const { OctoRadioStationsPage: R } = load();
  const stations = [
    { id: 'ir_1', name: 'Night jazz', streamUrl: 'https://radio.test/jazz', homePageUrl: 'https://www.radio.test' },
    { id: 'ir_2', name: 'Morning news', streamUrl: 'https://news.test/live', homePageUrl: 'javascript:alert(1)' },
  ];
  const stage = fakeStage();
  const { ctx, calls, played } = pageCtx(stage, { stations, profile: { adminRole: true }, live: { url: 'https://news.test/live', playing: true } });
  await R.render(ctx);
  assert.deepEqual(calls.map(c => c[0]), ['getInternetRadioStations']);
  const html = stage.innerHTML;
  assert.match(html, /<h1>Radio stations<\/h1>/);
  assert.match(html, /data-go-back="explore"/);
  assert.match(html, /data-rs-add/);
  assert.match(html, /2 stations/);
  assert.match(html, /data-rs-edit="ir_1"/);
  assert.match(html, /data-rs-delete="ir_2"/);
  assert.match(html, /href="https:\/\/www\.radio\.test" target="_blank" rel="noopener noreferrer">radio\.test</);
  assert.doesNotMatch(html, /javascript:/i);
  assert.match(html, /Morning news <span class="pp-chip">Playing now<\/span>/);

  const onClick = stage.listeners.find(([type]) => type === 'click')[1];
  onClick({ target: { closest: sel => (sel === '[data-rs-listen]' ? { dataset: { rsListen: 'ir_1' } } : null) } });
  assert.equal(played.length, 1);
  assert.equal(played[0].name, 'Night jazz');
});

test("Octo's own stations are listed to play but never offered for editing or deleting", async () => {
  const { OctoRadioStationsPage: R } = load();
  const starter = { id: 'orL59C1E8DcySP43UKKVx0', name: 'Starter Radio', streamUrl: 'http://music.home.test/radio/stream/e91f720cd54d4932' };
  const stored = { id: 'ir-1', name: 'Radio stream', streamUrl: 'https://radio.test/radio/stream/live/extra' };
  assert.equal(R.isMadeByOcto(starter), true);
  assert.equal(R.isMadeByOcto(stored), false);
  assert.equal(R.isMadeByOcto({ streamUrl: 'https://radio.test/live' }), false);
  const stage = fakeStage();
  await R.render(pageCtx(stage, { stations: [starter, stored], profile: { adminRole: true } }).ctx);
  assert.match(stage.innerHTML, /data-rs-listen="orL59C1E8DcySP43UKKVx0"/);
  assert.doesNotMatch(stage.innerHTML, /data-rs-edit="orL59C1E8DcySP43UKKVx0"/);
  assert.doesNotMatch(stage.innerHTML, /data-rs-delete="orL59C1E8DcySP43UKKVx0"/);
  assert.match(stage.innerHTML, /Made by Octo from what you play/);
  assert.match(stage.innerHTML, /data-rs-edit="ir-1"/);
});

test('an admin with no stations gets the way to add one', async () => {
  const { OctoRadioStationsPage: R } = load();
  const stage = fakeStage();
  await R.render(pageCtx(stage, { profile: { adminRole: true } }).ctx);
  assert.match(stage.innerHTML, new RegExp(R.WORDS.emptyTitle));
  assert.match(stage.innerHTML, /data-rs-add/);
});

test('a row says what the station is really doing, and its button does the opposite', async () => {
  const { OctoRadioStationsPage: R } = load();
  const station = { id: 'ir_1', name: 'Night jazz', streamUrl: 'https://radio.test/jazz' };
  const url = station.streamUrl;
  const states = [
    [{ url: '' }, 'idle', 'Listen', null, 'play'],
    [{ url: 'https://other.test/live', playing: true }, 'idle', 'Listen', null, 'play'],
    [{ url, loading: true, playing: true }, 'connecting', 'Connecting', null, 'toggle'],
    [{ url, playing: true }, 'playing', 'Pause', 'Playing now', 'toggle'],
    [{ url }, 'paused', 'Listen', 'Paused', 'toggle'],
    [{ url, failed: true }, 'failed', 'Try again', "Couldn't connect", 'play'],
  ];
  for (const [live, state, label, chip, press] of states) {
    assert.equal(R.stateOf(live, station), state);
    assert.equal(R.LOOKS[state].press, press);
    const stage = fakeStage();
    const { ctx, played } = pageCtx(stage, { stations: [station], profile: { adminRole: true }, live });
    await R.render(ctx);
    assert.match(stage.innerHTML, new RegExp(`<span>${label}</span></button>`));
    if (chip) assert.ok(stage.innerHTML.includes(chip.replace("'", '&#39;')), chip);
    else assert.doesNotMatch(stage.innerHTML, /pp-chip/, state);
    const onClick = stage.listeners.find(([type]) => type === 'click')[1];
    onClick({ target: { closest: sel => (sel === '[data-rs-listen]' ? { dataset: { rsListen: 'ir_1' } } : null) } });
    assert.equal(played[0] === 'toggle' ? 'toggle' : 'play', press);
  }
});

test('the rows follow the player: only a row whose state changed is drawn again', async () => {
  const win = load();
  const R = win.OctoRadioStationsPage;
  const watching = {};
  win.addEventListener = (type, fn) => { watching[type] = fn; };
  win.CSS = { escape: s => s };
  const stations = [
    { id: 'a', name: 'A', streamUrl: 'https://a.test/live' },
    { id: 'b', name: 'B', streamUrl: 'https://b.test/live' },
  ];
  const live = { url: 'https://a.test/live', loading: true };
  const stage = fakeStage();
  await R.render(pageCtx(stage, { stations, profile: { adminRole: true }, live }).ctx);
  const row = (id, state) => ({ dataset: { rsRow: id, rsState: state }, querySelector: () => null, ownerDocument: { activeElement: {} }, outerHTML: '' });
  const rows = [row('a', 'connecting'), row('b', 'idle')];
  stage.querySelectorAll = sel => (sel === '[data-rs-row]' ? rows : []);
  live.loading = false;
  live.playing = true;
  watching['octo-radio-change']();
  assert.match(rows[0].outerHTML, /Playing now/);
  assert.equal(rows[1].outerHTML, '');
});

test('Live radio and Radio stations name a station\'s source the same way', () => {
  const { OctoRadioStationsPage: R } = load();
  assert.equal(R.sourceWords({ streamUrl: 'http://127.0.0.1:59911/radio/stream/e91f' }), R.WORDS.madeByOcto);
  assert.equal(R.sourceWords({ streamUrl: 'https://s1.radio.test/live', homePageUrl: 'https://www.radio.test' }), 'radio.test');
});
