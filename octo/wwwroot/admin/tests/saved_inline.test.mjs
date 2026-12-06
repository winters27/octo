// Saving: the `// ── Saving` block of admin.js (saveForm, entries and fingerprints, Undo,
// rebaseSaved, saveInline and savedMark), run in a vm against the page's real markup or small
// hand-made forms, with the page's other functions stood in by fakes.
//
//   node --test octo/wwwroot/admin/tests/saved_inline.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
const source = read('../admin.js');
const css = read('../admin.css');
const html = read('../index.html');

function blockOf(name) {
  const start = source.indexOf(`// ── ${name}`);
  const end = source.indexOf(`// ── end ${name}`);
  assert.ok(start > 0 && end > start, `the ${name} block is in admin.js`);
  return source.slice(start, end);
}
const dependents = blockOf('Dependents');
const saving = blockOf('Saving');

function functionSource(name) {
  const found = new RegExp(`^(?:async )?function ${name}\\(`, 'm').exec(source);
  assert.ok(found, `${name} is in admin.js`);
  return source.slice(found.index, source.indexOf('\n}\n', found.index) + 3);
}

const quiet = ['renderOctoAddresses', 'renderRestartPending', 'renderSetupChecklist', 'renderTrustedProxies', 'loadLastFmScrobbling',
  'loadAnimatedArt', 'loadPrefetch', 'renderHeartSourceOrder', 'syncMornyeNotifyRow', 'loadMornyeNow', 'loadReviewSweep', 'refreshStatus', 'loadRadioStatus',
  'renderLyricsSources', 'renderChartChoices', 'renderRadioDiscovery', 'renderGenreMappings', 'renderLibraryActions', 'syncPlaybackSourceControl', 'syncSaveSongsInControl',
  'updateStreamSettings', 'updateYouTubeFormat', 'syncMinSizeMb', 'syncAlbumHeartsWarning', 'syncAsianScriptsHold', 'syncLidarrGets', 'syncGenreUnknownRow', 'syncLibraryActionsNotice', 'syncLanguagePick', 'updateDiscoveryBanner', 'syncSegments', 'loadLidarrOptions'];
const accepting = ['syncRadioDiscoveryInput', 'syncGenreMappingsInput', 'syncLibraryActionsInput', 'lastFmAccountMaySave', 'askConfirm'];

// A page to run the saving code in. `server` is what GET /api/admin/settings answers; every
// POST is kept in `posts`, and `onPost(patch)` may return a response to send instead of an
// acknowledgment. Timers longer than a second (the tick's hide timer) wait for `runHeld()`.
function world({ markup, doc = parseHtml(`<body>${markup}</body>`), server = {}, extra = '' } = {}) {
  const posts = [];
  const held = new Map();
  const timers = new Map();
  let nextId = 1;
  const w = { doc, posts, server, onPost: null, held };
  const answer = body => ({ ok: true, status: 200, json: async () => body });
  const context = {
    document: doc,
    Event,
    window: { addEventListener() {} },
    console: { warn() {}, log() {} },
    currentSettings: {},
    navItems: [],
    srAlert: null,
    rawDirty: false,
    rawForm: null,
    isFieldDirty: () => false,
    icon: name => `<svg class="icon" aria-hidden="true"><use href="#${name}"/></svg>`,
    esc: text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]),
    api: async (url, options = {}) => {
      if (options.method === 'POST') {
        const patch = JSON.parse(options.body);
        posts.push(patch);
        return (await w.onPost?.(patch)) ?? answer({});
      }
      return answer(w.server);
    },
    failure: async (response, fallback) => {
      const body = await response.json();
      return Object.assign(new Error(body?.error ?? fallback), { people: true, status: response.status });
    },
    failureWords: (error, fallback) => (error?.people ? error.message : fallback),
    setTimeout: (fn, ms = 0) => {
      const id = nextId++;
      if (ms > 1000) {
        held.set(id, fn);
      } else {
        const handle = setTimeout(() => {
          timers.delete(id);
          fn();
        }, Math.min(ms, 5));
        timers.set(id, handle);
      }
      return id;
    },
    clearTimeout: id => {
      held.delete(id);
      const handle = timers.get(id);
      if (handle !== undefined) {
        clearTimeout(handle);
        timers.delete(id);
      }
    },
  };
  quiet.forEach(name => { context[name] = () => {}; });
  accepting.forEach(name => { context[name] = async () => true; });
  vm.createContext(context);
  w.context = context;
  w.run = code => vm.runInContext(code, context);
  w.runHeld = () => { [...held.values()].forEach(fn => fn()); held.clear(); };
  w.load = () => {
    w.run(dependents);
    w.run(saving);
    if (extra) w.run(extra);
  };
  w.el = id => doc.getElementById(id);
  w.forms = () => Array.from(doc.querySelectorAll('form[data-section]'));
  // The save bar and the "unchanged" picture every card gets when the page loads.
  w.prepare = () => w.forms().forEach(form => { context.ensureSaveBar(form); context.markClean(form); });
  w.type = (el, value) => { el.value = value; el.dispatchEvent(new Event('input', { bubbles: true })); };
  w.status = form => form.querySelector('.saved-status')?.textContent ?? '';
  return w;
}

const deferred = () => {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
};
const tick = () => new Promise(resolve => setTimeout(resolve, 15));

// ── (a) saveInline ──────────────────────────────────────────────────────────

const ROW = `
  <div class="set-row" id="row"><div class="set-info"><div class="set-info-t">Share</div></div>
    <label class="switch"><input type="checkbox" id="sw"></label></div>`;

function inline() {
  const w = world({ markup: ROW });
  assert.equal(w.run('typeof wait'), 'undefined', 'the harness supplies no wait; the block must define its own');
  w.load();
  assert.equal(w.run('typeof wait'), 'function', 'the Saving block defines wait');
  w.run('INLINE_SETTLE_MS = 0');
  const sent = [];
  const restored = [];
  const options = overrides => ({
    was: false, want: true, row: w.el('row'),
    save: async state => { sent.push(state); },
    restore: state => { restored.push([state, w.run("inlineBusy('k')")]); },
    ...overrides,
  });
  return { w, sent, restored, options, start: overrides => w.context.saveInline('k', options(overrides)) };
}

test('(a) one toggle sends once and marks the row saved', async () => {
  const { w, sent, start } = inline();
  await start();
  assert.deepEqual(sent, [true]);
  const mark = w.el('row').querySelector('.set-saved');
  assert.ok(mark.classList.contains('is-shown'));
  assert.equal(mark.textContent, 'Saved');
  assert.equal(mark.getAttribute('role'), 'status');
  assert.equal(mark.nextElementSibling.localName, 'label', 'the tick sits before the control');
});

test('(a) a double click sends nothing, and three quick toggles send once', async () => {
  const one = inline();
  const first = one.start({ was: false, want: true });
  const second = one.start({ was: false, want: false });
  assert.equal(first, second, 'both calls get the one run');
  await first;
  assert.deepEqual(one.sent, [], 'back where it started: nothing to send');
  assert.equal(one.w.el('row').querySelector('.set-saved'), null, 'and nothing to mark');

  const three = inline();
  const run = three.start({ want: true });
  three.start({ want: false });
  three.start({ want: true });
  await run;
  assert.deepEqual(three.sent, [true]);
});

test('(a) a toggle during an in-flight save ends with the last state, and returning to the sent state sends nothing more', async () => {
  const slow = inline();
  const gate = deferred();
  const seen = [];
  const save = async state => { seen.push(state); if (seen.length === 1) await gate.promise; };
  const run = slow.start({ want: true, save });
  await tick();
  assert.deepEqual(seen, [true]);
  slow.start({ want: false, save });
  gate.resolve();
  await run;
  assert.deepEqual(seen, [true, false], 'the change made while the first request was out is sent after it');

  const back = inline();
  const hold = deferred();
  const sentBack = [];
  const saveBack = async state => { sentBack.push(state); await hold.promise; };
  const runBack = back.start({ want: true, save: saveBack });
  await tick();
  back.start({ want: false, save: saveBack });
  back.start({ want: true, save: saveBack });
  hold.resolve();
  await runBack;
  assert.deepEqual(sentBack, [true], 'returning to the state already sent sends no second request');
});

test('(a) a failure restores the confirmed state with the key already free, and shows the line under the description', async () => {
  const { w, restored, start } = inline();
  assert.equal(w.run("inlineBusy('k')"), false);
  const failing = async () => { throw Object.assign(new Error('Share needs a port.'), { people: true }); };
  const run = start({ save: failing });
  assert.equal(w.run("inlineBusy('k')"), true, 'busy while a run is active');
  await run;
  assert.deepEqual(restored, [[false, false]], 'restore got the confirmed state, and the key was free by then');
  const line = w.el('row').querySelector('.set-info .set-save-error');
  assert.equal(line.textContent, 'Share needs a port.');
  assert.equal(line.getAttribute('role'), 'alert');
  assert.equal(w.run("inlineBusy('k')"), false);
  await start();
  assert.equal(w.el('row').querySelector('.set-save-error'), null, 'the next success clears the line');
});

test('(a) a throwing after leaves done resolved, and two keys run independently', async () => {
  const { w, sent, start } = inline();
  await start({ after: async () => { throw new Error('boom'); } });
  assert.deepEqual(sent, [true]);

  const order = [];
  const aGate = deferred();
  const a = w.context.saveInline('a', { was: false, want: true, row: w.el('row'), restore() {}, save: async () => { order.push('a'); await aGate.promise; } });
  const b = w.context.saveInline('b', { was: false, want: true, row: w.el('row'), restore() {}, save: async () => { order.push('b'); } });
  await b;
  assert.deepEqual(order, ['a', 'b'], 'b finished while a was still out');
  assert.equal(w.run("inlineBusy('a')"), true);
  aGate.resolve();
  await a;
  assert.equal(w.run("inlineBusy('a')"), false);
});

test('(a) a switch that passes the opposite of what it wants sends even when the control was redrawn already on', async () => {
  const stale = inline();
  stale.w.el('sw').checked = true;
  await stale.start({ was: !true, want: true });
  assert.deepEqual(stale.sent, [true], 'was is the opposite of want, so a stale redraw cannot make it send nothing');
  const wrong = inline();
  await wrong.start({ was: true, want: true });
  assert.deepEqual(wrong.sent, [], 'the same state on both sides sends nothing, which is why a switch passes !want');
});

// ── (b) to (g): saving a card ───────────────────────────────────────────────

const TWO_CARDS = `
  <form data-section="a" id="card-a"><input id="a1" name="Area.One" value="one"><input id="a2" name="Area.Two" type="checkbox"></form>
  <form data-section="b" id="card-b"><input id="b1" name="Area.Three" value="three"></form>`;

test('(b) another card\'s unsaved edit survives a save', async () => {
  const w = world({ markup: TWO_CARDS });
  w.load();
  w.prepare();
  w.type(w.el('b1'), 'edited');
  w.context.updateDirty(w.el('card-b'));
  w.type(w.el('a1'), 'changed');
  const savedBefore = w.el('card-b').dataset.saved;
  assert.equal(await w.context.saveForm(w.el('card-a')), true);
  assert.deepEqual(w.posts, [{ Area: { One: 'changed', Two: false } }], 'only this card is sent');
  assert.equal(w.el('b1').value, 'edited', 'the other card keeps its text');
  assert.equal(w.el('card-b').classList.contains('unsaved'), true);
  assert.equal(w.el('card-b').dataset.saved, savedBefore, 'and its picture of "unchanged" is untouched');
  assert.equal(w.el('card-a').classList.contains('unsaved'), false);
});

const ROWS = `
  <form data-section="lb" id="lb">
    <input type="hidden" id="lb-json" name="ListenBrainz.Tokens" data-json="true" value="[]">
    <div id="lb-token-rows" data-json-rows><input id="row-1" value="a"></div>
  </form>`;

test('(c) a control added inside data-json-rows leaves a clean card clean, and Undo after it leaves it clean', () => {
  const w = world({ markup: ROWS });
  w.load();
  w.prepare();
  const form = w.el('lb');
  const added = w.doc.createElement('input');
  added.id = 'row-2';
  added.value = 'new';
  w.el('lb-token-rows').appendChild(added);
  w.el('row-1').value = 'edited row';
  w.context.updateDirty(form);
  assert.equal(form.classList.contains('unsaved'), false, 'rows drawn from the JSON field are not the card\'s edits');
  w.context.revertForm(form);
  assert.equal(form.classList.contains('unsaved'), false, 'Undo leaves it clean');
  assert.equal(w.el('row-1').value, 'edited row', 'and leaves the rows to their own redraw');
});

test('(d) an edit typed during the request stays unsaved', async () => {
  const w = world({ markup: TWO_CARDS });
  w.load();
  w.prepare();
  const gate = deferred();
  w.onPost = async () => { await gate.promise; return undefined; };
  const form = w.el('card-a');
  w.type(w.el('a1'), 'sent value');
  const run = w.context.saveForm(form);
  await tick();
  w.type(w.el('a1'), 'typed later');
  gate.resolve();
  assert.equal(await run, true);
  assert.equal(form.classList.contains('unsaved'), true, 'the late edit was never sent, so the card is not clean');
  assert.equal(w.el('a1').value, 'typed later');
  assert.deepEqual(w.posts, [{ Area: { One: 'sent value', Two: false } }]);
  w.type(w.el('a1'), 'sent value');
  w.context.updateDirty(form);
  assert.equal(form.classList.contains('unsaved'), false, 'typing back to what was sent reads as saved');
});

test('(d) saveForm answers true on success, false on a refusal and when it sent nothing, and two calls share one request', async () => {
  const w = world({ markup: `${TWO_CARDS}<form data-section="j" id="card-j"><input type="hidden" id="bad-json" name="Area.List" data-json="true" value="not json"></form>` });
  w.load();
  w.prepare();
  const form = w.el('card-a');
  const first = w.context.saveForm(form);
  const second = w.context.saveForm(form);
  assert.equal(first, second, 'the second call gets the first call\'s answer');
  assert.equal(await first, true);
  assert.equal(w.posts.length, 1, 'one request for two calls');
  assert.match(w.status(form), /^Saved at /);

  w.onPost = async () => ({ ok: false, status: 400, json: async () => ({ error: 'Port must be 1 to 65535.' }) });
  assert.equal(await w.context.saveForm(form), false);
  assert.equal(w.status(form), 'Port must be 1 to 65535.', 'a refusal shows the server\'s own words');
  assert.equal(form.querySelector('button[type="submit"]').disabled, false, 'Save is available again');

  const before = w.posts.length;
  assert.equal(await w.context.saveForm(w.el('card-j')), false, 'a JSON field that does not parse stops the save');
  assert.equal(w.posts.length, before, 'and sends nothing');
  assert.match(w.status(w.el('card-j')), /isn't valid JSON/);
  assert.equal(w.el('card-j')._saving, null, 'the card can be saved again after an exit');
});

test('(e) a cleared secret stays empty after the save, and a typed one shows the placeholder', async () => {
  const w = world({
    markup: '<form data-section="s" id="card"><input id="key" name="Area.Key" type="password" value="PLACEHOLDER"><input id="other" name="Area.Other" value="x"></form>',
    server: { Area: { Key: '' }, _meta: { SecretPlaceholder: 'PLACEHOLDER' } },
  });
  w.load();
  w.prepare();
  const form = w.el('card');
  w.type(w.el('key'), '');
  assert.equal(await w.context.saveForm(form), true);
  assert.equal(w.el('key').value, '', 'a cleared key does not come back as dots');
  assert.equal(form.classList.contains('unsaved'), false);

  w.server.Area.Key = 'PLACEHOLDER';
  w.type(w.el('key'), 'secret-text');
  assert.equal(await w.context.saveForm(form), true);
  assert.equal(w.el('key').value, 'PLACEHOLDER', 'a saved key shows only the placeholder');
  assert.equal(form.classList.contains('unsaved'), false);

  w.type(w.el('key'), 'second-text');
  const gate = deferred();
  w.onPost = async () => { await gate.promise; return undefined; };
  const run = w.context.saveForm(form);
  await tick();
  w.type(w.el('key'), 'typed during');
  gate.resolve();
  await run;
  assert.equal(w.el('key').value, 'typed during', 'a key changed since it was sent is left as typed');
  assert.equal(form.classList.contains('unsaved'), true);
});

function ctrlS(w) {
  const event = Object.assign(new Event('keydown', { bubbles: true, cancelable: true }), { key: 's', ctrlKey: true, metaKey: false, altKey: false });
  w.doc.dispatchEvent(event);
  return event;
}

test('(f) Ctrl+S on a card with a min or max error sends nothing, and on a valid card saves it', async () => {
  const w = world({ markup: '<form data-section="n" id="card"><input id="count" name="Area.Count" type="number" min="0" max="10" value="3"></form>' });
  w.load();
  w.prepare();
  const form = w.el('card');
  form.addEventListener('submit', event => { event.preventDefault(); w.context.saveForm(form); });
  w.type(w.el('count'), '-4');
  w.el('count').focus();
  const event = ctrlS(w);
  assert.equal(event.defaultPrevented, true, 'the browser\'s own save is never opened');
  await tick();
  assert.deepEqual(w.posts, [], 'the browser\'s min check stopped the submit before any handler ran');
  w.type(w.el('count'), '7');
  ctrlS(w);
  await tick();
  assert.deepEqual(w.posts, [{ Area: { Count: 7 } }]);
  assert.ok(source.includes("if (form && submit && !submit.disabled && !submit.closest('[hidden]')) form.requestSubmit(submit);"), 'Ctrl+S goes through requestSubmit');
});

test('(g) a hidden JSON field outside its rows container is still sent and kept, and the row controls inside are left out', async () => {
  const w = world({ markup: ROWS });
  w.load();
  w.prepare();
  const form = w.el('lb');
  const keys = w.context.entriesOf(form).map(entry => entry.key);
  assert.deepEqual(Array.from(keys), ['|ListenBrainz.Tokens'], 'the field is an entry; the row control is not');
  assert.equal(w.context.entriesOf(form)[0].inFingerprint, false, 'a hidden field is kept but never decides "unsaved"');
  w.el('row-1').value = 'token-1';
  w.el('lb-json').value = JSON.stringify([{ user: 'a', token: 'token-1' }]);
  assert.equal(await w.context.saveForm(form), true);
  assert.deepEqual(w.posts, [{ ListenBrainz: { Tokens: [{ user: 'a', token: 'token-1' }] } }]);
  assert.equal(form._snapshot.some(entry => entry.key === '|ListenBrainz.Tokens'), true, 'the saved picture keeps the field');
});

// ── (h) and (i): Undo on the page's own cards ───────────────────────────────

const RADIO_ROWS = `
  let radioDiscoveryStations = [];
  const radioPresets = {};
  const escapeHtml = text => esc(text);
  const crypto = { randomUUID: () => 'station-id' };
  const toast = () => {};
  ${source.slice(source.indexOf('function radioId() {'), source.indexOf("document.querySelectorAll('[data-radio-preset]')"))}
`;

test('(h) a pinned station typed as "Jazz, IDM" is saved, edited again and undone, and the card ends clean', async () => {
  const w = world({ doc: parseHtml(html), extra: RADIO_ROWS });
  w.load();
  const form = w.el('radio-discovery-form');
  w.context.ensureSaveBar(form);
  w.context.renderRadioDiscovery([{ Id: 'a1', Name: 'Jazz', Enabled: true, Tags: ['jazz'] }]);
  w.context.markClean(form);
  const tags = () => form.querySelector('[data-radio-field="Tags"]');
  w.type(tags(), 'Jazz, IDM');
  assert.equal(await w.context.saveForm(form), true);
  assert.deepEqual(w.posts.at(-1).LastFm.DiscoveryStations.map(station => station.Tags), [['jazz', 'idm']], 'the save sends the tidied tags');
  assert.equal(form.classList.contains('unsaved'), false, 'saved');
  w.type(tags(), 'Jazz, IDM, Funk');
  w.context.updateDirty(form);
  assert.equal(form.classList.contains('unsaved'), true);
  w.context.revertForm(form);
  assert.equal(tags().value, 'jazz, idm', 'the row is drawn again from the saved list');
  assert.equal(form.classList.contains('unsaved'), false, 'and the card ends clean, though the redraw tidied the text');
});

const SEGMENTS = source.slice(source.indexOf('function buildSegments() {'), source.indexOf('decoratePageHeaders();\nbuildHints();'));

test('(i) Undo of "when a song is missing" shows the saved mode\'s sections and moves the segment thumb', () => {
  const w = world({
    doc: parseHtml(html),
    extra: `${SEGMENTS}\n${['syncPlaybackSourceControl', 'updateStreamSettings'].map(functionSource).join('\n')}`,
  });
  w.context.requestAnimationFrame = () => 0;
  w.load();
  const form = w.el('f-playback-source').closest('form');
  const options = Array.from(w.el('f-playback-source').options).map(option => option.value);
  const youtube = 'YouTube';
  const other = options.find(value => value !== youtube);
  w.context.buildSegments();
  const seg = form.querySelector('.seg');
  const buttons = Array.from(seg.querySelectorAll('button'));
  buttons.forEach((button, index) => { button.offsetLeft = 4 + index * 100; button.offsetWidth = 96; });
  const thumb = seg.querySelector('.seg-thumb');
  const shown = () => Array.from(form.querySelectorAll('[data-stream-source]')).filter(row => !row.hidden).map(row => row.getAttribute('data-stream-source'));

  w.context.ensureSaveBar(form);
  w.context.syncPlaybackSourceControl();
  w.context.updateStreamSettings();
  w.context.syncSegments(false);
  w.context.markClean(form);
  assert.equal(w.el('f-playback-source').value, youtube);
  assert.deepEqual([...new Set(shown())], [youtube]);
  assert.equal(thumb.style.left, '4px');

  buttons.find(button => button.getAttribute('data-value') === other).click();
  w.el('f-wait-for-lossless-on-play').checked = true;
  w.context.updateStreamSettings();
  w.context.syncSegments(false);
  assert.deepEqual([...new Set(shown())], [other], 'the other mode\'s sections show while it is chosen');
  assert.equal(thumb.style.left, '104px');

  w.context.revertForm(form);
  assert.equal(w.el('f-playback-source').value, youtube, 'the choice is the saved one');
  assert.deepEqual([...new Set(shown())], [youtube], 'and so are the sections');
  assert.equal(thumb.style.left, '4px', 'the thumb moved back under the saved choice');
  assert.equal(form.classList.contains('unsaved'), false);
});

// ── (j), (k), (l) ───────────────────────────────────────────────────────────

test('(j) Undo finds a drawn-again control by its key only when the key is unique on both sides', () => {
  const w = world({
    markup: `<form data-section="x" id="card">
      <input id="u" name="Area.U" value="edited-u">
      <input id="d" name="Area.D" value="edited-d">
      <input id="m1" name="Area.M" value="edited-m1"><input id="m2" name="Area.M" value="edited-m2"></form>`,
  });
  w.load();
  const form = w.el('card');
  const gone = (name, value) => {
    const el = w.doc.createElement('input');
    el.setAttribute('name', name);
    return { key: `|${name}`, el, value, checked: false, inFingerprint: true };
  };
  form._snapshot = [gone('Area.U', 'saved-u'), gone('Area.D', 'saved-d-1'), gone('Area.D', 'saved-d-2'), gone('Area.M', 'saved-m')];
  w.context.revertForm(form);
  assert.equal(w.el('u').value, 'saved-u', 'unique in the snapshot and on the page: restored');
  assert.equal(w.el('d').value, 'edited-d', 'two saved entries share the key: nothing guesses');
  assert.equal(w.el('m1').value, 'edited-m1', 'two live controls share the key: nothing guesses');
  assert.equal(w.el('m2').value, 'edited-m2');
});

test('(k) savedMark clears and sets its text each time, and its styles keep the room and float on a phone', () => {
  const w = world({ markup: ROW });
  w.load();
  const row = w.el('row');
  w.context.savedMark(row);
  const mark = row.querySelector('.set-saved');
  assert.equal(mark.textContent, 'Saved');
  w.context.savedMark(row);
  assert.equal(row.querySelectorAll('.set-saved').length, 1, 'one mark per row');
  assert.equal(mark.textContent, 'Saved', 'the text is set again, never added to');
  assert.equal(w.held.size, 1, 'the first hide timer was cleared by the second show');
  w.runHeld();
  assert.equal(mark.classList.contains('is-shown'), false, 'it fades after its hold');
  w.context.savedMark(row, { error: Object.assign(new Error('Needs a port.'), { people: true }) });
  assert.equal(row.querySelector('.set-save-error').textContent, 'Needs a port.');
  assert.equal(row.querySelector('.set-saved').classList.contains('is-shown'), false);
  w.context.savedMark(row);
  assert.equal(row.querySelector('.set-save-error'), null);

  const bare = world({ markup: '<div id="plain"><span>Name</span><button type="button" id="go">Go</button></div>' });
  bare.load();
  bare.context.savedMark(bare.el('plain'), { error: new Error('x') });
  assert.equal(bare.el('plain').querySelector('.set-save-error').textContent, 'Not saved. Try again in a moment.', 'an error with no server words says the fallback');
  assert.equal(bare.el('plain').lastElementChild.localName, 'div', 'a row with no description column takes the line at its end');
  bare.context.savedMark(bare.el('plain'));
  assert.equal(bare.el('plain').querySelector('.set-saved').nextElementSibling.id, 'go', 'the tick sits before the control');

  const rule = (text, selector) => new RegExp(`${selector.replace(/[.]/g, '\\.')}\\s*\\{([^}]*)\\}`).exec(text)?.[1] ?? '';
  const base = rule(css, '.set-saved');
  assert.match(base, /visibility:\s*hidden/);
  assert.match(base, /min-width:\s*5\.5em/);
  const phone = [...css.matchAll(/@media \(max-width: 760px\) \{([\s\S]*?)\n\}/g)].map(match => match[1]).find(text => text.includes('.set-saved')) ?? '';
  assert.match(rule(phone, '.set-saved'), /position:\s*absolute/);
  assert.match(css, /@media \(prefers-reduced-motion: reduce\) \{\s*\.set-saved, \.set-saved\.is-shown \{ transition: none; \}/);
});

test('(l) rebaseSaved makes one control count as saved and leaves every other edit alone', () => {
  const w = world({ markup: '<form data-section="x" id="card"><input id="one" name="Area.One" value="a"><div id="holder"><input id="two" name="Area.Two" value="b"></div></form>' });
  w.load();
  w.prepare();
  const form = w.el('card');
  w.type(w.el('one'), 'a2');
  w.context.updateDirty(form);
  assert.equal(form.classList.contains('unsaved'), true);
  w.context.rebaseSaved(form, w.el('one'));
  assert.equal(form.classList.contains('unsaved'), false, 'a clean card with only that edit is clean again');

  w.type(w.el('one'), 'a3');
  w.type(w.el('two'), 'b2');
  w.context.rebaseSaved(form, w.el('one'));
  assert.equal(form.classList.contains('unsaved'), true, 'the other edit is still unsaved');
  w.context.revertForm(form);
  assert.equal(w.el('one').value, 'a3', 'Undo restores the rebased value');
  assert.equal(w.el('two').value, 'b', 'and puts the other one back');
  assert.equal(form.classList.contains('unsaved'), false);

  w.type(w.el('two'), 'b3');
  const drawn = w.doc.createElement('input');
  drawn.id = 'two';
  drawn.setAttribute('name', 'Area.Two');
  drawn.value = 'b3';
  w.el('holder').replaceChildren(drawn);
  w.context.rebaseSaved(form, w.el('one'));
  assert.equal(form.classList.contains('unsaved'), true, 'a row drawn again (new element, same key) keeps its unsaved edit');
  w.context.rebaseSaved(form, w.el('two'));
  assert.equal(form.classList.contains('unsaved'), false, 'and rebasing it by its key counts it as saved');
});

test('the submit handler saves through saveForm, and the old error words are gone', () => {
  assert.match(source, /form\.addEventListener\('submit', event => \{\s*event\.preventDefault\(\);\s*saveForm\(form\);\s*\}\);/);
  assert.equal(source.includes('saveStatus(form, `Not saved: ${err.message}`'), false, 'a card\'s own error words come from failureWords');
  assert.match(source, /(?:renderSetupChecklist|refreshStatus)\(\);\s*if \(form\.id === 'trusted-proxies-form'\) renderTrustedProxies\(\);/);
  assert.equal(functionSource('updateDirty').includes('statusText'), false, 'the local in updateDirty is not named like an error field');
});

test('a non-OK GET /api/admin/settings after save keeps prior currentSettings and reports reload notice', async () => {
  const w = world({
    markup: '<form data-section="area" id="card"><input id="one" name="Area.One" value="a"></form>',
    server: { _meta: { SecretPlaceholder: '***' }, Area: { One: 'a' } },
  });
  const baseApi = w.context.api;
  w.context.api = async (url, options = {}) => {
    if (!options.method && url === '/api/admin/settings') {
      return { ok: false, status: 503, json: async () => ({ error: 'Temp unavailable' }), text: async () => '{"error":"Temp unavailable"}', headers: { get: () => 'application/json' } };
    }
    return baseApi(url, options);
  };
  w.load();
  w.context.currentSettings = { _meta: { SecretPlaceholder: '***' }, Area: { One: 'a' } };
  w.prepare();
  const form = w.el('card');
  w.type(w.el('one'), 'b');
  const saved = await w.context.saveFormRun(form);
  assert.equal(saved, true);
  assert.equal(w.context.currentSettings.Area.One, 'a');
  assert.equal(w.context.currentSettings._meta.SecretPlaceholder, '***');
  assert.equal(w.status(form), 'Saved. Reload the page to see the current values.');
});
