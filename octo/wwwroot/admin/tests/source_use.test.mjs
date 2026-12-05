// Runs the download source use line: `heartUseLine` over the status answers the server writes
// (the contract fixtures) and over entries changed only in `why` or in their places, and
// `renderSourceUse` over the three holders.
//
//   node --test "octo/wwwroot/admin/tests/*.test.mjs"

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const indexHtml = read('index.html');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

function fn(name) {
  const start = source.search(new RegExp(`^(async )?function ${name}\\(`, 'm'));
  assert.ok(start >= 0, `function ${name} is in admin.js`);
  const end = source.indexOf('\n}\n', start);
  assert.ok(end > start, `function ${name} ends`);
  return source.slice(start, end + 3);
}

const fixture = name => JSON.parse(readFileSync(new URL(`./fixtures/contract/${name}`, import.meta.url), 'utf8'));
const entryOf = (status, name) => {
  const found = status.heartSources.find(item => item.source === name);
  assert.ok(found, `${name} is in heartSources`);
  return found;
};

const esc = new Function(`${slice('const esc = (s)', '\n\n')}\nreturn esc;`)();
const restartText = `${slice('const SOULSEEK_RESTART_WORDS = {', '\n};')}\n};`;
const useBlock = slice('// ── Source use', '// ── end Source use');

function holder() {
  let html = '';
  return {
    hidden: true,
    dataset: {},
    writes: 0,
    get innerHTML() { return html; },
    set innerHTML(value) { html = value; this.writes += 1; },
  };
}

function page() {
  const holders = {
    'source-use-soulseek': holder(),
    'source-use-mornye': holder(),
    'source-use-lidarr': holder(),
  };
  const api = new Function('document', 'esc', `
    let currentSettings = null;
    let lastStatus = null;
    ${restartText}
    ${useBlock}
    return {
      heartUseLine, ord, renderSourceUse, words: SOULSEEK_RESTART_WORDS,
      setSettings(value) { currentSettings = value; },
      setStatus(value) { lastStatus = value; },
    };
  `)({ getElementById: id => holders[id] ?? null }, esc);
  return { ...api, holders };
}

const place = (position, of) => ({ position, of });

test('the shared-port status: Soulseek is the only source for both kinds, Mornye is skipped because it is off', () => {
  const base = fixture('status-admin.json');
  const { heartUseLine } = page();

  const soulseek = entryOf(base, 'Soulseek');
  assert.deepEqual(soulseek.song, place(1, 1), 'the fixture holds the place the server gives a lone Soulseek');
  assert.deepEqual(soulseek.album, place(1, 1));
  assert.notEqual(soulseek.pendingRestart, true);
  assert.deepEqual(heartUseLine(soulseek, { Soulseek: { Enabled: true } }), { text: 'Hearts use only this.', note: null });

  const mornye = entryOf(base, 'Mornye');
  assert.equal(mornye.why, 'mornyeOff');
  assert.ok(mornye.stepOn.song || mornye.stepOn.album, 'the derived Mornye row copies Soulseek\'s switches');
  const off = 'Its row is on in Streams & hearts, but Mornye is off, so hearts skip it.';
  const noAddress = 'Its row is on in Streams & hearts, but Mornye has no address yet, so hearts skip it.';
  const lineFor = settings => heartUseLine(mornye, settings);
  assert.deepEqual(lineFor({ Spotiflac: { Enabled: false } }), { text: "Hearts don't use this.", note: off });
  assert.equal(lineFor({}).note, off);
  assert.equal(lineFor(null).note, off);
  assert.equal(lineFor({ Spotiflac: { Enabled: true, Url: '' } }).note, noAddress);
  assert.equal(lineFor({ Spotiflac: { Enabled: true } }).note, noAddress);
  assert.equal(lineFor({ Spotiflac: { Enabled: true, Url: '   ' } }).note, noAddress);
  assert.equal(lineFor({ Spotiflac: { Enabled: true, Url: 'http://mornye:8000' } }).note, off);
  assert.equal(lineFor({ Spotiflac: { Enabled: false, Url: '' } }).note, off);
});

test('one note per why, derived from the fixture entries by changing why only', () => {
  const base = fixture('status-admin.json');
  const { heartUseLine } = page();
  const soulseek = entryOf(base, 'Soulseek');
  const mornye = entryOf(base, 'Mornye');
  const noteFor = (entry, why, settings = {}) => heartUseLine({ ...entry, why }, settings).note;

  assert.equal(noteFor(soulseek, 'serviceOff'), 'Its row is on in Streams & hearts, but Soulseek is switched off on this page, so hearts skip it.');
  assert.equal(noteFor(soulseek, 'notSetUp'), "Its row is on in Streams & hearts, but it isn't set up yet, so hearts skip it.");
  assert.equal(noteFor(mornye, 'notSetUp'), "Its row is on in Streams & hearts, but it isn't set up yet, so hearts skip it.");
  assert.equal(noteFor(soulseek, 'switchedOff'), null);
  assert.equal(noteFor(soulseek, null), null);
  assert.equal(noteFor(soulseek, 'mornyeOff', { Spotiflac: { Enabled: true, Url: '' } }), 'Its row is on in Streams & hearts, but Mornye has no address yet, so hearts skip it.');
  assert.equal(noteFor(soulseek, 'mornyeOff', { Spotiflac: { Enabled: false } }), 'Its row is on in Streams & hearts, but Mornye is off, so hearts skip it.');
});

test('a page note is given only while one of the row switches is on (entries built from the status shape)', () => {
  const { heartUseLine } = page();
  const entry = (stepOn, why) => ({ source: 'Soulseek', stepOn, inUse: false, why, song: null, album: null });
  assert.equal(heartUseLine(entry({ song: false, album: false }, 'notSetUp'), {}).note, null);
  assert.equal(heartUseLine(entry({ song: false, album: false }, 'serviceOff'), {}).note, null);
  assert.equal(heartUseLine({ source: 'Soulseek', inUse: false, why: 'notSetUp', song: null, album: null }, {}).note, null);
  assert.equal(heartUseLine(entry({ song: true, album: false }, 'notSetUp'), {}).note, "Its row is on in Streams & hearts, but it isn't set up yet, so hearts skip it.");
  assert.equal(heartUseLine(entry({ song: false, album: true }, 'serviceOff'), {}).note, 'Its row is on in Streams & hearts, but Soulseek is switched off on this page, so hearts skip it.');
});

test('Use Soulseek turned on and saved before the restart: not used, with the turned-on restart words', () => {
  const turnedOn = fixture('status-admin-soulseek-turned-on.json');
  const { heartUseLine, words } = page();
  const soulseek = entryOf(turnedOn, 'Soulseek');
  assert.equal(soulseek.pendingRestart, true, 'the server sends the flag; this test never sets it');
  assert.equal(soulseek.why, 'serviceOff');
  assert.equal(soulseek.inUse, false);
  assert.equal(soulseek.song, null);
  assert.equal(soulseek.album, null);
  assert.equal(words.on, 'Turned on. Restart Octo to apply.');
  assert.deepEqual(heartUseLine(soulseek, { Soulseek: { Enabled: true } }), {
    text: "Hearts don't use this.",
    note: 'Turned on. Restart Octo to apply.',
  });
});

test('Use Soulseek turned off and saved before the restart: still used, with the turned-off restart words', () => {
  const turnedOff = fixture('status-admin-soulseek-turned-off.json');
  const { heartUseLine, words } = page();
  const soulseek = entryOf(turnedOff, 'Soulseek');
  assert.equal(soulseek.pendingRestart, true);
  assert.equal(soulseek.why, null);
  assert.deepEqual(soulseek.song, place(1, 1));
  assert.deepEqual(soulseek.album, place(1, 1));
  assert.equal(words.off, 'Turned off. Restart Octo to apply.');
  assert.deepEqual(heartUseLine(soulseek, { Soulseek: { Enabled: false } }), {
    text: 'Hearts use only this.',
    note: 'Turned off. Restart Octo to apply.',
  });
});

test('the place wording, over the Soulseek fixture entry with only its places changed', () => {
  const { heartUseLine } = page();
  const soulseek = entryOf(fixture('status-admin.json'), 'Soulseek');
  const line = (song, album) => heartUseLine({ ...soulseek, song, album }, {});

  assert.deepEqual(line(null, null), { text: "Hearts don't use this.", note: null });
  assert.equal(line(place(1, 1), place(1, 1)).text, 'Hearts use only this.');
  assert.equal(line(place(2, 3), place(2, 3)).text, 'Hearts use this: 2nd of 3.');
  assert.equal(line(place(2, 3), null).text, 'Hearts use this: 2nd of 3 for song hearts, not for album hearts.');
  assert.equal(line(place(1, 1), null).text, 'Hearts use this: the only one for song hearts, not for album hearts.');
  assert.equal(line(null, place(1, 1)).text, 'Hearts use this: the only one for album hearts, not for song hearts.');
  assert.equal(line(null, place(3, 4)).text, 'Hearts use this: 3rd of 4 for album hearts, not for song hearts.');
  assert.equal(line(place(2, 3), place(1, 1)).text, 'Hearts use this: 2nd of 3 for song hearts, the only one for album hearts.');
  assert.equal(line(place(1, 2), place(2, 2)).text, 'Hearts use this: 1st of 2 for song hearts, 2nd of 2 for album hearts.');
  assert.equal(line(place(2, 3), place(2, 4)).text, 'Hearts use this: 2nd of 3 for song hearts, 2nd of 4 for album hearts.');
});

test('ord reads 1st to 13th and keeps the teens apart', () => {
  const { ord } = page();
  assert.deepEqual([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13].map(ord),
    ['1st', '2nd', '3rd', '4th', '5th', '6th', '7th', '8th', '9th', '10th', '11th', '12th', '13th']);
  assert.deepEqual([21, 22, 23, 101, 111, 112, 113].map(ord), ['21st', '22nd', '23rd', '101st', '111th', '112th', '113th']);
});

test('no entry gives no line', () => {
  const { heartUseLine } = page();
  assert.equal(heartUseLine(undefined, {}), null);
  assert.equal(heartUseLine(null, {}), null);
});

test('renderSourceUse draws each holder from the status answer and hides it without an entry', () => {
  const base = fixture('status-admin.json');
  const world = page();
  world.setSettings({ Soulseek: { Enabled: true }, Spotiflac: { Enabled: false } });
  world.renderSourceUse(base);

  const soulseek = world.holders['source-use-soulseek'];
  assert.equal(soulseek.hidden, false);
  assert.equal(soulseek.innerHTML,
    '<p class="source-use-line">Hearts use only this. <button type="button" class="link-button" data-open-tab="downloads/download-sources">Change in Streams &amp; hearts</button></p>');

  const mornye = world.holders['source-use-mornye'];
  assert.equal(mornye.hidden, false);
  assert.match(mornye.innerHTML, /^<p class="source-use-line">Hearts don&#39;t use this\. <button /);
  assert.match(mornye.innerHTML, /<p class="source-use-note">Its row is on in Streams &amp; hearts, but Mornye is off, so hearts skip it\.<\/p>$/);

  entryOf(base, 'Lidarr');
  assert.equal(world.holders['source-use-lidarr'].hidden, false);

  world.renderSourceUse({});
  for (const id of Object.keys(world.holders)) {
    assert.equal(world.holders[id].hidden, true, id);
    assert.equal(world.holders[id].innerHTML, '', id);
  }
});

test('with no argument renderSourceUse reads the last status, and a line is not redrawn when its words are the same', () => {
  const base = fixture('status-admin.json');
  const world = page();
  world.setSettings({});
  world.setStatus(base);
  world.renderSourceUse();
  const soulseek = world.holders['source-use-soulseek'];
  assert.equal(soulseek.hidden, false);
  assert.equal(soulseek.writes, 1);
  world.renderSourceUse();
  world.renderSourceUse(base);
  assert.equal(soulseek.writes, 1, 'the same words are not written again');
  world.renderSourceUse(fixture('status-admin-soulseek-turned-on.json'));
  assert.equal(soulseek.writes, 2, 'new words are written');
});

test('the page draws the lines from every status read, after settings load, and holds the words where the restart bit says', () => {
  const refresh = slice('async function refreshStatus()', 'function drawStatusFailure(');
  const draw = slice('function drawStatus(data)', 'function renderUpdatedLine(');
  const drawnCall = refresh.indexOf('drawStatus(data);');
  assert.ok(drawnCall >= 0 && drawnCall < refresh.lastIndexOf('} catch'), 'a failed read leaves the lines as they were');
  const checks = draw.indexOf('renderDownloadChecks(data.downloads);');
  const drawn = draw.indexOf('renderSourceUse(data);');
  assert.ok(checks >= 0 && drawn > checks, 'renderSourceUse(data) follows renderDownloadChecks');
  assert.ok(draw.indexOf('syncHeartSourcePaused(data);') > checks);
  assert.ok(fn('loadSettings').includes('renderSourceUse();'));
  const words = source.indexOf('const SOULSEEK_RESTART_WORDS = {');
  assert.ok(words > 0 && words < source.indexOf('const ACOUSTID_CONNECT_WORDS = {'));
  for (const id of ['source-use-soulseek', 'source-use-mornye', 'source-use-lidarr']) {
    assert.ok(indexHtml.includes(`id="${id}"`), `${id} is in index.html`);
  }
  assert.ok(indexHtml.includes('data-spot="download-sources"'), 'the link opens a spot that exists');
});
