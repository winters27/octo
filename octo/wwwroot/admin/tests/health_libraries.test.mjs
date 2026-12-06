// Tests Library health's library selector, HTTP 400 fallback, out-of-order fencing,
// empty-shared hint, and lookup run scope gating in admin.js.
//
//   node --test octo/wwwroot/admin/tests/health_libraries.test.mjs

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
const SCOPE_AND_LOAD = between('function renderHealthScopeBar(report) {', '// The check picked from the menu, or the first with findings once it has none left.');
const FOLLOW = between('function followHealthRun(run, undoCount) {', 'async function pollHealthRun() {');
const OPEN_PREVIEW = between('async function openHealthPreview(check, request) {', 'function healthPreviewButtons(');

function makeElement() {
  const children = [];
  return {
    hidden: true,
    innerHTML: '',
    textContent: '',
    disabled: false,
    value: '',
    children,
    appendChild(child) { children.push(child); },
    scrollIntoView() {},
  };
}

function makeHarness(initialScope = 'shared') {
  const els = {
    'health-body': makeElement(),
    'health-overview': makeElement(),
    'health-gate': makeElement(),
    'health-refresh': makeElement(),
    'health-scope-bar': makeElement(),
    'health-library-select': makeElement(),
    'health-tag-check-scope-note': makeElement(),
    'health-result': makeElement(),
    'health-run-wrap': makeElement(),
    'health-run': makeElement(),
  };
  const store = new Map([['octo.health.scope', initialScope]]);
  const calls = [];
  const scrolled = [];
  const lookupRenders = [];
  let responder = async () => ({ ok: true, status: 200, data: { scope: 'shared', libraries: [], overview: 'Ok', clean: true, allClear: 'All clear.', checks: [], can: {} } });

  const context = {
    console,
    HEALTH_SCOPE_KEY: 'octo.health.scope',
    HEALTH_CLOSED_LOOKUP_KEY: 'octo.health.closedLookup',
    healthScope: initialScope,
    healthLoadSeq: 0,
    healthScopeSeq: 0,
    healthReport: null,
    healthPendingSpot: null,
    healthLoading: false,
    healthPreviews: {},
    healthShown: {},
    healthTimer: null,
    healthHandledRun: null,
    healthHandledRunKind: null,
    versionPicked: new Set(),
    document: {
      getElementById: id => els[id] ?? null,
      createElement: tag => ({ tag, value: '', textContent: '' }),
    },
    window: { matchMedia: () => ({ matches: true }) },
    ambientStoreGet: k => store.get(k) ?? null,
    ambientStoreSet: (k, v) => store.set(k, v),
    esc: text => String(text ?? ''),
    relTime: () => 'now',
    stateBlock: (kind, text) => `[${kind}] ${text}`,
    healthPreviewHolder: check => els[`health-preview-${check}`] ?? null,
    healthKeepRated: () => false,
    setHealthPreviewOpen: () => {},
    renderHealthPreview: () => {},
    renderHealthRun: () => {},
    healthPaneOpen: () => false,
    loadTrash: () => {},
    showHealthResult: () => {},
    clearTimeout: () => {},
    setTimeout: () => 0,
    requestAnimationFrame: fn => fn(),
    showSpot: spot => scrolled.push(spot),
    renderHealthLookups: run => {
      if ((run.scope || 'shared') !== (context.healthScope || 'shared')) return false;
      lookupRenders.push(run.id);
      return true;
    },
    healthCall: async (path, body) => {
      calls.push({ path, body });
      return responder(path, body);
    },
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  vm.runInContext(SCOPE_AND_LOAD, context);
  vm.runInContext(FOLLOW, context);
  vm.runInContext(OPEN_PREVIEW, context);
  return {
    context,
    els,
    store,
    calls,
    scrolled,
    lookupRenders,
    setResponder: fn => { responder = fn; },
  };
}

test('hides library picker for single library and shows it with song counts when Family has personal libraries', async () => {
  const h = makeHarness();
  h.setResponder(async () => ({
    ok: true,
    status: 200,
    data: { scope: 'shared', libraries: [], overview: 'Single.', checked: 10, clean: true, allClear: 'All clear.', checks: [], can: {} },
  }));
  await h.context.loadHealth();
  assert.equal(h.els['health-scope-bar'].hidden, true);
  assert.equal(h.els['health-tag-check-scope-note'].hidden, true);

  h.setResponder(async () => ({
    ok: true,
    status: 200,
    data: {
      scope: 'shared',
      libraries: [
        { id: 'shared', label: 'Shared library', songs: 0 },
        { id: 'member:alice', label: "alice's library", songs: 42 },
      ],
      overview: 'Shared.',
      checked: 0,
      clean: true,
      allClear: 'All clear.',
      checks: [],
      can: {},
    },
  }));
  await h.context.loadHealth();
  assert.equal(h.els['health-scope-bar'].hidden, false);
  assert.equal(h.els['health-library-select'].children.length, 2);
  assert.equal(h.els['health-library-select'].children[1].value, 'member:alice');
  assert.equal(h.els['health-library-select'].children[1].textContent, "alice's library (42 songs)");
  assert.match(h.els['health-body'].innerHTML, /Choose another library above/);
});

test('auto-resets stale persisted member scope on HTTP 400 while preserving healthPendingSpot', async () => {
  const h = makeHarness('member:removed');
  h.context.healthPendingSpot = 'recently-removed';
  h.setResponder(async path => {
    if (path.includes('scope=member%3Aremoved')) {
      return { ok: false, status: 400, data: { error: 'Unknown library.' } };
    }
    return {
      ok: true,
      status: 200,
      data: { scope: 'shared', libraries: [], overview: 'Shared.', checked: 5, clean: true, allClear: 'All clear.', checks: [], can: {} },
    };
  });
  await h.context.loadHealth();
  assert.equal(h.calls.length, 2);
  assert.equal(h.calls[0].path, '/api/admin/health?scope=member%3Aremoved');
  assert.equal(h.calls[1].path, '/api/admin/health');
  assert.equal(h.context.healthScope, 'shared');
  assert.equal(h.store.get('octo.health.scope'), 'shared');
  assert.deepEqual(h.scrolled, ['recently-removed']);
});

test('switching scope clears previews, fences stale preview responses, and toggles tag-check note', async () => {
  const h = makeHarness('shared');
  const holder = makeElement();
  h.els['health-preview-duplicates'] = holder;
  h.context.healthPreviews.duplicates = { request: {}, data: { title: 'Old' } };
  h.context.versionPicked.add('v1');

  let resolvePreview;
  h.setResponder(async (path, body) => {
    if (path === '/api/admin/health/preview') {
      return new Promise(resolve => { resolvePreview = () => resolve({ ok: true, status: 200, data: { title: 'Stale', scope: body.scope } }); });
    }
    return {
      ok: true,
      status: 200,
      data: {
        scope: 'member:alice',
        libraries: [
          { id: 'shared', label: 'Shared library', songs: 10 },
          { id: 'member:alice', label: "alice's library", songs: 5 },
        ],
        overview: 'Alice.',
        checked: 5,
        clean: true,
        allClear: 'All clear.',
        checks: [],
        can: {},
      },
    };
  });

  const pendingPreview = h.context.openHealthPreview('duplicates', { keys: ['dup|1'] });
  h.context.selectHealthScope('member:alice');
  await new Promise(r => setImmediate(r));
  resolvePreview();
  await pendingPreview;

  assert.equal(h.context.healthPreviews.duplicates, undefined, 'stale preview discarded after scope switch');
  assert.equal(h.context.versionPicked.size, 0);
  assert.equal(h.els['health-tag-check-scope-note'].hidden, false);
  assert.equal(h.calls[0].body.scope, 'shared');
});

test('followHealthRun does not swallow a lookup run from another scope until switching to it', () => {
  const h = makeHarness('shared');
  const run = { id: 'run-1', kind: 'lookup', scope: 'member:alice', state: 'done', lookups: [] };
  h.context.followHealthRun(run, 0);
  assert.deepEqual(h.lookupRenders, []);
  assert.equal(h.context.healthHandledRun, null);

  h.context.healthScope = 'member:alice';
  h.context.followHealthRun(run, 0);
  assert.deepEqual(h.lookupRenders, ['run-1']);
  assert.equal(h.context.healthHandledRun, 'run-1');
});
