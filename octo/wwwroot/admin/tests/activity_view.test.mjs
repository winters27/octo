// The activity panel and the page views (T3-8): a job's card counts its page as open only on the
// view that shows the job, and its Open goes to that view.
//   node --test octo/wwwroot/admin/tests/activity_view.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { El, adminSource, loadViews, makeDocument, sliceBetween, viewsPane } from './lib/views_world.mjs';

// X-e's resolveTab, reduced to what activityPageOpen reads: the pane of an address that has one.
const resolveTab = `function resolveTab(address) {
  const pane = String(address).replace(/^#/, '').split('/')[0];
  return document.querySelector(\`section[data-pane="\${pane}"]\`) ? { pane, spot: null } : null;
}`;
const activity = `${resolveTab}\n${sliceBetween(adminSource, 'function activityPageOpen(page) {', "// The card's mark is the icon its page has in the sidebar")}`;

test('a page split into views counts as open only on the view that shows the job (T3-8)', () => {
  const document = makeDocument(
    viewsPane('tags', ['new', 'library']),
    viewsPane('libraryactions', ['setup', 'checks', 'history'], { active: false }),
    new El('section', { 'data-pane': 'lossy' }),
  );
  const { context } = loadViews({ document, hash: '#tags', extra: activity });
  const pane = name => document.querySelector(`section[data-pane="${name}"]`);

  assert.equal(context.activityPageOpen('tags'), false, 'New downloads is on screen');
  context.showView('tags', 'library');
  assert.equal(context.activityPageOpen('tags'), true, 'Songs in your library is on screen');

  pane('tags').classList.remove('active');
  pane('libraryactions').classList.add('active');
  assert.equal(context.activityPageOpen('tags'), false, 'a page that is not open');
  assert.equal(context.activityPageOpen('libraryactions'), false, 'Setup is on screen');
  context.showView('libraryactions', 'checks');
  assert.equal(context.activityPageOpen('libraryactions'), true, 'Checks is on screen');
  context.showView('libraryactions', 'history');
  assert.equal(context.activityPageOpen('libraryactions'), false, 'Trash and history is on screen');

  pane('libraryactions').classList.remove('active');
  pane('lossy').classList.add('active');
  assert.equal(context.activityPageOpen('lossy'), true, 'a page without views counts when open');
  assert.equal(context.activityPageOpen('health'), false, 'a page that is not there');
});

test('a page named in the map that has no view row yet counts as open on any view (T3-8)', () => {
  const document = makeDocument(new El('section', { 'data-pane': 'tags', class: 'active' }));
  const { context } = loadViews({ document, hash: '#tags', extra: activity });
  assert.equal(context.activityPageOpen('tags'), true);
});

test("a card's Open goes to the view that shows its job (T3-8)", () => {
  const { context } = loadViews({ document: makeDocument(), extra: activity });
  assert.equal(context.activityOpenAddress('tags'), 'tags/library');
  assert.equal(context.activityOpenAddress('libraryactions'), 'libraryactions/checks');
  assert.equal(context.activityOpenAddress('lossy'), 'lossy');
  assert.equal(context.activityOpenAddress('__proto__'), '__proto__');
  assert.equal(context.activityOpenAddress('constructor'), 'constructor');
  assert.ok(adminSource.includes('data-act-open="${escapeHtml(activityOpenAddress(item.page))}"'), 'the card carries that address');
  assert.ok(adminSource.includes('  if (page && resolveTab(page)) {'), 'Open accepts a pane/view address');
});
