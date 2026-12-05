// Old links to the removed Setting sources page, run against the Tabs block of admin.js and the
// real index.html: `sources` is a TAB_MOVES entry that lands on the Settings file's Values in use
// view at #raw/values, and nothing names the old pane.
//
//   node --test octo/wwwroot/admin/tests/alias_sources.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

// The Tabs block, with TAB_MOVES and paneRoutes put in front when they sit outside it.
const tabs = between('// ── Tabs\n', '// ── end Tabs\n');
const parts = [tabs];
if (!tabs.includes('const TAB_MOVES = {')) parts.unshift(`${between('const TAB_MOVES = {', '\n};\n')}\n};\n`);
if (!tabs.includes('const paneRoutes = {')) parts.unshift(`${between('const paneRoutes = {', '\n};\n')}\n};\n`);
const script = `${parts.join('\n')}
this.TAB_MOVES = TAB_MOVES; this.paneRoutes = paneRoutes;
this.resolveTab = resolveTab; this.openTab = openTab; this.followHash = followHash;`;

// The panes of index.html, and each data-spot with the pane it sits in.
const PANES = new Set([...html.matchAll(/<section data-pane="([^"]+)"/g)].map(m => m[1]));
const SPOTS = new Map();
for (const m of html.matchAll(/data-spot="([^"]+)"/g)) {
  const owner = [...html.slice(0, m.index).matchAll(/<section data-pane="([^"]+)"/g)].pop()?.[1];
  SPOTS.set(m[1], owner);
}

// A fake page that answers the queries resolveTab, openTab and followHash make by attribute: a
// pane's section, and a spot whose closest section is the pane it sits in. A name this world lacks
// fails the test with a ReferenceError naming it.
function world(hash = '') {
  const calls = { push: [], replace: [], activate: [], spot: [], route: [] };
  const location = { hash };
  const section = pane => ({
    dataset: { pane },
    classList: { contains: () => false },
    querySelector: () => null,
    querySelectorAll: () => [],
  });
  const find = selector => {
    const pane = /data-pane="([^"]+)"/.exec(selector)?.[1];
    if (pane) return PANES.has(pane) ? section(pane) : null;
    const spot = /data-spot="([^"]+)"/.exec(selector)?.[1];
    if (spot && SPOTS.has(spot)) return { dataset: { spot }, closest: () => section(SPOTS.get(spot)) };
    return null;
  };
  const context = {
    console,
    location,
    history: {
      pushState: (state, title, url) => { calls.push.push(url); location.hash = url; },
      replaceState: (state, title, url) => { calls.replace.push(url); location.hash = url; },
    },
    document: { querySelector: find, querySelectorAll: () => [], getElementById: () => null, addEventListener() {} },
    window: { addEventListener() {}, matchMedia: () => ({ matches: false }) },
    CSS: { escape: text => text },
    navItems: [],
    panes: [],
    activateTab: name => calls.activate.push(name),
    showSpot: spot => calls.spot.push(spot),
    routeCrashes: () => true,
    pageViews: { route: (pane, spot) => calls.route.push(`${pane}/${spot}`), paneOpened() {} },
  };
  vm.createContext(context);
  vm.runInContext(script, context);
  return { context, calls, location };
}

test('the page holds no Setting sources pane or sidebar item, and the Settings file has a Values in use view', () => {
  assert.equal(PANES.has('sources'), false);
  assert.doesNotMatch(html, /data-tab="sources"/);
  assert.doesNotMatch(html, /Setting sources/);
  assert.match(html, /<div class="page-view" role="tabpanel" id="view-raw-values" aria-labelledby="view-tab-raw-values" data-view="values" hidden>/);
  assert.match(html, /data-view-tab="values"><svg class="icon" aria-hidden="true"><use href="#i-check"\/><\/svg><span>Values in use<\/span>/);
});

test('TAB_MOVES sends sources to raw/values, and raw is a routed pane', () => {
  const { context } = world();
  assert.equal(Object.hasOwn(context.TAB_MOVES, 'sources'), true);
  assert.equal(context.TAB_MOVES.sources, 'raw/values');
  assert.equal(Object.hasOwn(context.paneRoutes, 'raw'), true);
  assert.ok(source.includes("  raw: spot => pageViews.route('raw', spot),\n"));
});

test('every old way of writing the sources address resolves to the Values in use view', () => {
  const { context } = world();
  for (const address of ['sources', '#sources', 'tab=sources', '#tab=sources']) {
    const to = context.resolveTab(address);
    assert.equal(to?.pane, 'raw', address);
    assert.equal(to?.spot, 'values', address);
  }
});

test('openTab("sources") puts #raw/values in the address and leaves the view to the raw route', () => {
  const w = world();
  w.context.openTab('sources');
  assert.deepEqual(w.calls.push, ['#raw/values']);
  assert.deepEqual(w.calls.activate, ['raw']);
  assert.deepEqual(w.calls.spot, [], 'a routed pane reads its spot from the address');
  w.context.paneRoutes.raw('values');
  assert.deepEqual(w.calls.route, ['raw/values']);
});

test('following #sources replaces the address with #raw/values and opens the Settings file', () => {
  const w = world('#sources');
  w.context.followHash();
  assert.deepEqual(w.calls.replace, ['#raw/values']);
  assert.deepEqual(w.calls.activate, ['raw']);
});
