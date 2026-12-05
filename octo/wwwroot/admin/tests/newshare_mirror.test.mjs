// The Radio page repeats the share of each mix kept for songs new to the listener, with a link to
// where it is set, and draws it again on load and after the Mixes "What goes in" card saves.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const js = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function between(from, to) {
  const start = js.indexOf(from);
  const end = js.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return js.slice(start, end);
}

const errors = between('// ── Errors', '// ── end Errors');
const escape = between('function escapeHtml(s)', '\n}\n') + '\n}\n';
const radio = between('const RADIO_READ_WORDS', "document.getElementById('radio-user')?.addEventListener");

function draw(share, discovery = null) {
  const line = { hidden: true, innerHTML: '' };
  const context = {
    document: { getElementById: id => (id === 'radio-newshare-line' ? line : null) },
    currentSettings: share === undefined ? {} : { GeneratedPlaylists: { NewShare: share } },
    console: { warn() {}, log() {} },
  };
  vm.createContext(context);
  vm.runInContext(`${errors}\n${escape}\n${radio}`, context);
  vm.runInContext(`radioNotes = ${JSON.stringify({ discovery })}`, context);
  vm.runInContext('renderNewShareMirror()', context);
  return line;
}

const LINK = '<button type="button" class="link-button" data-open-tab="mixes/mix-new-share">Set on Mixes</button>, What goes in.';

test('a share of 0 says none is set aside, a share of 20 says 20 percent', () => {
  assert.equal(draw(0).innerHTML, `Songs new to the listener: none set aside. ${LINK}`);
  assert.equal(draw(20).innerHTML, `Also keeps 20% for library songs new to the listener. ${LINK}`);
  assert.equal(draw(20).hidden, false);
});

test('a share that is not there reads as 0, and the server note follows the link', () => {
  assert.match(draw(undefined).innerHTML, /^Songs new to the listener: none set aside\./);
  assert.match(draw('abc').innerHTML, /^Songs new to the listener: none set aside\./);
  assert.ok(draw(5, 'Discovery uses your library only.').innerHTML.endsWith(`${LINK} Discovery uses your library only.`));
});

test('it is drawn on load and after the card that sets it saves', () => {
  const start = js.indexOf('async function loadSettings(');
  const load = js.slice(start, js.indexOf('\n}\n', start));
  assert.ok(/\n {2}renderNewShareMirror\(\);\n/.test(load), 'loadSettings calls it');
  assert.ok(js.includes("if (form.dataset.section === 'generated-playlists-draw') renderNewShareMirror();"), 'saveForm calls it');
  assert.ok(js.includes('data-open-tab="mixes/mix-new-share"'));
});
