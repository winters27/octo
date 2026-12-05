// The downloads card on Status: lines the song check row already says are left out, the lines
// that stay keep their switch, the card never says the account's Connect itself, and a press on
// its button holds the redraw until the press ends.
//
//   node --test octo/wwwroot/admin/tests/download_checks_card.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const start = admin.indexOf('function renderDownloadChecks(lines)');
const end = admin.indexOf("document.getElementById('status-refresh')", start);
assert.ok(start > 0 && end > start, 'the downloads card is in admin.js');
const block = admin.slice(start, end);

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function page() {
  const list = { innerHTML: '', dataset: {}, listeners: {}, addEventListener(kind, fn) { this.listeners[kind] = fn; } };
  const wrap = { hidden: true };
  const docListeners = {};
  const timers = [];
  const context = {
    document: {
      getElementById: id => ({ 'download-checks': wrap, 'download-checks-list': list }[id] ?? null),
      addEventListener: (kind, fn) => { docListeners[kind] = fn; },
    },
    escapeHtml,
    icon: name => `<i class="${name}"></i>`,
    setTimeout: fn => { timers.push(fn); return 1; },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, list, wrap, docListeners, timers };
}

const line = (id, extra = {}) => ({ id, text: `Line ${id}`, warning: false, ...extra });

test('the lines the song check row already says are left out, and the others stay', () => {
  const p = page();
  const skipped = ['acoustIdNeedsKey', 'acoustIdConnect', 'acoustIdPending', 'acoustIdOtherApp', 'acoustIdOff', 'submissionKeyRefused'];
  p.context.renderDownloadChecks([
    ...skipped.map(id => line(id, { connect: id === 'acoustIdConnect' })),
    line('verificationOff', { turnOn: 'Soulseek.VerifyDownloads', warning: true }),
    line('builtInKeyRefused'),
    line('acoustIdHolds'),
  ]);
  for (const id of skipped) assert.ok(!p.list.innerHTML.includes(`data-check="${id}"`), id);
  for (const id of ['verificationOff', 'builtInKeyRefused', 'acoustIdHolds']) assert.ok(p.list.innerHTML.includes(`data-check="${id}"`), id);
  assert.ok(p.list.innerHTML.includes('data-turn-on="Soulseek.VerifyDownloads"'));
  assert.ok(!p.list.innerHTML.includes('data-acoustid="connect"'), 'the card draws no Connect button');
  assert.equal(p.wrap.hidden, false);
  p.context.renderDownloadChecks([line('acoustIdConnect', { connect: true })]);
  assert.equal(p.wrap.hidden, true, 'nothing left to say hides the card');
});

test('a press on a button holds the redraw, and the owed redraw runs when the press ends', () => {
  const p = page();
  p.context.renderDownloadChecks([line('verificationOff', { turnOn: 'Soulseek.VerifyDownloads' })]);
  const shown = p.list.innerHTML;
  p.list.listeners.pointerdown();
  p.context.renderDownloadChecks([]);
  assert.equal(p.list.innerHTML, shown, 'never redrawn during a press');
  p.docListeners.pointerup();
  assert.equal(p.timers.length, 1);
  p.timers[0]();
  assert.equal(p.wrap.hidden, true);
  assert.equal(p.list.innerHTML, '');
});

test('a button let go outside the window ends the press when the pointer is back with none held', () => {
  const p = page();
  p.context.renderDownloadChecks([line('builtInKeyRefused')]);
  p.list.listeners.pointerdown();
  p.docListeners.pointermove({ buttons: 1 });
  assert.equal(vm.runInContext('pressGuard(document.getElementById("download-checks-list"), () => {})', p.context), false, 'still pressed');
  p.docListeners.pointermove({ buttons: 0 });
  assert.equal(vm.runInContext('pressGuard(document.getElementById("download-checks-list"), () => {})', p.context), true);
});
