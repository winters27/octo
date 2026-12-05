// While no main ListenBrainz token is saved, the "How far ListenBrainz reaches" choice is held with
// a line that says why, and a save of the ListenBrainz card checks it again.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const js = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const start = js.indexOf('function syncLbReach() {');
const end = js.indexOf('\n}\n', start) + 3;
assert.ok(start > 0 && end > start, 'syncLbReach is in admin.js');

function run(token) {
  const select = { name: 'RadioSources.ListenBrainzRadioMode' };
  const asked = [];
  const held = [];
  const context = {
    document: { querySelector: selector => { asked.push(selector); return select; } },
    currentSettings: { ListenBrainz: { Token: token } },
    holdControl: (...args) => held.push(args),
  };
  vm.createContext(context);
  vm.runInContext(js.slice(start, end), context);
  vm.runInContext('syncLbReach()', context);
  return { select, asked, held };
}

test('with no saved main token the reach select is held, with the reason', () => {
  for (const token of ['', undefined, null]) {
    const { select, asked, held } = run(token);
    assert.deepEqual(asked, ['select[name="RadioSources.ListenBrainzRadioMode"]']);
    assert.deepEqual(held, [[select, true, 'Needs the main ListenBrainz token, on the ListenBrainz page.']]);
  }
});

test('with a saved token (shown as the placeholder) it is freed', () => {
  const { select, held } = run('••••');
  assert.deepEqual(held, [[select, false, 'Needs the main ListenBrainz token, on the ListenBrainz page.']]);
});

test('the settings load and a ListenBrainz save both run it', () => {
  const first = js.indexOf('async function loadSettings(');
  const load = js.slice(first, js.indexOf('\n}\n', first));
  assert.ok(/\n {2}syncLbReach\(\);\n/.test(load), 'loadSettings calls it');
  assert.ok(js.includes("if (form.dataset.section === 'listenbrainz') syncLbReach();"), 'saveForm calls it for the ListenBrainz card');
});
