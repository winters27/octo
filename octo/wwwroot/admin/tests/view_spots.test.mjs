// The views, spots and links of the Your library and System pages, read from index.html, admin.js
// and the contract fixtures: each views page has its views and is routed, each area spot sits on
// its page and in its view, and every address that names a spot lands on one that exists.
//
//   node --test octo/wwwroot/admin/tests/view_spots.test.mjs

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast, stringLiterals, stripComments } from './lib/source_text.mjs';

const read = url => readFileSync(url, 'utf8').replace(/\r\n/g, '\n');
const html = read(new URL('../index.html', import.meta.url));
const admin = read(new URL('../admin.js', import.meta.url));
const fixtures = new URL('./fixtures/contract/', import.meta.url);

// The views of each page, in order (CONTRACTS 3.7.4).
const VIEWS = {
  libraryactions: ['setup', 'checks', 'history'],
  tags: ['new', 'library'],
  raw: ['edit', 'values'],
};
// Area 3's spots: the page each sits on, and the view that holds it (null on a page without views).
const AREA_SPOTS = {
  'library-tidy': ['tags', 'library'],
  'recently-removed': ['health', null],
  'tag-check': ['health', null],
  'library-actions-enable': ['libraryactions', 'setup'],
  'library-actions-list': ['libraryactions', 'setup'],
  'library-actions-users': ['libraryactions', 'setup'],
  'library-actions-rehearsal': ['libraryactions', 'setup'],
};

const panes = new Map();
for (const match of html.matchAll(/<section data-pane="([^"]+)"/g)) {
  panes.set(match[1], { start: match.index, end: html.indexOf('</section>', match.index) });
}

function paneAt(index) {
  for (const [name, { start, end }] of panes) if (index > start && index < end) return name;
  return null;
}

// The keys of an object literal in admin.js, from its opening text to the first line that closes it.
function objectKeys(opening) {
  const start = admin.indexOf(opening);
  const end = admin.indexOf('\n};', start);
  assert.ok(start > 0 && end > start, `${opening} is in admin.js`);
  return new Set([...admin.slice(start + opening.length, end)
    .matchAll(/^\s*(?:'([^']+)'|"([^"]+)"|([A-Za-z_$][\w$]*))\s*:/gm)]
    .map(match => match[1] ?? match[2] ?? match[3]));
}

// A views page: its bar's tabs, and each panel's opening tag, view id and place in index.html.
function viewsOf(pane) {
  const { start, end } = panes.get(pane);
  const section = html.slice(start, end);
  const bar = /<div class="page-views"[^>]*>([\s\S]*?)<\/div>/.exec(section);
  return {
    tabs: bar ? [...bar[1].matchAll(/data-view-tab="([^"]+)"/g)].map(match => match[1]) : [],
    panels: [...section.matchAll(/<div class="page-view"[^>]*>/g)].map(match => ({
      tag: match[0],
      id: /\sdata-view="([^"]+)"/.exec(match[0])?.[1] ?? null,
      at: start + match.index,
    })),
  };
}

const spots = [...html.matchAll(/data-spot="([^"]+)"/g)].map(match => ({ id: match[1], at: match.index }));
const spotIds = new Set(spots.map(spot => spot.id));
const viewIds = new Set(Object.values(VIEWS).flat());

// Why an address would not land, or null when it does: its pane exists (an old address TAB_MOVES
// maps is left to the tab lint), and its spot is a data-spot anywhere in index.html or a view of a
// routed pane. The Crashes page reads its own crash signatures.
function missing(address, routed, moves) {
  const clean = address.replace(/^#/, '').replace(/^tab=/, '');
  const cut = clean.indexOf('/');
  const pane = cut < 0 ? clean : clean.slice(0, cut);
  const spot = cut < 0 ? null : clean.slice(cut + 1);
  if (moves.has(clean) || moves.has(pane)) return null;
  if (!panes.has(pane)) return 'names no page';
  if (!spot || spotIds.has(spot) || pane === 'crashes') return null;
  if (routed.has(pane) && (VIEWS[pane] ?? []).includes(spot)) return null;
  return `"${spot}" is neither a data-spot in index.html nor a view of a routed ${pane} page`;
}

// The tab values a contract fixture holds: `fix.tab`, `fixTabs[].tab` and `offTab`, at any depth.
function tabValues(node, out) {
  if (Array.isArray(node)) { node.forEach(item => tabValues(item, out)); return; }
  if (!node || typeof node !== 'object') return;
  for (const [key, value] of Object.entries(node)) {
    if (key === 'offTab' && typeof value === 'string') out.push(value);
    if (key === 'fix' && value && typeof value.tab === 'string') out.push(value.tab);
    if (key === 'fixTabs' && Array.isArray(value)) value.forEach(fix => { if (fix && typeof fix.tab === 'string') out.push(fix.tab); });
    tabValues(value, out);
  }
}

test('each views page has its views in order, starts on the first, and is routed', () => {
  const routed = objectKeys('const paneRoutes = {');
  const found = [...html.matchAll(/<div class="page-views"[^>]*\sdata-views="([^"]+)"/g)].map(match => match[1]).sort();
  assert.deepEqual(found, Object.keys(VIEWS).sort(), 'the pages with views');
  atLeast('views', Object.values(VIEWS).flat(), 7);
  for (const [pane, ids] of Object.entries(VIEWS)) {
    assert.ok(panes.has(pane), `${pane} is a page in index.html`);
    assert.ok(routed.has(pane), `${pane} is in paneRoutes`);
    assert.equal(new Set(ids).size, ids.length, `${pane}'s view ids are unique`);
    const { tabs, panels } = viewsOf(pane);
    assert.deepEqual(tabs, ids, `${pane}'s view tabs`);
    assert.deepEqual(panels.map(panel => panel.id), ids, `${pane}'s view panels`);
    panels.forEach((panel, i) => {
      assert.ok(html.includes(`id="view-tab-${pane}-${ids[i]}"`), `the ${pane}/${ids[i]} tab has its id`);
      assert.ok(panel.tag.includes(`id="view-${pane}-${ids[i]}"`), `the ${pane}/${ids[i]} panel has its id`);
      assert.equal(/\shidden(?=[\s>=])/.test(panel.tag), i > 0, `${pane}/${ids[i]} starts ${i ? 'hidden' : 'shown'}`);
    });
  }
});

test('each area spot is one data-spot, on its page and in its view', () => {
  atLeast('area 3 spots in index.html', Object.keys(AREA_SPOTS).filter(id => spotIds.has(id)), 7);
  for (const [id, [pane, view]] of Object.entries(AREA_SPOTS)) {
    const places = spots.filter(spot => spot.id === id);
    assert.equal(places.length, 1, `data-spot="${id}" appears once`);
    assert.equal(paneAt(places[0].at), pane, `${id} sits on the ${pane} page`);
    if (view) {
      const holder = viewsOf(pane).panels.filter(panel => panel.at < places[0].at).at(-1);
      assert.equal(holder?.id, view, `${id} sits in the ${view} view`);
    }
  }
});

test('spots are unique and never a view id', () => {
  const ids = spots.map(spot => spot.id);
  assert.deepEqual(ids.filter((id, i) => ids.indexOf(id) !== i), [], 'spots used twice');
  assert.deepEqual(ids.filter(id => viewIds.has(id)), [], 'spots that are also view ids');
});

test('every address with a spot in index.html and admin.js lands', () => {
  const routed = objectKeys('const paneRoutes = {');
  const moves = objectKeys('const TAB_MOVES = {');
  const addresses = [];
  for (const match of html.matchAll(/<a\b[^>]*?\shref="#([^"]+)"/g)) addresses.push(['index.html href', match[1]]);
  for (const match of html.matchAll(/\sdata-open-tab="([^"]+)"/g)) addresses.push(['index.html data-open-tab', match[1]]);
  for (const item of stringLiterals(stripComments(admin))) {
    for (const match of item.text.matchAll(/#([a-z][a-z0-9]*\/[a-zA-Z0-9][\w-]*)/g)) addresses.push([`admin.js ${item.raw.slice(0, 60)}`, match[1]]);
    for (const match of item.text.matchAll(/data-open-tab="([^"{}]+)"/g)) addresses.push([`admin.js ${item.raw.slice(0, 60)}`, match[1]]);
  }
  const withSpot = addresses.filter(([, address]) => address.includes('/') && !address.includes('${'));
  atLeast('addresses with a spot', withSpot, 3);
  const wrong = withSpot
    .map(([where, address]) => [where, address, missing(address, routed, moves)])
    .filter(([, , why]) => why)
    .map(([where, address, why]) => `${where}: #${address} ${why}`);
  assert.deepEqual(wrong, []);
});

test('every data-focus-to names an element in index.html', () => {
  const targets = [...html.matchAll(/\sdata-focus-to="([^"]+)"/g)].map(match => match[1]);
  atLeast('data-focus-to links', targets, 1);
  assert.deepEqual(targets.filter(id => !html.includes(`id="${id}"`)), []);
});

test('every tab value in the contract fixtures lands, its spot included', () => {
  const routed = objectKeys('const paneRoutes = {');
  const moves = objectKeys('const TAB_MOVES = {');
  const files = readdirSync(fixtures).filter(name => name.endsWith('.json')).sort();
  atLeast('contract fixtures', files, 1);
  const values = [];
  for (const file of files) {
    const found = [];
    tabValues(JSON.parse(read(new URL(file, fixtures))), found);
    for (const value of found) if (value !== '<any>') values.push([file, value]);
  }
  atLeast('tab values in the contract fixtures', values, 1);
  const wrong = values
    .map(([file, value]) => [file, value, missing(value, routed, moves)])
    .filter(([, , why]) => why)
    .map(([file, value, why]) => `fixtures/contract/${file}: "${value}" ${why}`);
  assert.deepEqual(wrong, []);
});
