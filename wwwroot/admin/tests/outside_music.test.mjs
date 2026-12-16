// Outside music on the dashboard: the Search page's row with its three positions, the line under
// it that follows the pick, the rest of the card held under Off with the reason inside it, the
// line at the top of Streams & hearts in every mode and on Radio under Off, Better quality closed
// while nothing found online is saved, the import wait in words, a queued job's note, the
// replacement line's one period, and the note that says when settings.json, not the environment,
// sets the mode. Runs the page's own blocks on the real markup.
//
//   node --test wwwroot/admin/tests/outside_music.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';
import { esc, lossyPage, songs } from './lib/lossy_page.mjs';
import { atLeast } from './lib/source_text.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('../admin.js');
const html = read('../index.html');
const upgradeWorker = read('../../../crates/octo/src/services/library/quality_upgrade_worker.rs');
const SAVES_OFF = /SAVES_OFF_WAITING: &str = "([^"]+)"/.exec(read('../../../crates/octo/src/services/outside_music.rs'))[1];
const upgrades = JSON.parse(read('./fixtures/contract/upgrades.json'));

function between(text, from, to) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start + from.length);
  assert.ok(start >= 0 && end > start, `${from.trim()} is there`);
  return text.slice(start, end);
}
const fn = head => `${between(source, head, '\n}\n')}\n}\n`;
const pane = name => `${between(html, `<section data-pane="${name}">`, '\n      </section>')}\n      </section>`;

const ERRORS = between(source, '// ── Errors', '// ── end Errors');
const DEPENDS = between(source, '// ── Dependents', '// ── end Dependents');
const OUTSIDE = between(source, '// ── Outside music', '// ── end Outside music');
const ENV_WORDS = fn('function configEnvWords(meta) {');
const MODES = ['Off', 'StreamOnly', 'StreamAndSave'];

const LINES = {
  Off: 'Only your library shows. Songs found online stay out of search, radio, stations and charts, and nothing found online is saved.',
  StreamOnly: 'Songs found online show and play, and nothing found online is saved. A heart on one keeps a link that plays from where it was found.',
  StreamAndSave: 'Songs found online show and play, and hearts and your download settings save them into your library.',
};
const DOWNLOADS = {
  Off: "Outside music is off, so songs found online don't show or play on this server, and nothing on this page saves a song into your library until it is Stream and save.",
  StreamOnly: 'Outside music is Stream only, so songs found online play but are never saved: a heart keeps a link instead of a download, and nothing on this page saves a song into your library until it is Stream and save.',
  StreamAndSave: 'Outside music is Stream and save, so hearts and the settings on this page save songs found online into your library.',
};
const HELD = "Outside music is off, so the settings below don't apply until it is Stream only or Stream and save.";
const RADIO = "Outside music is off, so radio plays only songs in your library and your stations don't show in any app.";
const FIX = '<button type="button" class="link-button" data-open-tab="search/outside-music">Change it under Search</button>';
const SAYS = { Off: 'Outside music is off', StreamOnly: 'Outside music is Stream only' };

function world(saved = 'StreamAndSave') {
  const doc = parseHtml(`<body>${pane('search')}${pane('downloads')}${pane('radio')}</body>`);
  const context = {
    document: doc,
    console: { warn() {} },
    syncSegments() {},
    currentSettings: { Subsonic: { OutsideMusic: saved }, _meta: { Install: 'docker' } },
  };
  vm.createContext(context);
  for (const code of [ERRORS, DEPENDS, ENV_WORDS, OUTSIDE]) vm.runInContext(code, context);
  context.syncDependents();
  const el = id => doc.getElementById(id);
  const pick = mode => {
    el('f-outside-music').value = mode;
    el('f-outside-music').dispatchEvent(new Event('change', { bubbles: true }));
  };
  return { doc, context, el, pick };
}

test('the Outside music row leads its card with three positions, Stream and save until the saved value loads', () => {
  const { doc, el } = world();
  const form = doc.querySelector('form[data-section="subsonic-behavior"]');
  const row = doc.querySelector('[data-spot="outside-music"]');
  assert.equal(form.firstElementChild, row, 'the row opens the card');
  assert.equal(row.querySelector('.set-info-t').textContent, 'Outside music');
  assert.ok(row.querySelector('.seg[data-seg-for="f-outside-music"]'), 'the row holds its segmented control');
  const select = el('f-outside-music');
  assert.equal(select.getAttribute('name'), 'Subsonic.OutsideMusic');
  assert.deepEqual(select.options.map(option => option.getAttribute('value')), MODES);
  assert.deepEqual(select.options.map(option => option.textContent), ['Off', 'Stream only', 'Stream and save']);
  assert.equal(select.value, 'StreamAndSave', 'a page that could not read the setting never saves Off');
  const group = doc.querySelector('[data-depends-on="f-outside-music"]');
  assert.ok(group.classList.contains('set-group'));
  assert.equal(group.getAttribute('data-depends-when'), 'StreamOnly|StreamAndSave');
  const others = [...form.querySelectorAll('[name]')].filter(field => field !== select);
  atLeast("the card's other settings", others, 9);
  for (const field of others) assert.ok(group.contains(field), `${field.getAttribute('name')} waits on Outside music`);
});

test('the line under the row follows the position picked, before saving', () => {
  const w = world();
  assert.equal(w.el('outside-music-line').textContent, LINES.StreamAndSave, "the page's own words match its default");
  for (const mode of MODES) {
    w.pick(mode);
    assert.equal(w.el('outside-music-line').textContent, LINES[mode], mode);
  }
});

test('Off holds the rest of the card and says why inside it; Stream only and Stream and save leave it alone', () => {
  const w = world();
  const group = w.doc.querySelector('[data-depends-on="f-outside-music"]');
  const note = group.querySelector('[data-held-only]');
  const fields = [...group.querySelectorAll('input, select')];
  const onTheirOwn = fields.map(field => field.disabled);
  assert.ok(onTheirOwn.includes(false), 'some of the card is free before the pick');
  assert.equal(note.textContent.trim(), HELD);
  assert.equal(note.hidden, true, 'no reason while nothing is held');
  w.pick('Off');
  assert.ok(group.classList.contains('is-held'));
  assert.equal(group.getAttribute('aria-disabled'), 'true');
  assert.equal(note.hidden, false, 'the reason shows where the dimmed settings are');
  assert.ok(fields.every(field => field.disabled && field.hasAttribute('data-held')), 'held, and still saved');
  assert.equal(w.el('f-outside-music').disabled, false, 'the choice itself is never held');
  for (const mode of ['StreamOnly', 'StreamAndSave']) {
    w.pick(mode);
    assert.equal(group.classList.contains('is-held'), false, mode);
    assert.equal(note.hidden, true, mode);
    assert.deepEqual(fields.map(field => field.disabled), onTheirOwn, `${mode}: each field is back to what its own switch says`);
  }
});

test('Streams & hearts says the saved mode in every mode and Radio says so under Off, each with the way to the setting', () => {
  const before = world();
  assert.equal(before.el('outside-music-downloads').hidden, true, 'nothing is said before the settings load');
  assert.equal(before.el('outside-music-radio').hidden, true);
  for (const mode of MODES) {
    const w = world(mode);
    w.context.syncOutsideMusicPages();
    const downloads = w.el('outside-music-downloads');
    assert.equal(downloads.hidden, false, mode);
    assert.equal(downloads.querySelector('[data-outside-words]').textContent, DOWNLOADS[mode], mode);
    assert.ok(downloads.innerHTML.endsWith(FIX), `${mode}: the way to the setting`);
    assert.equal(w.el('outside-music-radio').hidden, mode !== 'Off', mode);
  }
  const radio = world('Off').el('outside-music-radio');
  assert.equal(radio.querySelector('span').textContent, RADIO);
  assert.ok(radio.innerHTML.endsWith(FIX));
  const older = world(null);
  older.context.syncOutsideMusicPages();
  assert.equal(older.el('outside-music-downloads').querySelector('[data-outside-words]').textContent, DOWNLOADS.StreamAndSave, 'no reported mode reads as today');
  assert.equal(older.el('outside-music-radio').hidden, true);
});

test('the address the weekly upgrade sends people to lands on this row', () => {
  assert.ok(upgradeWorker.includes('tab: Some("search/outside-music")'), 'the weekly upgrade names the row');
  assert.equal([...html.matchAll(/data-spot="outside-music"/g)].length, 1);
  const row = world().doc.querySelector('[data-spot="outside-music"]');
  assert.ok(row.closest('section[data-pane="search"]'));
  assert.ok(row.querySelector('#f-outside-music'));
});

const gateAnswers = upgrades.gate ? [upgrades] : Object.values(upgrades).filter(value => value && typeof value === 'object' && value.gate);
const openAnswer = gateAnswers.find(answer => answer.gate.open === true);
const openView = () => ({ ...openAnswer, jobs: [], plan: ['Soulseek'], soulseek: null, source: 'Soulseek', why: 'Two run at a time.' });

function betterQuality(mode, view = openView()) {
  const page = lossyPage();
  page.context.currentSettings = { Subsonic: { OutsideMusic: mode } };
  page.run(OUTSIDE);
  page.lossy.rows = songs(1);
  page.lossy.picked.add('s0');
  page.lossy.view = view;
  page.run('renderLossy()');
  return page;
}

test('Better quality is closed while nothing found online is saved, says why, and points to the setting', () => {
  assert.ok(openAnswer, 'upgrades.json has an open gate');
  for (const mode of ['StreamOnly', 'Off']) {
    const { byId } = betterQuality(mode);
    assert.equal(byId('lossy-gate').hidden, false, mode);
    assert.equal(byId('lossy-gate').innerHTML, `${esc(`${SAYS[mode]}, so Octo doesn't download better copies of your songs now.`)} ${FIX}`);
    assert.equal(byId('lossy-go').disabled, true, mode);
  }
  const open = betterQuality('StreamAndSave');
  assert.equal(open.byId('lossy-gate').hidden, true);
  assert.equal(open.byId('lossy-go').disabled, false);
  const signedOut = betterQuality('StreamOnly', { jobs: [] });
  assert.equal(signedOut.byId('lossy-gate').innerHTML, esc('Sign in with your Navidrome admin account to use this page.'), 'signing in is asked first');
});

test('a queued Better quality job shows the note its row carries, and nothing when it has none', () => {
  const page = lossyPage();
  assert.ok(page.context.lossyStatus({ job: { state: 'queued', note: SAVES_OFF } }).includes(`<span class="lossy-detail">${esc(SAVES_OFF)}</span>`));
  assert.equal(page.context.lossyStatus({ job: { state: 'queued' } }).includes('lossy-detail'), false);
});

test('a replacement still waiting reads its note once, ending in one period', async () => {
  const shown = [];
  const context = {
    finder: { look: { song: { libraryId: 'L1' } } },
    lossyFetch: async () => ({ ok: true, json: async () => ({ jobs: [{ id: 'L1', state: 'queued', note: SAVES_OFF }] }) }),
    setFindStatus: (id, status) => shown.push(status),
    setTimeout: () => 0,
    loadAcquisitions() {},
  };
  vm.createContext(context);
  vm.runInContext(fn('function followReplacement(copyId, libraryId, plain) {'), context);
  context.followReplacement('c1', 'L1', false);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(shown.length, 1);
  assert.equal(shown[0].kind, 'busy');
  assert.equal(shown[0].text, `Replacing... ${SAVES_OFF}`);
});

function trickle(mode, fields = {}) {
  const doc = parseHtml(`<body>${pane('imports')}</body>`);
  const context = {
    document: doc,
    console: { warn() {} },
    currentSettings: { Subsonic: { OutsideMusic: mode } },
    imp: { view: { trickle: { state: 'savesOff', label: SAVES_OFF, perHour: 4, queued: 3, downloading: 0, done: 0, notFound: 2, skipped: 0, ...fields }, acoustIdKey: null } },
    renderImportKeyLine() {},
  };
  context.impEl = id => doc.getElementById(id);
  vm.createContext(context);
  for (const code of [OUTSIDE, fn('function renderTrickle() {'), fn('function impSavesOffLine() {')]) vm.runInContext(code, context);
  context.renderTrickle();
  return id => doc.getElementById(id);
}

test('the import wait names the mode and the way back, and offers no retry while saves are off', () => {
  for (const mode of ['StreamOnly', 'Off']) {
    const el = trickle(mode);
    assert.equal(el('imp-trickle-title').textContent, 'Waiting for Stream and save', mode);
    const line = el('imp-trickle-line');
    assert.equal(line.textContent, `${SAYS[mode]}, so this server doesn't save songs found online. The waiting songs are fetched once it is Stream and save. Change it under Search 3 waiting, 2 no copy found.`);
    assert.equal(line.querySelector('button').getAttribute('data-open-tab'), 'search/outside-music');
    assert.equal(el('imp-retry').hidden, true, `${mode}: Look for copies again would be refused`);
  }
  const running = trickle('StreamAndSave', { state: 'running', label: 'Waiting for the next turn' });
  assert.equal(running('imp-trickle-title').textContent, 'Waiting for the next turn');
  assert.equal(running('imp-retry').hidden, false, 'with saves on, not found songs can be tried again');
});

test('the row says when settings.json, not the environment, sets the mode', async () => {
  const row = fields => ({ Key: 'Subsonic:OutsideMusic', Value: 'Off', IsSecret: false, Source: 'file', EnvSet: true, SameAsEnv: false, SameAsDefault: false, Pinned: false, ...fields });
  const answer = keys => async () => ({ ok: true, json: async () => ({ keys }) });
  const shown = async api => {
    const w = world();
    w.context.api = api;
    await w.context.loadOutsideMusicSource();
    return w.el('outside-music-env');
  };
  const line = await shown(answer([row()]));
  assert.equal(line.hidden, false);
  assert.equal(line.textContent, 'This choice is saved on this page, so it is used instead of the one set in docker-compose.yml or .env. Open Settings file');
  assert.equal(line.querySelector('button').getAttribute('data-open-tab'), 'raw/values');
  const quiet = [
    ['the same value in both', answer([row({ SameAsEnv: true, Pinned: true })])],
    ['set by the environment only', answer([row({ Source: 'environment' })])],
    ['saved here with nothing in the environment', answer([row({ EnvSet: false })])],
    ['not listed', answer([])],
    ['a refused read', async () => ({ ok: false, json: async () => ({}) })],
    ['no answer', async () => { throw new Error('offline'); }],
  ];
  for (const [why, api] of quiet) assert.equal((await shown(api)).hidden, true, why);
});

test('the page reads the mode at load, after the Search card saves, on Undo and when Search opens', () => {
  const load = fn('async function loadSettings() {');
  assert.ok(load.includes('  syncOutsideMusicLine();\n  syncOutsideMusicPages();\n'));
  assert.ok(load.indexOf('syncOutsideMusicPages();') < load.lastIndexOf('syncDependents();'), 'before the holds are worked out');
  assert.ok(fn('async function saveFormRun(form) {').includes("if (form.dataset.section === 'subsonic-behavior') { syncOutsideMusicPages();"));
  assert.ok(fn('function revertForm(form) {').includes("if (typeof syncOutsideMusicLine === 'function') syncOutsideMusicLine();"));
  assert.ok(fn('function activateTab(name, { focus = false } = {}) {').includes("if (name === 'search' && typeof loadOutsideMusicSource === 'function') loadOutsideMusicSource();"));
});
