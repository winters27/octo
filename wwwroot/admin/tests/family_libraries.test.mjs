// Which shared libraries a Family member sees, on the Family pages: "Every shared library" leaves out
// a library added for admins only, which always has a switch of its own.
//
//   node --test wwwroot/admin/tests/family_libraries.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { words } from './lib/family_words.mjs';
import { parseHtml } from './lib/mini_dom.mjs';

const read = name => readFileSync(new URL(`../../family/${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const family = read('family.js');
const { i18n: EN } = await words('en');

function inner(head) {
  const start = family.indexOf(head);
  const stop = family.indexOf('\n  }\n', start);
  assert.ok(start > 0 && stop > start, `${head} is in family.js`);
  return family.slice(start, stop + 5);
}

const OPEN = [{ id: 1, name: 'Music Library', path: '/music' }, { id: 2, name: 'Vinyl', path: '/vinyl' }];
const KEPT = { id: 3, name: 'Kids', path: '/kids', adminsOnly: true };

async function picker(libraries, current) {
  const document = parseHtml('<body></body>');
  const context = vm.createContext({ document, window: { OctoI18n: EN }, fetch: () => new Promise(() => {}), navigator: {}, location: {} });
  vm.runInContext(read('common.js'), context);
  context.F = context.window.OctoFamily;
  context.api = async () => ({ ok: true, data: libraries });
  context.el = (tag, ...rest) => {
    const node = context.window.OctoFamily.el(tag, ...rest);
    if (tag === 'div') Object.defineProperty(node, 'value', { writable: true, value: undefined });
    return node;
  };
  vm.runInContext(['function switchControl(', 'function setRow(', 'async function librariesPicker(', 'function pickedLibraries('].map(inner).join('\n'), context);
  const box = await context.librariesPicker(current);
  const turn = (label, on) => {
    const input = box.querySelector(`input[aria-label="${label}"]`);
    input.checked = on;
    [...(input._listeners.get('change') || [])].forEach(listener => listener({ target: input }));
  };
  return {
    box,
    turn,
    on: label => box.querySelector(`input[aria-label="${label}"]`).checked,
    inView: label => !box.querySelector(`input[aria-label="${label}"]`).closest('[hidden]'),
    value: () => JSON.parse(JSON.stringify(box.value())),
  };
}

test('"Every shared library" stays All, and a library for admins only is off beside it', async () => {
  const p = await picker([...OPEN, KEPT], 'All');
  assert.equal(p.on('Every shared library'), true);
  assert.equal(p.inView('Vinyl'), false);
  assert.equal(p.inView('Kids'), true, 'it is never hidden behind the switch that leaves it out');
  assert.equal(p.on('Kids'), false);
  assert.equal(p.value(), 'All');
  assert.equal(p.box.seesEvery(), true);
});

test('turning it on gives the member that library too, and the page reads the same when it is opened again', async () => {
  const p = await picker([...OPEN, KEPT], 'All');
  p.turn('Kids', true);
  assert.deepEqual(p.value(), [1, 2, 3]);

  const again = await picker([...OPEN, KEPT], [1, 2, 3]);
  assert.equal(again.on('Every shared library'), true);
  assert.equal(again.on('Kids'), true);
  again.turn('Kids', false);
  assert.equal(again.value(), 'All');
});

test('libraries picked one by one stay picked one by one', async () => {
  const some = await picker([...OPEN, KEPT], [1, 3]);
  assert.equal(some.on('Every shared library'), false);
  assert.equal(some.inView('Vinyl'), true);
  assert.deepEqual(some.value(), [1, 3]);
  assert.equal(some.box.seesEvery(), false);

  const every = await picker(OPEN, [1, 2]);
  assert.equal(every.on('Every shared library'), false, 'a save never widens what was picked');
  assert.deepEqual(every.value(), [1, 2]);
  assert.equal(every.box.seesEvery(), true);
});
