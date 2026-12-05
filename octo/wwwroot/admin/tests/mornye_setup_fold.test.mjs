// The Mornye page's "What you bring" list: open while Mornye has not answered, is off or is in
// trouble, folded away once it works, and left alone once the person has opened or closed it.
// Runs mornyeSetupShouldOpen and drawMornyeNow from admin.js, with the Folds block of admin.js as
// it is, against a fake page whose folds report each change with a toggle event the way a
// browser does.
//
//   node --test octo/wwwroot/admin/tests/mornye_setup_fold.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const foldsBlock = slice('// ── Folds', '// ── end Folds');
const ruleBlock = slice('function mornyeSetupShouldOpen(view) {', 'function syncAsianScriptsHold() {');
const drawBlock = slice('function drawMornyeNow(view) {', "document.getElementById('mornye-refresh')?.addEventListener('click'");

function element(extra = {}) {
  return { hidden: false, className: '', textContent: '', innerHTML: '', href: '', classList: { toggle() {}, add() {}, remove() {} }, ...extra };
}

function page() {
  const listeners = [];
  const setup = element({ id: 'mornye-setup-fold', tagName: 'DETAILS', open: false, dataset: {} });
  const elements = { 'mornye-card': element(), 'mornye-title': element(), 'mornye-setup-fold': setup };
  const context = {
    document: {
      getElementById: id => elements[id] ?? null,
      addEventListener: (type, fn) => listeners.push({ type, fn }),
    },
    mornyeLinesHtml: () => '',
    safeHttpUrl: () => null,
    passState: { open: false },
    mornyeNowView: null,
  };
  vm.createContext(context);
  vm.runInContext(`${foldsBlock}\n${ruleBlock}\n${drawBlock}`, context);
  // What the browser does after a change of a fold's open state, by code or by a person: one toggle event.
  let reported = false;
  const report = () => {
    if (setup.open === reported) return;
    reported = setup.open;
    listeners.filter(item => item.type === 'toggle').forEach(item => item.fn({ target: setup }));
  };
  return { context, setup, report };
}

const VIEW = tone => ({ tone, title: 'Mornye', lines: [], canPass: false, webUrl: null });

test('the list opens while Mornye is off or in trouble, and when nothing has answered', () => {
  const { context } = page();
  assert.equal(context.mornyeSetupShouldOpen(null), true);
  assert.equal(context.mornyeSetupShouldOpen(VIEW('off')), true);
  assert.equal(context.mornyeSetupShouldOpen(VIEW('bad')), true);
  assert.equal(context.mornyeSetupShouldOpen(VIEW('ok')), false);
  assert.equal(context.mornyeSetupShouldOpen(VIEW('warn')), false);
});

test('the list opens for a card that is off, folds on the first working view and stays folded', () => {
  const { context, setup, report } = page();
  context.drawMornyeNow(VIEW('off'));
  report();
  assert.equal(setup.open, true);
  context.drawMornyeNow(VIEW('ok'));
  report();
  assert.equal(setup.open, false);
  context.drawMornyeNow(VIEW('ok'));
  report();
  assert.equal(setup.open, false, 'every poll draws the card again, and the fold does not move');
  assert.equal('userToggled' in setup.dataset, false, 'the page closing it is not the person closing it');
});

test('a fold the person closed is not opened again, and one they opened is not closed', () => {
  const closed = page();
  closed.context.drawMornyeNow(VIEW('off'));
  closed.report();
  closed.setup.open = false;
  closed.report();
  assert.equal(closed.setup.dataset.userToggled, '1');
  closed.context.drawMornyeNow(VIEW('bad'));
  closed.report();
  assert.equal(closed.setup.open, false);

  const opened = page();
  opened.context.drawMornyeNow(VIEW('ok'));
  opened.setup.open = true;
  opened.report();
  assert.equal(opened.setup.dataset.userToggled, '1');
  opened.context.drawMornyeNow(VIEW('ok'));
  opened.report();
  assert.equal(opened.setup.open, true);
});

test('the list is a fold in the page that the script opens, not the markup', () => {
  const tag = html.match(/<details[^>]*id="mornye-setup-fold"[^>]*>/)?.[0] ?? '';
  assert.ok(tag.includes('class="set-section set-fold"'), tag);
  assert.ok(!/\sopen[\s>]/.test(tag), 'the script decides whether it starts open');
  const at = html.indexOf(tag);
  assert.ok(html.indexOf('</details>', at) > html.indexOf('If its path differs in Mornye', at), 'the fold holds the whole list');
});
