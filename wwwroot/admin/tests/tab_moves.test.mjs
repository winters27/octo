// Addresses and tabs: every address the dashboard writes resolves to a pane, the old-address map
// (TAB_MOVES) is sound, and the Tabs block of admin.js (resolveTab, openTab, followHash) behaves
// on a small fake of the page.
//
// The collectors skip an address holding `${` (a template placeholder). Addresses in the page are
// checked to resolve to a pane; whether a spot on a pane that has no route of its own exists is
// checked by the view-spot test, not here.
//
//   node --test wwwroot/admin/tests/tab_moves.test.mjs

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import { atLeast, stripComments } from './lib/source_text.mjs';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');
const adminCode = stripComments(adminJs);
const familyJs = stripComments(read('../../family/family.js'));

// Contract fixtures whose tab values (`fix.tab`, `fixTabs[].tab`, `offTab`) must name a pane:
// every JSON file in tests/fixtures/contract. Paths are relative to the repository root.
const FIXTURE_FILES = readdirSync(here('./fixtures/contract/'))
  .filter(name => name.endsWith('.json'))
  .sort()
  .map(name => `wwwroot/admin/tests/fixtures/contract/${name}`);

// Pages that Activity cards open: the third argument of every ActivityItem::new in activity.rs.
const ACTIVITY_PAGES = ['covers', 'fetched', 'health', 'imports', 'library', 'libraryactions', 'libscan', 'lossy', 'lyrics', 'soulseek', 'status', 'tags'];

// Views of the panes that have views. A spot is never the same word as a view.
const VIEW_IDS = ['setup', 'checks', 'history', 'new', 'library', 'edit', 'values'];

// ---- the page as the fake sees it ---------------------------------------------------------------

function pageModel(html) {
  const sections = [...html.matchAll(/<section\b[^>]*\bdata-pane="([^"]+)"/g)].map(match => ({ id: match[1], at: match.index }));
  const paneAt = index => sections.filter(section => section.at < index).at(-1)?.id ?? null;
  const spots = [...html.matchAll(/\bdata-spot="([^"]+)"/g)].map(match => ({ spot: match[1], pane: paneAt(match.index) }));
  return { panes: sections.map(section => section.id), spots };
}

function sliceBetween(source, from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} and ${to} are in admin.js, in that order`);
  return source.slice(start, end + to.length);
}

const tabsSource = sliceBetween(adminJs, '// ── Tabs', '// ── end Tabs');
const MOVES_DECLARATION = /const TAB_MOVES = \{[\s\S]*?\n\};/;

// The Tabs block, with a fixture map in place of TAB_MOVES when `moves` is given.
function tabsBlock(moves) {
  if (!moves) return tabsSource;
  assert.ok(MOVES_DECLARATION.test(tabsSource), 'TAB_MOVES is an object literal that closes on a line of its own');
  return tabsSource.replace(MOVES_DECLARATION, () => `const TAB_MOVES = ${JSON.stringify(moves)};`);
}

// panes: ids; spots: [{spot, pane}]; routes: panes that read their own spot; active: the open pane.
function tabsWorld({ moves, panes, spots = [], routes = ['crashes'], active = 'status', hash = '', extra = '' }) {
  const calls = { push: [], replace: [], activate: [], spot: [], route: [] };
  const location = { hash };
  const history = {
    pushState: (state, title, url) => { calls.push.push(url); location.hash = url; },
    replaceState: (state, title, url) => { calls.replace.push(url); location.hash = url; },
  };
  let current = active;
  const section = id => (panes.includes(id) ? { classList: { contains: () => current === id } } : null);
  const document = {
    querySelector: selector => {
      const spot = /^\[data-spot="([^"]+)"\]$/.exec(selector);
      if (spot) {
        const found = spots.find(entry => entry.spot === spot[1]);
        return found ? { closest: () => ({ dataset: { pane: found.pane } }) } : null;
      }
      const pane = /^section\[data-pane="([^"]+)"\]$/.exec(selector);
      return pane ? section(pane[1]) : null;
    },
  };
  const paneRoutes = {};
  for (const id of routes) paneRoutes[id] = spot => calls.route.push([id, spot]);
  const context = {
    location, history, document, paneRoutes,
    activateTab: (name, options) => { calls.activate.push([name, options?.focus ?? false]); current = name; },
    showSpot: spot => calls.spot.push(spot),
  };
  vm.createContext(context);
  vm.runInContext(tabsBlock(moves), context);
  if (extra) vm.runInContext(extra, context);
  // The answer is copied into this realm, so deepEqual compares plain objects.
  const resolve = address => {
    const found = context.resolveTab(address);
    return found && { pane: found.pane, spot: found.spot };
  };
  return { context, calls, location, resolve };
}

const model = pageModel(indexHtml);
const liveWorld = (options = {}) => tabsWorld({ panes: model.panes, spots: model.spots, ...options });

// ---- the map's own checks -----------------------------------------------------------------------

// Problems in a map: a key that is a live pane with no /spot, a key that does not resolve (a
// missing pane, a cycle, or more than 4 hops), and a spot id used twice or equal to a view id.
function moveProblems(moves, world, spots) {
  const problems = [];
  for (const [key, target] of Object.entries(moves)) {
    if (!key.includes('/') && world.panes.includes(key)) problems.push(`${key}: a live pane id with no /spot`);
    if (!world.resolve(key)) problems.push(`${key} -> ${target}: does not resolve`);
  }
  const seen = new Map();
  for (const { spot, pane } of spots) {
    seen.set(spot, [...(seen.get(spot) ?? []), pane]);
    if (VIEW_IDS.includes(spot)) problems.push(`spot "${spot}" is also a view id`);
  }
  for (const [spot, panes] of seen) if (panes.length > 1) problems.push(`spot "${spot}" is used ${panes.length} times`);
  return problems.sort();
}

test('every TAB_MOVES entry resolves, and no key is a live pane id without a /spot', () => {
  const world = liveWorld();
  const live = vm.runInContext('TAB_MOVES', world.context);
  assert.deepEqual(moveProblems(live, { ...world, panes: model.panes }, model.spots), []);
});

test('the seeded bad map reports exactly its five problems', () => {
  const bad = JSON.parse(read('./fixtures/lint/tabs-bad.json'));
  const world = tabsWorld({ moves: bad.moves, panes: bad.panes, spots: bad.spots });
  assert.deepEqual(moveProblems(bad.moves, { ...world, panes: bad.panes }, bad.spots), [
    'alpha: a live pane id with no /spot',
    'cycle-a -> cycle-b: does not resolve',
    'cycle-b -> cycle-a: does not resolve',
    'old/spot -> missing-pane: does not resolve',
    'spot "same-id" is used 2 times',
  ]);
});

test('a chain of 4 hops resolves and a chain of 5 does not', () => {
  const chain = { p0: 'p1', p1: 'p2', p2: 'p3', p3: 'p4', p4: 'alpha' };
  const world = tabsWorld({ moves: chain, panes: ['alpha', 'status'] });
  assert.equal(world.resolve('p1').pane, 'alpha', 'p1 to alpha is 4 hops');
  assert.equal(world.resolve('p0'), null, 'p0 to alpha is 5 hops');
});

// ---- the addresses the page writes --------------------------------------------------------------

const withoutPlaceholders = addresses => addresses.filter(address => !address.includes('${'));
const valuesOf = (text, pattern) => withoutPlaceholders([...text.matchAll(pattern)].map(match => match[1]));

// Every JSON value found under `fix.tab`, `fixTabs[].tab` and `offTab` in a parsed fixture.
function fixtureTabValues(value, out = []) {
  if (Array.isArray(value)) value.forEach(item => fixtureTabValues(item, out));
  else if (value && typeof value === 'object') {
    for (const [key, inner] of Object.entries(value)) {
      if (key === 'offTab' && typeof inner === 'string') out.push(inner);
      else if (key === 'fix' && typeof inner?.tab === 'string') out.push(inner.tab);
      else if (key === 'fixTabs' && Array.isArray(inner)) inner.forEach(item => typeof item?.tab === 'string' && out.push(item.tab));
      else fixtureTabValues(inner, out);
    }
  }
  return out;
}

// Fixture values are checked for their pane only: a spot on a pane without a route is dropped by
// resolveTab, so a "resolves" check would pass on a spot that is not there.
function paneOnlyProblems(values, world) {
  return values.filter(value => world.resolve(value)?.pane !== String(value).replace(/^#/, '').split('/')[0])
    .map(value => `${value}: pane only; spots are T3-3's`);
}

function rustFiles(dir) {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) { if (entry.name !== 'tests') out.push(...rustFiles(path)); }
    else if (entry.name.endsWith('.rs') && !/(?:_tests|^tests)\.rs$/.test(entry.name)) out.push(path);
  }
  return out;
}

// Rust text before its test module.
const rustCode = path => {
  const text = readFileSync(path, 'utf8');
  const tests = text.indexOf('#[cfg(test)]');
  return tests < 0 ? text : text.slice(0, tests);
};

const srcDir = fileURLToPath(new URL('../../../crates/octo/src', import.meta.url));

// Activity items name their page as the third argument: whitespace between the parentheses is
// ignored, and a comma inside a string, call or brace does not end an argument.
function activityPages(code) {
  const pages = [];
  for (let at = code.indexOf('ActivityItem::new('); at >= 0; at = code.indexOf('ActivityItem::new(', at + 1)) {
    let depth = 1;
    let quoted = false;
    let current = '';
    const args = [];
    for (let i = at + 'ActivityItem::new('.length; depth > 0 && i < code.length; i++) {
      const char = code[i];
      if (quoted) { current += char; if (char === '\\') current += code[++i]; else if (char === '"') quoted = false; continue; }
      if (char === '"') quoted = true;
      else if ('([{'.includes(char)) depth++;
      else if (')]}'.includes(char)) { depth--; if (depth === 0) break; }
      else if (char === ',' && depth === 1) { args.push(current.trim()); current = ''; continue; }
      current += char;
    }
    args.push(current.trim());
    pages.push(args[2]);
  }
  return pages;
}

test('every address the page writes resolves to a pane', () => {
  const world = liveWorld();
  const found = {
    'data-open-tab in index.html': valuesOf(indexHtml, /\bdata-open-tab="([^"]*)"/g),
    'data-open-tab in admin.js': valuesOf(adminCode, /\bdata-open-tab="([^"]*)"/g),
    "openTab('...') in admin.js": valuesOf(adminCode, /\bopenTab\(\s*'([^']*)'/g),
    'a href="#..." in index.html': valuesOf(indexHtml, /<a\b[^>]*\bhref="#([^"]*)"/g),
    'a href="#..." in admin.js': valuesOf(adminCode, /<a\b[^>]*\bhref="#([^"]*)"/g),
    "familyEl('a', {href}) in admin.js": valuesOf(adminCode, /familyEl\(\s*'a'\s*,\s*\{[^}]*?\bhref:\s*'#([^']*)'/g),
    '/admin/# in family.js': valuesOf(familyJs, /\/admin\/#([\w/=-]+)/g),
    '/admin/# in the server': rustFiles(srcDir).flatMap(path => valuesOf(rustCode(path), /\/admin\/#([\w/=-]+)/g)),
    'Activity pages in activity.rs': activityPages(rustCode(join(srcDir, 'controllers', 'admin', 'activity.rs'))).map(page => page.replace(/^"|"$/g, '')),
  };
  // At the base: 4 and 1 of data-open-tab (6 and 2 before placeholders), 3 of openTab (5), 2 of
  // the anchors (4 with the two familyEl ones), 2 of /admin/#.
  atLeast('data-open-tab in index.html', found['data-open-tab in index.html'], 4);
  atLeast('data-open-tab in admin.js', found['data-open-tab in admin.js'], 1);
  atLeast("openTab('...')", found["openTab('...') in admin.js"], 3);
  atLeast('anchors to a pane', [...found['a href="#..." in index.html'], ...found['a href="#..." in admin.js'], ...found["familyEl('a', {href}) in admin.js"]], 2);
  atLeast('/admin/# addresses', [...found['/admin/# in family.js'], ...found['/admin/# in the server']], 2);
  for (const [where, addresses] of Object.entries(found)) {
    for (const address of addresses) assert.ok(world.resolve(address), `${where}: ${address} names no pane`);
  }
  assert.deepEqual([...new Set(found['Activity pages in activity.rs'])].sort(), ACTIVITY_PAGES, 'the Activity pages are the fixture set');
});

test('the page holds its panes and its spots once each', () => {
  atLeast('panes', model.panes, 25);
  atLeast('data-spot values', model.spots, 2);
  assert.deepEqual(moveProblems({}, { panes: model.panes, resolve: () => true }, model.spots), []);
  for (const { spot, pane } of model.spots) assert.ok(pane, `${spot} sits inside a pane`);
});

test('the collector for fixture tab values reads fix.tab, fixTabs and offTab and checks the pane only', () => {
  const sample = { rows: [{ fix: { tab: 'soulseek/use-soulseek' } }], fixTabs: [{ tab: 'checks' }], offTab: 'lidarr', other: { tab: 'ignored' } };
  assert.deepEqual(fixtureTabValues(sample).sort(), ['checks', 'lidarr', 'soulseek/use-soulseek']);
  const world = tabsWorld({ panes: ['soulseek', 'checks', 'lidarr', 'status'] });
  assert.deepEqual(paneOnlyProblems(['soulseek/use-soulseek', 'checks', 'lidarr'], world), [], 'a spot that does not exist is not this test\'s business');
  assert.deepEqual(paneOnlyProblems(['nowhere/x'], world), ["nowhere/x: pane only; spots are T3-3's"]);
});

test('every tab value in the contract fixtures names a pane', () => {
  const world = liveWorld();
  atLeast('contract fixture files', FIXTURE_FILES, 6);
  // A fixture's "<any>" stands for any string and names no pane.
  const values = FIXTURE_FILES.flatMap(file => fixtureTabValues(JSON.parse(readFileSync(new URL(`../../../${file}`, import.meta.url), 'utf8'))))
    .filter(value => !value.startsWith('<any'));
  atLeast('fixture tab values', values, 9);
  assert.deepEqual(paneOnlyProblems(values, world), []);
});

// ---- resolveTab, openTab and followHash ---------------------------------------------------------

const SMALL = {
  panes: ['status', 'subsonic', 'crashes', 'listening', 'fake', 'alpha', 'beta'],
  spots: [{ spot: 'public-address', pane: 'subsonic' }, { spot: 'row', pane: 'alpha' }, { spot: 'other', pane: 'alpha' }],
};

test('resolveTab reads a pane, a pane and spot, and the # and tab= forms', () => {
  const world = tabsWorld(SMALL);
  assert.deepEqual(world.resolve('#status'), { pane: 'status', spot: null });
  assert.deepEqual(world.resolve('status'), { pane: 'status', spot: null });
  assert.deepEqual(world.resolve('#tab=listening'), { pane: 'listening', spot: null });
  assert.deepEqual(world.resolve('#subsonic/public-address'), { pane: 'subsonic', spot: 'public-address' });
  assert.equal(world.resolve('#nowhere'), null);
  assert.equal(world.resolve(''), null);
  assert.equal(world.resolve(undefined), null);
});

test('a spot follows its control to the pane that holds it', () => {
  const world = tabsWorld(SMALL);
  assert.deepEqual(world.resolve('#status/public-address'), { pane: 'subsonic', spot: 'public-address' });
});

test('an unknown spot is dropped on a pane without a route and kept on a routed one', () => {
  const world = tabsWorld({ ...SMALL, routes: ['crashes', 'fake'] });
  assert.deepEqual(world.resolve('#subsonic/nope'), { pane: 'subsonic', spot: null });
  assert.deepEqual(world.resolve('#fake/nope'), { pane: 'fake', spot: 'nope' }, 'a pane added to paneRoutes keeps its spot with no change to the block');
  assert.deepEqual(world.resolve('#crashes/ab12'), { pane: 'crashes', spot: 'ab12' });
  const plain = tabsWorld({ ...SMALL, routes: ['crashes'] });
  assert.deepEqual(plain.resolve('#fake/nope'), { pane: 'fake', spot: null });
});

test('a typed #__proto__ or #constructor falls back to Status and throws nothing', () => {
  for (const word of ['__proto__', 'constructor', 'toString', 'hasOwnProperty']) {
    const world = tabsWorld({ ...SMALL, active: 'listening', hash: `#${word}` });
    assert.equal(world.resolve(`#${word}`), null);
    assert.equal(world.resolve(`#${word}/x`), null);
    world.context.followHash();
    assert.deepEqual(world.calls.replace, ['#status'], word);
    assert.deepEqual(world.calls.activate, [['status', false]], word);
  }
});

test('an address with characters a selector cannot hold names no pane and no spot', () => {
  const world = tabsWorld(SMALL);
  assert.equal(world.resolve('#a"]b'), null);
  assert.deepEqual(world.resolve('#status/a"b'), { pane: 'status', spot: null });
});

test('an old address hops through the map, keeps its spot when the target names none, and takes the target\'s when it has one', () => {
  const kept = tabsWorld({ ...SMALL, moves: { oldpane: 'alpha' } });
  assert.deepEqual(kept.resolve('#oldpane/row'), { pane: 'alpha', spot: 'row' });
  assert.deepEqual(kept.resolve('#oldpane'), { pane: 'alpha', spot: null });
  const named = tabsWorld({ ...SMALL, moves: { oldpane: 'alpha/other' } });
  assert.deepEqual(named.resolve('#oldpane/row'), { pane: 'alpha', spot: 'other' });
  const whole = tabsWorld({ ...SMALL, moves: { 'status/public-address': 'subsonic/public-address' } });
  assert.deepEqual(whole.resolve('#status/public-address'), { pane: 'subsonic', spot: 'public-address' });
  assert.deepEqual(whole.resolve('#status'), { pane: 'status', spot: null }, 'the pane alone is not moved by a pane/spot key');
});

test('followHash replaces an old address with where it lives now in one replaceState and shows the spot', () => {
  const world = tabsWorld({ ...SMALL, moves: { 'status/public-address': 'subsonic/public-address' }, hash: '#status/public-address' });
  world.context.followHash();
  assert.deepEqual(world.calls.replace, ['#subsonic']);
  assert.deepEqual(world.calls.activate, [['subsonic', false]]);
  assert.deepEqual(world.calls.spot, ['public-address']);
});

test('followHash keeps #crashes/<signature> and gives it to the Crashes router', () => {
  const idle = tabsWorld({ ...SMALL, hash: '#crashes/ab12', active: 'status' });
  idle.context.followHash();
  assert.deepEqual(idle.calls.replace, []);
  assert.deepEqual(idle.calls.activate, [['crashes', false]]);
  assert.deepEqual(idle.calls.spot, []);
  const open = tabsWorld({ ...SMALL, hash: '#crashes/ab12', active: 'crashes' });
  open.context.followHash();
  assert.deepEqual(open.calls.replace, []);
  assert.deepEqual(open.calls.route, [['crashes', 'ab12']]);
});

test('an empty address opens Status with no replaceState', () => {
  const away = tabsWorld({ ...SMALL, hash: '', active: 'listening' });
  away.context.followHash();
  assert.deepEqual(away.calls.replace, []);
  assert.deepEqual(away.calls.activate, [['status', false]]);
  const home = tabsWorld({ ...SMALL, hash: '', active: 'status' });
  home.context.followHash();
  assert.deepEqual(home.calls, { push: [], replace: [], activate: [], spot: [], route: [] });
});

test('openTab pushes the address, focuses nothing when it has a spot, and shows the spot', () => {
  const world = tabsWorld({ ...SMALL, hash: '#status' });
  world.context.openTab('subsonic/public-address');
  assert.deepEqual(world.calls.push, ['#subsonic/public-address']);
  assert.deepEqual(world.calls.activate, [['subsonic', false]]);
  assert.deepEqual(world.calls.spot, ['public-address']);
  const plain = tabsWorld({ ...SMALL, hash: '#status' });
  plain.context.openTab('alpha');
  assert.deepEqual(plain.calls.push, ['#alpha']);
  assert.deepEqual(plain.calls.activate, [['alpha', true]], 'a pane without a spot takes the focus');
});

test('openTab on a routed pane never calls showSpot, and one on a missing pane does nothing', () => {
  const world = tabsWorld({ ...SMALL, hash: '#status' });
  world.context.openTab('crashes/x');
  assert.deepEqual(world.calls.push, ['#crashes/x']);
  assert.deepEqual(world.calls.spot, []);
  const missing = tabsWorld({ ...SMALL, hash: '#status' });
  missing.context.openTab('nowhere');
  missing.context.openTab('__proto__');
  assert.deepEqual(missing.calls, { push: [], replace: [], activate: [], spot: [], route: [] });
});

// ---- the activity helpers that read a page address ----------------------------------------------

test('Activity cards read their page through resolveTab, so an unknown page breaks nothing', () => {
  const lf = adminJs.replace(/\r\n/g, '\n');
  const slice = name => sliceBetween(lf, `function ${name}(`, '\n}\n');
  const world = tabsWorld({
    panes: ['status', 'tags', 'fetched'],
    active: 'tags',
    extra: `${slice('activityPageOpen')}\n${slice('activityIcon')}`,
  });
  world.context.icon = id => `icon:${id}`;
  world.context.ACTIVITY_PAGE_VIEW = {};
  world.context.viewPanels = () => [];
  world.context.shownView = () => null;
  const sidebar = world.context.document.querySelector;
  world.context.document.querySelector = selector => {
    const row = /^\.sidebar-nav-item\[data-tab="([^"]+)"\] use$/.exec(selector);
    if (row) return row[1] === 'tags' ? { getAttribute: () => '#i-tag' } : null;
    return sidebar(selector);
  };
  assert.equal(world.context.activityPageOpen('tags'), true);
  assert.equal(world.context.activityPageOpen('tags/library'), true, 'a page with a view reads as its pane');
  assert.equal(world.context.activityPageOpen('fetched'), false);
  assert.equal(world.context.activityPageOpen('nowhere'), false);
  assert.equal(world.context.activityPageOpen(undefined), false);
  assert.equal(world.context.activityIcon({ kind: 'genre', page: 'tags/library' }), 'icon:i-tag');
  assert.equal(world.context.activityIcon({ kind: 'genre', page: 'nowhere' }), 'icon:i-pulse');
});
