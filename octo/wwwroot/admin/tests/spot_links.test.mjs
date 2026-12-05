// Links between pages from area 2: every `data-open-tab` in its eleven panes and in its blocks of
// admin.js, and every `openTab('...')` there, opens a page that exists, and a link to a spot on a
// page (pane/spot) finds that spot. Runs the Tabs block of admin.js over the real page's panes
// and spots.
//
//   node --test octo/wwwroot/admin/tests/spot_links.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { atLeast, stripComments } from './lib/source_text.mjs';
import { area2JsRanges, area2PaneHtml } from './lib/area2_ranges.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');

const tabsStart = adminJs.indexOf('// ── Tabs');
const tabsEnd = adminJs.indexOf('// ── end Tabs', tabsStart);
assert.ok(tabsStart > 0 && tabsEnd > tabsStart, 'the Tabs block is in admin.js');
const tabsSource = adminJs.slice(tabsStart, tabsEnd);

const sections = [...indexHtml.matchAll(/<section\b[^>]*\bdata-pane="([^"]+)"/g)].map(match => ({ id: match[1], at: match.index }));
const paneAt = index => sections.filter(section => section.at < index).at(-1)?.id ?? null;
const pageSpots = [...indexHtml.matchAll(/\bdata-spot="([^"]+)"/g)].map(match => ({ spot: match[1], pane: paneAt(match.index) }));

// resolveTab over a page with these panes and spots, as plain objects.
function world(panes, spots) {
  const document = {
    querySelector(selector) {
      const spot = /^\[data-spot="([^"]+)"\]$/.exec(selector);
      if (spot) {
        const found = spots.find(entry => entry.spot === spot[1]);
        return found ? { closest: () => ({ dataset: { pane: found.pane } }) } : null;
      }
      const pane = /^section\[data-pane="([^"]+)"\]$/.exec(selector);
      return pane && panes.includes(pane[1]) ? { classList: { contains: () => false } } : null;
    },
  };
  const context = {
    location: { hash: '' },
    history: { pushState() {}, replaceState() {} },
    document,
    paneRoutes: { crashes() {} },
    activateTab() {},
    showSpot() {},
  };
  vm.createContext(context);
  vm.runInContext(tabsSource, context);
  return address => {
    const found = context.resolveTab(address);
    return found && { pane: found.pane, spot: found.spot };
  };
}

const resolve = world(sections.map(section => section.id), pageSpots);

// A link that opens no page, or names a spot its page does not have.
function linkProblems(values, resolveWith = resolve) {
  const problems = [];
  for (const value of values) {
    const found = resolveWith(value);
    const [pane, spot] = value.split('/');
    if (!found) problems.push(`${value}: opens no page`);
    else if (spot && !found.spot) problems.push(`${value}: ${pane} has no spot "${spot}"`);
  }
  return problems;
}

// An address holding `${` is built at run time and is not checked here.
const written = values => values.filter(value => !value.includes('${'));
const htmlLinks = written(area2PaneHtml(indexHtml).flatMap(({ html }) => [...html.matchAll(/\bdata-open-tab="([^"]+)"/g)].map(match => match[1])));
const jsLinks = written(area2JsRanges(adminJs).flatMap(({ code }) => {
  const text = stripComments(code);
  return [...text.matchAll(/data-open-tab=\\?"([^"\\]+)/g), ...text.matchAll(/\bopenTab\(\s*['"]([^'"]+)['"]/g)].map(match => match[1]);
}));

test('every page link in the area 2 panes opens its page, and its spot when it names one', () => {
  atLeast('links in the area 2 panes', htmlLinks, 2);
  assert.deepEqual(linkProblems(htmlLinks), []);
});

test('every page link in the area 2 blocks of admin.js opens its page, and its spot when it names one', () => {
  atLeast('links in the area 2 blocks', jsLinks, 2);
  assert.deepEqual(linkProblems(jsLinks), []);
});

test('a link to a missing page or a missing spot is reported', () => {
  const small = world(['downloads', 'status'], [{ spot: 'download-sources', pane: 'downloads' }]);
  assert.deepEqual(linkProblems(['downloads/download-sources', 'nowhere', 'downloads/not-here'], small), [
    'nowhere: opens no page',
    'downloads/not-here: downloads has no spot "not-here"',
  ]);
});
