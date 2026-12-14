// The Lidarr page's "Send played albums to Lidarr" switch: held with a reason until a saved address
// and key exist, and still saved while held. Runs syncLidarrGets and holdControl from admin.js
// against a fake switch and its row.
//
//   node --test wwwroot/admin/tests/lidarr_gets.test.mjs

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

const getsBlock = slice('function syncLidarrGets() {', '// Lidarr owns these choices');
const holdBlock = slice("function holdControl(el, held, note = '') {", '// A change to any control something depends on');

// A switch with the attribute calls holdControl and collectPatch use, in a row with a description.
function fakeSwitch() {
  const attributes = new Map();
  const notes = [];
  const info = {
    querySelectorAll: () => notes.map(line => ({ remove: () => notes.splice(notes.indexOf(line), 1) })),
    appendChild: line => notes.push(line),
  };
  const row = { querySelector: selector => (selector === '.set-info' ? info : null) };
  const box = {
    id: 'f-lidarr-album-on-play',
    disabled: false,
    checked: true,
    closest: selector => (selector === '.set-row' ? row : null),
    setAttribute: (name, value) => attributes.set(name, value),
    removeAttribute: name => attributes.delete(name),
    hasAttribute: name => attributes.has(name),
    getAttribute: name => attributes.get(name),
  };
  return { box, notes };
}

function run(lidarr) {
  const { box, notes } = fakeSwitch();
  const context = {
    document: {
      getElementById: id => (id === box.id ? box : null),
      createElement: () => ({ className: '', textContent: '' }),
    },
    syncDependents() {},
    currentSettings: { Lidarr: lidarr },
  };
  vm.createContext(context);
  vm.runInContext(`${holdBlock}\n${getsBlock}`, context);
  context.syncLidarrGets();
  return { box, notes };
}

test('the switch is held with a reason until both the address and the key are saved', () => {
  for (const lidarr of [{}, { BaseUrl: 'http://lidarr:8686' }, { ApiKey: 'k' }, { BaseUrl: '', ApiKey: 'k' }]) {
    const { box, notes } = run(lidarr);
    assert.equal(box.disabled, true, JSON.stringify(lidarr));
    assert.equal(box.getAttribute('data-held-note'), 'Connect Lidarr first.');
    assert.deepEqual(notes.map(line => line.textContent), ['Connect Lidarr first.']);
  }
});

test('a held switch keeps its value and carries the marker that makes a save still send it', () => {
  const { box } = run({});
  assert.equal(box.checked, true, 'holding never changes the value');
  assert.ok(box.hasAttribute('data-held-note'), 'collectPatch sends a control that carries data-held-note');
  assert.equal(box.hasAttribute('data-held'), false);
});

test('with an address and a key saved the switch is free and says nothing', () => {
  const { box, notes } = run({ BaseUrl: 'http://lidarr:8686', ApiKey: 'k' });
  assert.equal(box.disabled, false);
  assert.equal(box.hasAttribute('data-held-note'), false);
  assert.deepEqual(notes, []);
});

test('the switch has the id the hold looks for, in the What Lidarr gets card', () => {
  const tag = html.match(/<input[^>]*id="f-lidarr-album-on-play"[^>]*>/)?.[0] ?? '';
  assert.ok(tag.includes('name="Subsonic.LidarrAlbumOnPlay"'), tag);
  const card = html.indexOf('data-section="lidarr-gets"');
  assert.ok(card > 0 && html.indexOf(tag) > card, 'the switch sits in the lidarr-gets form');
});

// The Lidarr page with "Leave hearted albums to Lidarr" on or off: which words show and which
// controls are held.
function keepsPage(checked, lidarr = { BaseUrl: 'http://lidarr:8686', ApiKey: 'k', RootFolderPath: '/music', QualityProfileId: 1, MetadataProfileId: 1 }) {
  const attributes = new Map();
  const notes = [];
  const info = {
    querySelectorAll: () => notes.map(line => ({ remove: () => notes.splice(notes.indexOf(line), 1) })),
    appendChild: line => notes.push(line),
  };
  const byId = {
    'f-lidarr-keeps-albums': { checked, addEventListener() {} },
    'lidarr-octo-files': { hidden: false },
    'lidarr-keeps-files': { hidden: true },
    'lidarr-keeps-choices-warn': { hidden: true },
    'lidarr-timeout-words': { textContent: '' },
    'f-lidarr-completion': {
      disabled: false,
      closest: () => ({ querySelector: () => info }),
      setAttribute: (name, value) => attributes.set(name, value),
      removeAttribute: name => attributes.delete(name),
    },
  };
  const context = {
    document: {
      getElementById: id => byId[id] ?? null,
      createElement: () => ({ className: '', textContent: '' }),
    },
    syncDependents() {},
    currentSettings: { Lidarr: lidarr },
  };
  vm.createContext(context);
  vm.runInContext(`${holdBlock}\n${getsBlock}`, context);
  context.syncLidarrKeeps();
  return { byId, notes };
}

test('left to Lidarr, the page says whose files they are and holds what no longer applies', () => {
  const { byId, notes } = keepsPage(true);
  assert.equal(byId['lidarr-octo-files'].hidden, true);
  assert.equal(byId['lidarr-keeps-files'].hidden, false);
  assert.equal(byId['lidarr-keeps-choices-warn'].hidden, true);
  assert.equal(byId['f-lidarr-completion'].disabled, true);
  assert.deepEqual(notes.map(line => line.textContent), ['Octo tells you when a hearted album has arrived.']);
  assert.match(byId['lidarr-timeout-words'].textContent, /Hearted albums take the time they need/);
});

test('keeps checked without a saved Lidarr connection does not show active keeps copy or lock completion', () => {
  const { byId, notes } = keepsPage(true, {});
  assert.equal(byId['lidarr-octo-files'].hidden, false);
  assert.equal(byId['lidarr-keeps-files'].hidden, true);
  assert.equal(byId['lidarr-keeps-choices-warn'].hidden, true);
  assert.equal(byId['f-lidarr-completion'].disabled, false);
  assert.deepEqual(notes, []);
});

test('keeps checked with missing root folder or profiles shows choices warning', () => {
  const { byId } = keepsPage(true, { BaseUrl: 'http://lidarr:8686', ApiKey: 'k' });
  assert.equal(byId['lidarr-keeps-files'].hidden, false);
  assert.equal(byId['lidarr-keeps-choices-warn'].hidden, false);
});

test('switched off, the page reads as it always did', () => {
  const { byId, notes } = keepsPage(false);
  assert.equal(byId['lidarr-octo-files'].hidden, false);
  assert.equal(byId['lidarr-keeps-files'].hidden, true);
  assert.equal(byId['f-lidarr-completion'].disabled, false);
  assert.deepEqual(notes, []);
  assert.equal(
    byId['lidarr-timeout-words'].textContent,
    'How long a heart waits for the import before the next source is tried.',
  );
  assert.ok(html.includes(byId['lidarr-timeout-words'].textContent), 'the same words the page is served with');
});
