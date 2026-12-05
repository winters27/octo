// The tag station editor (from `let radioDiscoveryStations` to `loadRadioStatus` in admin.js): its
// words, that Remove asks nothing, and that a row drawn while Radio is off is held like the rest.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html = read('index.html');
const js = read('admin.js');

function between(from, to) {
  const start = js.indexOf(from);
  const end = js.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return js.slice(start, end);
}

const escape = between('function escapeHtml(s)', '\n}\n') + '\n}\n';
const editor = between('let radioDiscoveryStations = [];', 'async function loadRadioStatus()');

function page({ confirm = async () => { throw new Error('Remove must not ask'); } } = {}) {
  const list = { innerHTML: '', handlers: {}, addEventListener(type, fn) { this.handlers[type] = fn; } };
  const error = { hidden: true, textContent: '' };
  const field = { value: '' };
  const presets = [{ dataset: { radioPreset: 'rock' }, addEventListener(type, fn) { this.click = fn; } }];
  const custom = { addEventListener(type, fn) { this.click = fn; } };
  const toasts = [];
  let syncs = 0;
  let id = 0;
  const byId = { 'radio-discovery-list': list, 'radio-discovery-error': error, 'radio-discovery-json': field, 'radio-add-custom': custom };
  const context = {
    document: {
      getElementById: name => byId[name] ?? null,
      querySelector: () => null,
      querySelectorAll: selector => (selector === '[data-radio-preset]' ? presets : []),
    },
    crypto: { randomUUID: () => `id-${++id}` },
    toast: (message, kind) => toasts.push([message, kind]),
    askConfirm: confirm,
    syncDependents: () => { syncs += 1; },
  };
  vm.createContext(context);
  vm.runInContext(`${escape}\n${editor}`, context);
  return { context, list, error, field, presets, custom, toasts, syncs: () => syncs, run: code => vm.runInContext(code, context) };
}

const station = n => ({ Id: `s${n}`, Name: `Station ${n}`, Enabled: true, Tags: ['jazz'] });

test('a drawn row says Tags, and its Remove button is held with the rest while Radio is off', () => {
  const p = page();
  p.run(`renderRadioDiscovery(${JSON.stringify([station(1)])})`);
  assert.match(p.list.innerHTML, /<span>Tags<\/span>/);
  assert.doesNotMatch(p.list.innerHTML, /Last\.fm tags/);
  assert.match(p.list.innerHTML, /<button class="btn btn-ghost" type="button" data-radio-action="remove" data-held-too>Remove<\/button>/);
  assert.equal(p.syncs(), 1, 'the new row is held or freed as soon as it is drawn');
});

test('no stations reads as an invitation, and still syncs', () => {
  const p = page();
  p.run('renderRadioDiscovery([])');
  assert.match(p.list.innerHTML, /<div class="radio-empty">No tag stations yet\. Add one above\.<\/div>/);
  assert.equal(p.syncs(), 1);
});

test('Remove takes the row out without asking, and the list is drawn again', async () => {
  const p = page();
  p.run(`renderRadioDiscovery(${JSON.stringify([station(1), station(2)])})`);
  const row = { dataset: { index: '0' } };
  const button = { dataset: { radioAction: 'remove' }, closest: () => row };
  await p.list.handlers.click({ target: { closest: () => button } });
  assert.deepEqual(JSON.parse(JSON.stringify(p.run('radioDiscoveryStations.map(s => s.Name)'))), ['Station 2']);
  assert.equal(p.syncs(), 2);
});

test('the twelve station limit reads "tag stations" everywhere', () => {
  const p = page();
  p.run(`radioDiscoveryStations = ${JSON.stringify(Array.from({ length: 12 }, (_, i) => station(i)))}`);
  p.presets[0].click();
  p.custom.click();
  assert.deepEqual(p.toasts, [['Up to 12 tag stations.', 'error'], ['Up to 12 tag stations.', 'error']]);

  p.run(`radioDiscoveryStations = ${JSON.stringify(Array.from({ length: 13 }, (_, i) => station(i)))}`);
  p.run('syncRadioDiscoveryInput(true)');
  assert.match(p.error.textContent, /Use no more than 12 tag stations\./);
});

test('the presets and + Custom are held with Radio, and the form waits on its switch', () => {
  for (const attr of ['data-radio-preset="rock"', 'data-radio-preset="jazz"', 'data-radio-preset="electronic"', 'id="radio-add-custom"']) {
    const tag = html.match(new RegExp(`<button[^>]*${attr}[^>]*>`));
    assert.ok(tag, `${attr} is on the page`);
    assert.match(tag[0], /data-held-too/);
  }
  assert.match(html, /<form data-section="lastfm-discovery" class="set-card" id="radio-discovery-form" data-depends-on="f-lastfm-radio">/);
});
