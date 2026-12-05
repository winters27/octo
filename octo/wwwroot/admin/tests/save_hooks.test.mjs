// What saving a card does afterwards. The follow-ups of saveForm are keyed by the card's
// data-section; this test reads them out of admin.js, asks which fire for each section, and
// checks that none of them writes a value into a form.
//
//   node --test octo/wwwroot/admin/tests/save_hooks.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast } from './lib/source_text.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function sliceSaveForm() {
  const found = /^(?:async )?function saveFormRun\(/m.exec(source);
  assert.ok(found, 'saveFormRun is in admin.js');
  const end = source.indexOf('\n}\n', found.index);
  assert.ok(end > found.index, 'saveFormRun ends');
  return source.slice(found.index, end + 3);
}

// The text after `open` up to its matching close, ignoring brackets inside quotes.
function balanced(text, from, open, close) {
  let depth = 0;
  let quote = null;
  for (let at = from; at < text.length; at++) {
    const char = text[at];
    if (quote) {
      if (char === '\\') at++;
      else if (char === quote) quote = null;
    } else if (char === "'" || char === '"' || char === '`') quote = char;
    else if (char === open) depth++;
    else if (char === close && --depth === 0) return at;
  }
  return -1;
}

// Every `if (...)` whose condition reads form.dataset.section: its condition and what it runs.
function followUps(text) {
  const found = [];
  for (let at = text.indexOf('if ('); at >= 0; at = text.indexOf('if (', at + 1)) {
    const open = at + 3;
    const close = balanced(text, open, '(', ')');
    if (close < 0) continue;
    const condition = text.slice(open + 1, close);
    let bodyStart = close + 1;
    while (/\s/.test(text[bodyStart])) bodyStart++;
    const bodyEnd = text[bodyStart] === '{' ? balanced(text, bodyStart, '{', '}') + 1 : text.indexOf(';', bodyStart) + 1;
    if (condition.includes('form.dataset.section')) found.push({ condition, body: text.slice(bodyStart, bodyEnd) });
    at = Math.max(at, bodyEnd - 1);
  }
  return found;
}

const WRITES_A_VALUE = /\.(?:value|checked)\s*=(?!=)/;

const followUpList = followUps(sliceSaveForm());

function runsFor(section) {
  return followUpList
    .filter(({ condition }) => new Function('form', `return Boolean(${condition});`)({ id: '', dataset: { section } }))
    .map(({ body }) => body)
    .join('\n');
}

test('the reader finds the section follow-ups, and sees a value written into a form', () => {
  const small = followUps(`
    if (form.id === 'x') one();
    if (form.dataset.section === 'a' || form.dataset.section?.startsWith('b-')) {
      two(); field.value = 'x';
    }
    if (form.dataset.section === 'c') three();`);
  assert.deepEqual(small.map(({ body }) => body.replace(/\s+/g, ' ').trim()), ["{ two(); field.value = 'x'; }", 'three();']);
  assert.match(small[0].body, WRITES_A_VALUE);
});

test('the follow-ups are found', () => {
  atLeast('section follow-ups in saveForm', followUpList, 6);
});

test('Last.fm scrobbling reloads for the account and the scrobbling cards, not for radio cards', () => {
  for (const section of ['lastfm', 'lastfm-scrobble']) assert.match(runsFor(section), /loadLastFmScrobbling/, section);
  for (const section of ['lastfm-radio', 'lastfm-publication', 'lastfm-personalized', 'lastfm-discovery', 'radio-sources']) {
    assert.doesNotMatch(runsFor(section), /loadLastFmScrobbling/, section);
  }
});

test('the radio switches and your-stations cards read Station status again', () => {
  for (const section of ['lastfm-radio', 'lastfm-personalized']) assert.match(runsFor(section), /loadRadioStatus\(\)/, section);
  for (const section of ['lastfm', 'lastfm-scrobble', 'lastfm-publication', 'lastfm-discovery', 'radio-sources']) {
    assert.doesNotMatch(runsFor(section), /loadRadioStatus/, section);
  }
});

test('the AcoustID account card reads the re-check offer again, and the checks card still does', () => {
  assert.match(runsFor('checks-account'), /setTimeout\(loadReviewSweep, 700\)/);
  assert.match(runsFor('soulseek-verify'), /loadReviewSweep/);
});

test('every section a follow-up names is a card in index.html', () => {
  const sections = [...html.matchAll(/<form[^>]*\bdata-section="([^"]+)"/g)].map(found => found[1]);
  atLeast('cards in index.html', sections, 40);
  for (const { condition } of followUpList) {
    for (const found of condition.matchAll(/form\.dataset\.section\s*===\s*'([^']+)'/g)) {
      assert.ok(sections.includes(found[1]), `${found[1]} is a card`);
    }
    for (const found of condition.matchAll(/startsWith\('([^']+)'\)/g)) {
      assert.ok(sections.some(section => section.startsWith(found[1])), `a card starts with ${found[1]}`);
    }
  }
});

test('no follow-up writes a value or a checked state into a form', () => {
  for (const { condition, body } of followUpList) assert.doesNotMatch(body, WRITES_A_VALUE, condition);
});

// ── Soulseek, Mornye and Lidarr follow-ups ──
import assert2c from 'node:assert/strict';
import { readFileSync as readFile2c } from 'node:fs';
import { test as test2c } from 'node:test';
import vm2c from 'node:vm';

const source2c = readFile2c(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html2c = readFile2c(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function functionText2c(name) {
  const start = source2c.indexOf(`function ${name}(`);
  const end = source2c.indexOf('\n}\n', start);
  assert2c.ok(start > 0 && end > start, `${name} is in admin.js`);
  return source2c.slice(start, end + 3);
}

test2c('saving the downloads and Lidarr connection cards redraws what depends on them', () => {
  for (const line of ["if (form.dataset.section === 'downloads') syncAsianScriptsHold();", "if (form.dataset.section === 'lidarr-connection') syncLidarrGets();"]) {
    assert2c.ok(source2c.includes(line), line);
  }
  for (const section of ['downloads', 'lidarr-connection']) assert2c.ok(html2c.includes(`data-section="${section}"`), section);
});

test2c('saving a Mornye card redraws the Asian scripts switch before it asks Mornye again', () => {
  const found = /syncMornyeNotifyRow\(\);\s*syncAsianScriptsHold\(\);\s*setTimeout\(loadMornyeNow, 700\);/.test(source2c);
  assert2c.ok(found, 'syncAsianScriptsHold runs between syncMornyeNotifyRow and the Mornye read');
  const block = source2c.slice(source2c.indexOf("form.dataset.section?.startsWith('spotiflac')"), source2c.indexOf('setTimeout(loadMornyeNow'));
  assert2c.ok(block.includes('syncMornyeNotifyRow()') && block.includes('syncAsianScriptsHold()'));
});

test2c('loading the settings and restoring a card redraw the megabytes box and the two holds', () => {
  const load = functionText2c('loadSettings');
  for (const call of ['syncMinSizeMb();', 'syncLidarrGets();', 'syncAsianScriptsHold();']) assert2c.ok(load.includes(call), `loadSettings runs ${call}`);
  assert2c.ok(functionText2c('revertForm').includes('syncMinSizeMb();'), 'restoring a card puts the megabytes back with the bytes');
});

test2c('the new follow-ups and syncs only hold, show or hide: none writes a value or a checked state', () => {
  const written = /\.(?:value|checked)\s*=(?!=)/;
  const lines = source2c.split('\n').filter(line => /^\s*if \(form\.dataset\.section === '(?:downloads|lidarr-connection)'\) sync/.test(line));
  assert2c.equal(lines.length, 2);
  for (const line of lines) assert2c.doesNotMatch(line, written);
  for (const name of ['syncAsianScriptsHold', 'syncLidarrGets']) assert2c.doesNotMatch(functionText2c(name), written, name);
});

test2c('the follow-ups run for their own cards and no others', () => {
  const ran = [];
  const context = { syncAsianScriptsHold: () => ran.push('asian'), syncLidarrGets: () => ran.push('gets') };
  for (const section of ['downloads', 'lidarr-connection', 'lidarr-defaults', 'soulseek-conn']) {
    for (const line of source2c.split('\n').filter(text => /^\s*if \(form\.dataset\.section === '(?:downloads|lidarr-connection)'\) sync/.test(text))) {
      vm2c.runInNewContext(line, { ...context, form: { dataset: { section } } });
    }
  }
  assert2c.deepEqual(ran, ['asian', 'gets']);
});

import save2dAssert from 'node:assert/strict';
import { readFileSync as save2dRead } from 'node:fs';
import { test as save2dTest } from 'node:test';

const save2dJs = save2dRead(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const save2dHtml = save2dRead(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const save2dTrimmed = save2dJs.split('\n').map(line => line.trim());

// The follow-ups this page's cards run after a save, trimmed, with the form each one names.
const SAVE_2D_LINES = [
  ["if (form.dataset.section === 'generated-playlists-draw') renderNewShareMirror();", ['generated-playlists-draw']],
  ["if (form.dataset.section === 'listenbrainz') syncLbReach();", ['listenbrainz']],
  ["if (form.dataset.section === 'lastfm') loadRadioKeyState();", ['lastfm']],
  ["if (form.dataset.section === 'lastfm' || form.dataset.section === 'lastfm-scrobble') setTimeout(loadLastFmScrobbling, 700);", ['lastfm', 'lastfm-scrobble']],
];

save2dTest('the Radio, Mixes, Last.fm and ListenBrainz follow-ups are in saveForm once each, and name forms that exist', () => {
  for (const [line, sections] of SAVE_2D_LINES) {
    save2dAssert.equal(save2dTrimmed.filter(found => found === line).length, 1, `${line} is one line`);
    for (const section of sections) save2dAssert.ok(save2dHtml.includes(`data-section="${section}"`), `${section} is a form`);
  }
  const radio = save2dTrimmed.filter(line => line.includes("'lastfm-radio'") && line.includes('loadRadioStatus()'));
  save2dAssert.ok(radio.length >= 1, 'saving the Radio card draws the status again');
  save2dAssert.equal(save2dTrimmed.some(line => line.includes("startsWith('lastfm')")), false, 'the scrobbling reload no longer runs for every Last.fm form');
});

save2dTest('those follow-ups draw and read; none writes a value into a control', () => {
  const lines = [...SAVE_2D_LINES.map(([line]) => line), ...save2dTrimmed.filter(line => line.includes("'lastfm-radio'") && line.includes('loadRadioStatus()'))];
  for (const line of lines) save2dAssert.doesNotMatch(line, /\.(value|checked|selected)\s*=[^=]/, line);
});
