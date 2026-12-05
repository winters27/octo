// Reads the Library actions page of index.html into a small DOM and runs admin.js's dependents
// block on it: the Checks view's sections wait on the switches they need, their buttons are held
// with them, and the two checks' own holds go through holdControl. Also: every LibraryActions
// setting is on the page once, the moved ones where they now belong.
//
//   node --test octo/wwwroot/admin/tests/depends_markup.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { parseHtml } from './lib/mini_dom.mjs';
import { atLeast } from './lib/source_text.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function between(text, from, to, what) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${what} is there`);
  return text.slice(start, end);
}

const PANE = between(html, '<section data-pane="libraryactions">', '</section>', 'the Library actions pane');
const ERRORS = between(source, '// ── Errors', '// ── end Errors', 'the Errors block');
const DEPENDS = between(source, '// ── Dependents', '// ── end Dependents', 'the Dependents block');
const SWEEP_LOAD = between(source, 'const reviewSweepStates = {', "// The re-check of Octo's downloads", 'loadReviewSweep');
const SWEEP_POST = between(source, 'async function reviewSweepPost(', "document.getElementById('review-sweep-toggle')", 'reviewSweepPost');
const YT_LOAD = between(source, 'const youtubeCheckStates = {', 'async function youtubeCheckPost(', 'loadYoutubeCheck');
const YT_POST = between(source, 'async function youtubeCheckPost(', "document.getElementById('youtube-check-start')", 'youtubeCheckPost');
const SCAN = between(source, "document.getElementById('duplicates-scan')?.addEventListener", '// ---- Review: the library check (#72) ----', 'the Scan now handler');

const ENABLE = 'f-library-actions-enabled';
const REVIEW = 'f-review-enabled';

function respond(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
    clone() { return respond(status, body); },
  };
}

function world() {
  const doc = parseHtml(`<body>${PANE}</section></body>`);
  const context = { document: doc, console: { warn() {} }, syncSegments: () => {}, showRecheck: () => {} };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  vm.runInContext(DEPENDS, context);
  const el = id => doc.getElementById(id);
  const section = title => [...doc.querySelectorAll('.set-section')].find(box => box.querySelector('.set-title')?.textContent === title);
  return { doc, context, el, section, sync: () => context.syncDependents() };
}

test('Review, Library checks and Duplicates wait on the switches the table names, with their links', () => {
  const { el, section } = world();
  const checks = el('view-libraryactions-checks');
  const first = [ENABLE, '#libraryactions/library-actions-enable', null, 'Turn on library actions first'];
  const expected = {
    Review: [ENABLE, [first]],
    'Library checks': [`${ENABLE} ${REVIEW}`, [first, [REVIEW, '#libraryactions/checks', REVIEW, 'Turn on the Review playlist above first']]],
    Duplicates: [ENABLE, [first]],
  };
  for (const [title, [parents, links]] of Object.entries(expected)) {
    const box = section(title);
    assert.ok(box && checks.contains(box), `${title} is in the Checks view`);
    assert.equal(box.getAttribute('data-depends-on'), parents, title);
    const held = [...box.querySelectorAll('[data-held-only]')];
    assert.deepEqual(held.map(a => [a.getAttribute('data-held-for'), a.getAttribute('href'), a.getAttribute('data-focus-to'), a.textContent]), links, title);
    held.forEach(a => {
      assert.equal(a.localName, 'a');
      assert.ok(a.classList.contains('link-button'));
      assert.ok(a.closest('.set-head'), `${title}: the link sits in the heading`);
      assert.equal(a.hidden, true, `${title}: hidden until the first sync`);
    });
  }
  assert.equal(el(ENABLE).getAttribute('name'), 'LibraryActions.Enabled');
  assert.equal(el(REVIEW).getAttribute('name'), 'LibraryActions.ReviewEnabled');
  assert.equal(PANE.includes('Needs library actions on.'), false);
});

test('At most a day sits in Automatic replacing and waits on either replacing switch', () => {
  const w = world();
  const perDay = w.doc.querySelector('[name="LibraryActions.ReviewSweepAutoReplacePerDay"]');
  const row = perDay.closest('.set-row');
  assert.ok(row.classList.contains('sub'));
  assert.equal(row.getAttribute('data-depends-any'), 'f-review-auto-replace f-review-auto-replace-yt');
  assert.equal(row.closest('details.set-more').querySelector('summary').textContent, 'Automatic replacing');
  assert.equal(w.el('f-review-auto-replace').getAttribute('name'), 'LibraryActions.ReviewSweepAutoReplace');
  assert.equal(w.el('f-review-auto-replace-yt').getAttribute('name'), 'LibraryActions.ReviewSweepAutoReplacePreview');

  w.el(ENABLE).checked = true;
  w.sync();
  assert.equal(perDay.disabled, true, 'held while both replacing switches are off');
  w.el('f-review-auto-replace-yt').checked = true;
  w.sync();
  assert.equal(perDay.disabled, false);
});

test('the Library checks and Duplicates buttons are held with their section', () => {
  const { el, section } = world();
  const owned = {
    'Library checks': ['review-sweep-toggle', 'review-sweep-reset', 'review-sweep-recheck', 'youtube-check-pause', 'youtube-check-start'],
    Duplicates: ['duplicates-scan'],
  };
  for (const [title, ids] of Object.entries(owned)) {
    for (const id of ids) {
      assert.ok(el(id).hasAttribute('data-held-too'), id);
      assert.ok(section(title).contains(el(id)), `${id} is in ${title}`);
    }
  }
});

test('the link that shows names the switch that is off, and the buttons follow the holds', () => {
  const w = world();
  const checks = w.section('Library checks');
  const links = () => [...checks.querySelectorAll('[data-held-only]')].map(a => a.hidden);
  const reviewLink = w.section('Review').querySelector('[data-held-only]');
  const dupLink = w.section('Duplicates').querySelector('[data-held-only]');

  w.sync();
  assert.deepEqual(links(), [false, true], 'library actions off: only the first link');
  assert.equal(checks.getAttribute('data-held-by'), ENABLE);
  assert.equal(reviewLink.hidden, false);
  assert.equal(dupLink.hidden, false);
  assert.equal(w.el('review-sweep-reset').disabled, true);
  assert.equal(w.el('duplicates-scan').disabled, true);

  w.el(ENABLE).checked = true;
  w.sync();
  assert.deepEqual(links(), [true, false], 'library actions on, Review off: only the Review link');
  assert.equal(checks.getAttribute('data-held-by'), REVIEW);
  assert.equal(reviewLink.hidden, true);
  assert.equal(dupLink.hidden, true);
  assert.equal(w.el('review-sweep-reset').disabled, true);
  assert.equal(w.el('duplicates-scan').disabled, false);

  w.el(REVIEW).checked = true;
  w.sync();
  assert.deepEqual(links(), [true, true]);
  assert.equal(checks.hasAttribute('data-held-by'), false);
  assert.equal(w.el('review-sweep-reset').disabled, false);
  assert.equal(w.el('review-sweep-recheck').disabled, false);

  w.el(ENABLE).checked = false;
  w.sync();
  assert.deepEqual(links(), [false, true], 'Review on but library actions off: the first link again');
  assert.equal(checks.getAttribute('data-held-by'), ENABLE);
});

test('Pause and Check wait for a rate through holdControl, which a section release does not free', async () => {
  const w = world();
  vm.runInContext(SWEEP_LOAD, w.context);
  vm.runInContext(YT_LOAD, w.context);
  let sweep = { state: 'Off', total: 0, found: 0, open: 0, replaced: 0, perHour: 0, paused: false };
  let youtube = { running: false, perHour: 0 };
  w.context.api = async path => respond(200, path.includes('review-sweep') ? sweep : youtube);
  w.el(ENABLE).checked = true;
  w.el(REVIEW).checked = true;
  w.sync();
  await w.context.loadReviewSweep();
  await w.context.loadYoutubeCheck();
  const toggle = w.el('review-sweep-toggle');
  const start = w.el('youtube-check-start');
  for (const button of [toggle, start]) {
    assert.equal(button.disabled, true, button.id);
    assert.equal(button.getAttribute('data-held-note'), 'Set songs an hour above first.');
    assert.equal(button.closest('.set-row').querySelector('.set-held-note').textContent, 'Set songs an hour above first.');
  }
  w.sync();
  assert.equal(toggle.disabled, true, 'a section release leaves it held');

  sweep = { ...sweep, perHour: 6 };
  youtube = { ...youtube, perHour: 6 };
  await w.context.loadReviewSweep();
  await w.context.loadYoutubeCheck();
  for (const button of [toggle, start]) {
    assert.equal(button.disabled, false, button.id);
    assert.equal(button.closest('.set-row').querySelector('.set-held-note'), null);
  }

  w.el(ENABLE).checked = false;
  w.sync();
  assert.equal(toggle.disabled, true, 'the section holds it again');

  w.context.api = async () => respond(500, {});
  await w.context.loadReviewSweep();
  await w.context.loadYoutubeCheck();
  assert.equal(w.el('review-sweep-status').textContent, 'Octo could not read the library check. Try again.');
  assert.equal(w.el('youtube-check-status').textContent, 'Octo could not read the YouTube check. Try again.');

  assert.doesNotMatch(SWEEP_LOAD, /\.disabled\s*=(?!=)/);
  assert.doesNotMatch(YT_LOAD, /\.disabled\s*=(?!=)/);
});

test('a refused check button shows the server words, and is held again after the press', async () => {
  const helpers = [
    [SWEEP_POST, 'reviewSweepPost', 'Octo could not change the library check. Try again.', 'Turn on library actions and Review, and save, first.'],
    [YT_POST, 'youtubeCheckPost', 'Octo could not change the YouTube check. Try again.', 'Turn on library actions and Review, set how many songs an hour to check, and save, first.'],
  ];
  for (const [code, name, fallback, refusal] of helpers) {
    const log = [];
    const button = { disabled: false };
    const context = {
      console: { warn() {} },
      noteOrToast: (anchor, text, kind) => log.push(['note', text, kind ?? 'ok']),
      loadReviewSweep: async () => { log.push(['load', button.disabled]); },
      loadYoutubeCheck: async () => { log.push(['load', button.disabled]); },
      syncDependents: () => log.push(['sync', button.disabled]),
    };
    vm.createContext(context);
    vm.runInContext(ERRORS, context);
    vm.runInContext(code, context);
    const answers = [respond(409, { error: refusal }), respond(500, { error: 'HTTP 500' }), respond(200, {})];
    context.api = async () => {
      log.push(['busy', button.disabled]);
      return answers.shift();
    };
    for (const words of [[refusal, 'error'], [fallback, 'error'], ['Paused.', 'ok']]) {
      log.length = 0;
      await context[name](button, '/api/admin/x', 'Paused.');
      assert.deepEqual(log, [['busy', true], ['note', ...words], ['load', false], ['sync', false]], name);
    }
  }
});

test('Scan now shows the server words or its own, and is held again after the press', async () => {
  const handlers = {};
  const log = [];
  const context = {
    console: { warn() {} },
    document: { getElementById: id => ({ addEventListener: (type, fn) => { handlers[`${id} ${type}`] = fn; } }) },
    noteOrToast: (anchor, text, kind) => log.push(['note', text, kind ?? 'ok']),
    syncDependents: () => log.push(['sync', button.disabled]),
  };
  const button = { disabled: false };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  vm.runInContext(SCAN, context);
  const answers = [
    respond(409, { error: 'Turn on library actions and the Duplicates playlist, and save, first.' }),
    respond(500, { error: 'HTTP 500' }),
    respond(200, {}),
  ];
  context.api = async () => answers.shift();
  const expected = [
    ['Turn on library actions and the Duplicates playlist, and save, first.', 'error'],
    ['Octo could not start the scan. Try again.', 'error'],
    ['Scanning now. What it finds shows under Questions, in Trash and history.', 'ok'],
  ];
  for (const words of expected) {
    log.length = 0;
    await handlers['duplicates-scan click']({ currentTarget: button });
    assert.deepEqual(log, [['note', ...words], ['sync', false]]);
  }
});

test('every LibraryActions setting is on the page once, the moved ones where they now belong', () => {
  const names = [...html.matchAll(/name="(LibraryActions\.[A-Za-z]+)"/g)].map(found => found[1]);
  atLeast('LibraryActions settings in index.html', names, 25);
  const counts = new Map();
  names.forEach(name => counts.set(name, (counts.get(name) ?? 0) + 1));
  assert.deepEqual([...counts].filter(([, count]) => count !== 1), []);

  const { doc, el } = world();
  const home = {
    '#library-actions-form': ['Enabled', 'DryRun', 'AllowedUsers', 'PlaylistsEnabled', 'RatingsEnabled', 'RatingsScope', 'PlaylistPrefix'],
    '#library-actions-list-form': ['Actions'],
    'form[data-section="library-actions-review"]': ['ReviewEnabled', 'ReviewSweepAutoReplace', 'ReviewSweepAutoReplacePreview', 'ReviewSweepAutoReplacePerDay', 'ReviewPlaylistName', 'NoticePrefix', 'NoticeMaxTracks'],
    'form[data-section="library-actions-checks"]': ['ReviewSweepPerHour', 'ReviewSweepOctoDownloads', 'YoutubeCheckPerHour'],
    'form[data-section="library-actions-duplicates"]': ['DuplicatesEnabled', 'DuplicatesPlaylistName', 'DuplicatesScanHours'],
    'form[data-section="library-actions-quarantine"]': ['QuarantineDirectory', 'QuarantineRetentionDays', 'KeepReplacedOriginals', 'PollIntervalSeconds', 'MaxActionsPerCycle'],
  };
  for (const [form, fields] of Object.entries(home)) {
    for (const field of fields) {
      const input = doc.querySelector(`[name="LibraryActions.${field}"]`);
      assert.ok(input?.closest(form), `${field} is in ${form}`);
    }
  }
  const view = selector => doc.querySelector(selector).closest('.page-view').getAttribute('data-view');
  assert.equal(view('#library-actions-form'), 'setup');
  assert.equal(view('#library-actions-list-form'), 'setup');
  assert.equal(view('form[data-section="library-actions-checks"]'), 'checks');
  assert.equal(view('form[data-section="library-actions-quarantine"]'), 'history');
  assert.equal(el('view-libraryactions-history').contains(el('library-actions-trash-note')), true);

  const poll = doc.querySelector('[name="LibraryActions.PollIntervalSeconds"]');
  assert.equal(poll.closest('details.set-more').querySelector('summary').textContent, 'More settings');
  assert.equal(poll.getAttribute('data-restart'), 'true');
  assert.equal(poll.getAttribute('data-restart-label'), 'Library actions check interval');
  assert.ok(doc.querySelector('[name="LibraryActions.MaxActionsPerCycle"]').closest('details.set-more'));
});
