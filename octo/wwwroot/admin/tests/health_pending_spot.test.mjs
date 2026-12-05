// Runs admin.js's loadHealth and renderHealth with a spot asked for before the report is read, the
// way followHash and openTab both leave it through showSpot (CONTRACTS 3.8).
//
//   node --test octo/wwwroot/admin/tests/health_pending_spot.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js, before ${to}`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors', '// ── end Errors');
const LOAD = between('async function loadHealth({ fresh = false } = {}) {', '// The check picked from the menu, or the first with findings once it has none left.');
const FOLDS = between('// ── Folds', '// ── end Folds');
const TABS = between('// ── Tabs', '// ── end Tabs');

// One function of a marker block: from its declaration to the next top-level declaration.
function fnText(block, name) {
  const start = block.indexOf(`function ${name}(`);
  assert.ok(start >= 0, `${name} is in its block`);
  const rest = block.slice(start + 1);
  const next = rest.search(/\n(async function|function|const|let) /);
  return next > 0 ? rest.slice(0, next) : rest;
}

const element = () => ({ hidden: true, innerHTML: '', textContent: '', disabled: false });
const clean = { ok: true, status: 200, data: { overview: 'Your library.', clean: true, allClear: 'All clear.', checks: [], can: {} } };

function healthPage() {
  const els = { 'health-body': element(), 'health-overview': element(), 'health-gate': element(), 'health-refresh': element() };
  const frames = [];
  const scrolled = [];
  let answer = null;
  const context = {
    console,
    document: { getElementById: id => els[id] ?? null },
    healthReport: null,
    healthPendingSpot: null,
    healthLoading: false,
    esc: text => String(text ?? ''),
    relTime: () => 'now',
    stateBlock: (kind, text) => `[${kind}] ${text}`,
    followHealthRun: () => {},
    requestAnimationFrame: fn => frames.push(fn),
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  context.healthCall = async () => answer;
  // CONTRACTS 3.8, X's half: a spot inside the health pane asked for before the report is read
  // is kept in healthPendingSpot.
  context.showSpot = spot => {
    scrolled.push(spot);
    if (context.healthReport === null) context.healthPendingSpot = spot;
  };
  vm.runInContext(LOAD, context);
  return {
    context, els, scrolled,
    answer: next => { answer = next; },
    flush: () => { while (frames.length) frames.shift()(); },
  };
}

test('a spot asked for before the report scrolls again after the first render, and only once', async () => {
  const page = healthPage();
  page.context.showSpot('recently-removed');
  assert.equal(page.context.healthPendingSpot, 'recently-removed');

  page.answer(clean);
  await page.context.loadHealth();
  page.flush();
  assert.deepEqual([...page.scrolled], ['recently-removed', 'recently-removed']);
  assert.equal(page.context.healthPendingSpot, null);

  page.context.renderHealth();
  page.flush();
  await page.context.loadHealth();
  page.flush();
  assert.equal(page.scrolled.length, 2, 'later renders do not scroll');
});

test('a report that cannot be read clears the waiting spot, so a later render does not jump', async () => {
  const page = healthPage();
  page.context.showSpot('tag-check');
  page.answer({ ok: false, status: 500, data: {} });
  await page.context.loadHealth();
  assert.equal(page.context.healthPendingSpot, null);
  assert.equal(page.els['health-body'].innerHTML, "[error] Couldn't load Library health. Try Refresh.");

  page.answer({ ok: false, status: 403, data: { error: 'Only a Navidrome admin can read Library health.' } });
  await page.context.loadHealth();
  assert.equal(page.els['health-body'].innerHTML, '[error] Only a Navidrome admin can read Library health.');

  page.answer(clean);
  await page.context.loadHealth();
  page.flush();
  assert.deepEqual([...page.scrolled], ['tag-check']);
});

test("X's showSpot keeps a Library health spot, and followHash and openTab both reach showSpot", () => {
  assert.match(fnText(FOLDS, 'showSpot'), /healthPendingSpot\s*=/);
  assert.ok(fnText(TABS, 'followHash').includes('showSpot('));
  assert.ok(fnText(TABS, 'openTab').includes('showSpot('));
});
