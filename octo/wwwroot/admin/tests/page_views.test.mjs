// The Page views block of admin.js on a fake page (T3-1, T3-2), and the view row's CSS.
//   node --test octo/wwwroot/admin/tests/page_views.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { El, event, loadViews, makeDocument, viewsPane } from './lib/views_world.mjs';

const adminCss = readFileSync(new URL('../admin.css', import.meta.url), 'utf8');
const crashesCss = readFileSync(new URL('../crashes.css', import.meta.url), 'utf8');

const LIBRARY = ['setup', 'checks', 'history'];

function world({ hash = '#libraryactions', inside = {} } = {}) {
  const document = makeDocument(
    viewsPane('libraryactions', LIBRARY, { inside }),
    viewsPane('tags', ['new', 'library'], { active: false }),
    new El('section', { 'data-pane': 'status' }),
  );
  const loaded = loadViews({ document, hash });
  const tab = view => document.getElementById(`view-tab-libraryactions-${view}`);
  const panel = view => document.getElementById(`view-libraryactions-${view}`);
  return { ...loaded, document, tab, panel };
}

function shows(w, view) {
  for (const id of LIBRARY) {
    const on = id === view;
    assert.equal(w.tab(id).classList.contains('on'), on, `${id}: .on`);
    assert.equal(w.tab(id).getAttribute('aria-selected'), on ? 'true' : 'false', `${id}: aria-selected`);
    assert.equal(w.tab(id).tabIndex, on ? 0 : -1, `${id}: tabindex`);
    assert.equal(w.panel(id).hidden, !on, `${id}: panel hidden`);
  }
}

test('a view button shows its view, puts it in the address and measures the thumbs again (T3-1)', () => {
  const w = world();
  shows(w, 'setup');
  w.document.dispatch('click', event(w.tab('checks').children[1]));
  shows(w, 'checks');
  assert.deepEqual(w.calls.replace, ['#libraryactions/checks']);
  assert.deepEqual(w.calls.segments, [false]);
  assert.equal(w.calls.ticks, 1, 'the activity cards are asked again');
  assert.equal(w.context.pageViews.current('libraryactions'), 'checks');

  assert.equal(w.context.showView('libraryactions', 'nope'), false, 'an unknown view changes nothing');
  shows(w, 'checks');
  assert.equal(w.context.showView('tags', 'library', { address: false }), true);
  assert.deepEqual(w.calls.replace, ['#libraryactions/checks'], 'address: false leaves the address');
});

test('Left, Right, Home and End move along the view buttons and select (T3-1)', () => {
  const w = world();
  const press = (view, key) => {
    const fired = event(w.tab(view), { key });
    w.document.dispatch('keydown', fired);
    return fired;
  };
  assert.equal(press('setup', 'ArrowRight').defaultPrevented, true);
  shows(w, 'checks');
  assert.equal(w.tab('checks').focusCalls.length, 1, 'the keyboard moves with the selection');
  press('checks', 'ArrowRight');
  shows(w, 'history');
  press('history', 'ArrowRight');
  shows(w, 'setup');
  press('setup', 'ArrowLeft');
  shows(w, 'history');
  press('history', 'Home');
  shows(w, 'setup');
  press('setup', 'End');
  shows(w, 'history');
  assert.equal(press('history', 'a').defaultPrevented, false, 'other keys are left alone');
  shows(w, 'history');
});

test('a view hook runs on every show, and one that fails does not stop the next (T3-1)', async () => {
  const w = world();
  const ran = [];
  w.context.pageViews.onShow('libraryactions', 'checks', () => { ran.push('first'); });
  w.context.pageViews.onShow('libraryactions', 'checks', () => { throw new Error('boom'); });
  w.context.pageViews.onShow('libraryactions', 'checks', () => { ran.push('third'); return Promise.reject(new Error('late')); });
  w.context.showView('libraryactions', 'checks');
  w.context.showView('libraryactions', 'checks');
  assert.deepEqual(ran, ['first', 'third', 'first', 'third'], 'also when the view was already shown');
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(w.calls.warns.length, 4, 'two throws and two rejections are warned');
  w.context.showView('libraryactions', 'setup');
  assert.equal(ran.length, 4, 'another view runs none of them');
});

test('opening the pane follows the address: a spot, a view, then the view last shown (T3-2)', () => {
  const spot = new El('div', { 'data-spot': 'library-actions-enable' });
  const w = world({ inside: { setup: [spot] } });
  w.context.showView('libraryactions', 'checks');
  w.calls.replace.length = 0;

  w.location.hash = '#libraryactions/library-actions-enable';
  w.context.pageViews.paneOpened('libraryactions');
  shows(w, 'setup');
  assert.deepEqual(w.calls.spots, ['library-actions-enable']);
  assert.deepEqual(w.calls.replace, [], 'the address keeps the spot');

  w.location.hash = '#libraryactions/history';
  w.context.pageViews.paneOpened('libraryactions');
  shows(w, 'history');
  assert.deepEqual(w.calls.replace, [], 'the address already names the view');

  w.location.hash = '#libraryactions';
  w.context.pageViews.paneOpened('libraryactions');
  shows(w, 'history');
  assert.deepEqual(w.calls.replace, ['#libraryactions/history']);

  for (const odd of ['nope', 'x"]', '__proto__']) {
    w.location.hash = `#libraryactions/${odd}`;
    w.context.pageViews.paneOpened('libraryactions');
    shows(w, 'history');
  }
  assert.deepEqual(w.calls.spots, ['library-actions-enable'], 'no other spot is shown');
});

test('with nothing remembered the first view shows, and a pane without views is left alone (T3-2)', () => {
  const w = world({ hash: '#tags' });
  const tagsPanel = view => w.document.getElementById(`view-tags-${view}`);
  tagsPanel('new').hidden = true;
  tagsPanel('library').hidden = false;
  w.context.pageViews.paneOpened('tags');
  assert.equal(tagsPanel('new').hidden, false);
  assert.equal(tagsPanel('library').hidden, true);
  assert.deepEqual(w.calls.replace, ['#tags/new']);

  w.location.hash = '#status/public-address';
  w.context.pageViews.paneOpened('status');
  assert.deepEqual(w.calls.replace, ['#tags/new']);
  assert.equal(w.calls.ticks, 1);
  assert.deepEqual(w.calls.spots, []);
});

test('a data-focus-to link shows its view and puts the keyboard on its target, also with the address unchanged (T3-2)', () => {
  const review = new El('input', { id: 'f-review-enabled' });
  const enable = new El('input', { id: 'f-library-actions-enabled' });
  const here = new El('a', { href: '#libraryactions/checks', 'data-focus-to': 'f-review-enabled' }, [new El('span')]);
  const there = new El('a', { href: '#libraryactions/setup', 'data-focus-to': 'f-library-actions-enabled' });
  const away = new El('a', { href: '#tags/library', 'data-focus-to': 'f-review-enabled' });
  const w = world({ hash: '#libraryactions/checks', inside: { setup: [enable], checks: [here, there, away, review] } });
  w.context.showView('libraryactions', 'checks');
  assert.deepEqual(w.calls.replace, []);

  const click = event(here.children[0]);
  w.document.dispatch('click', click);
  assert.equal(click.defaultPrevented, true);
  assert.deepEqual(w.calls.replace, [], 'the address already said where it goes');
  shows(w, 'checks');
  assert.equal(review.focusCalls.length, 1);
  assert.equal(review.focusCalls[0].preventScroll, true);
  assert.equal(review.scrollCalls.length, 1);
  assert.equal(review.scrollCalls[0].block, 'center');
  assert.equal(review.scrollCalls[0].behavior, 'smooth');

  w.document.dispatch('click', event(there));
  shows(w, 'setup');
  assert.deepEqual(w.calls.replace, ['#libraryactions/setup']);
  assert.equal(enable.focusCalls.length, 1);

  const elsewhere = event(away);
  w.document.dispatch('click', elsewhere);
  assert.equal(elsewhere.defaultPrevented, false, 'a link to a page that is not open is a plain link');
  assert.equal(review.focusCalls.length, 1);
});

test('the view row CSS lives in admin.css: the check keeps its place, the unsaved dot, the phone strip', () => {
  assert.ok(adminCss.includes('.page-views .btn:not(.on) .icon, .cr-views .btn:not(.on) .icon { visibility: hidden; }'));
  assert.ok(adminCss.includes('.page-views .btn.has-unsaved::after {'));
  const start = adminCss.indexOf('/* ── Page views:');
  const end = adminCss.indexOf('/* ── Unsaved changes in the nav ── */', start);
  assert.ok(start > 0 && end > start, 'the Page views rules sit above the nav dot');
  assert.match(adminCss.slice(start, end), /@media \(max-width: 760px\) \{[\s\S]*\.page-views \{[\s\S]*flex-wrap: nowrap;[\s\S]*overflow-x: auto;/);
  assert.ok(!/^\.cr-views \{/m.test(crashesCss), 'the shared row rule left crashes.css');
  assert.ok(!crashesCss.includes('.cr-views .btn.on'), 'the shared button rule left crashes.css');
});
