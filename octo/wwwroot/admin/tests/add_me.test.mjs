// Reads the Library actions page of index.html into a small DOM and runs admin.js's allowed list
// code on it: Add me shows for the signed-in admin until the list holds them, and switching
// library actions on with an empty list puts them on it.
//
//   node --test octo/wwwroot/admin/tests/add_me.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function between(text, from, to, what) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${what} is there`);
  return text.slice(start, end);
}

const PANE = between(html, '<section data-pane="libraryactions">', '</section>', 'the Library actions pane');
const USERS = between(source, 'function syncLibraryActionUsers() {', "// The action history, Octo's questions", 'the allowed list code');

function page(signedInAs, users = '') {
  const doc = parseHtml(`<body>${PANE}</section></body>`);
  const notes = [];
  const hooks = [];
  const context = {
    document: doc,
    Event,
    signedInAs,
    note: (anchor, text, kind = 'ok') => notes.push([anchor.id, text, kind]),
    onViewShow: (pane, view, fn) => hooks.push([pane, view, fn]),
    syncLibraryActionsInput: () => true,
    renderLibraryActions: () => {},
  };
  vm.createContext(context);
  vm.runInContext(USERS, context);
  const el = id => doc.getElementById(id);
  el('f-action-users').value = users;
  context.syncLibraryActionUsers();
  return { doc, context, notes, hooks, el, button: el('action-users-add-me'), users: el('f-action-users') };
}

const enable = shown => {
  const box = shown.el('f-library-actions-enabled');
  box.checked = true;
  box.dispatchEvent(new Event('change', { bubbles: true }));
};

test('Add me shows the signed-in name and puts it on the list', () => {
  const shown = page('Alice');
  assert.equal(shown.button.hidden, false);
  assert.equal(shown.button.textContent, 'Add me (Alice)');
  shown.button.click();
  assert.equal(shown.users.value, 'Alice');
  assert.equal(shown.el('action-users-json').value, '["Alice"]');
  assert.equal(shown.button.hidden, true, 'the list holds the name now');
  assert.equal(shown.doc.activeElement, shown.users);

  const more = page('Alice', 'bob');
  more.button.click();
  assert.equal(more.users.value, 'bob, Alice');
});

test('Add me hides when the list holds the name in any case, or with no signed-in name', () => {
  assert.equal(page('Alice', 'bob, alice').button.hidden, true);
  assert.equal(page('Alice', 'ALICE').button.hidden, true);
  assert.equal(page(null).button.hidden, true, 'a recovery sign-in has no name to add');
  assert.equal(page('Alice', 'bob').button.hidden, false);
});

test('switching library actions on with an empty list adds the signed-in admin and says so', () => {
  const shown = page('Alice');
  enable(shown);
  assert.equal(shown.users.value, 'Alice');
  assert.equal(shown.el('action-users-json').value, '["Alice"]');
  assert.deepEqual(shown.notes, [['f-action-users', 'Added you. An empty list means nobody.', 'info']]);
  assert.equal(shown.el('library-actions-warning').hidden, false);
});

test('switching on fills nothing when the list has a name, or there is no signed-in name', () => {
  const named = page('Alice', 'bob');
  enable(named);
  assert.equal(named.users.value, 'bob');
  assert.deepEqual(named.notes, []);

  const recovery = page(null);
  enable(recovery);
  assert.equal(recovery.users.value, '');
  assert.deepEqual(recovery.notes, []);

  const off = page('Alice');
  off.el('f-library-actions-enabled').dispatchEvent(new Event('change', { bubbles: true }));
  assert.equal(off.users.value, '', 'switching off fills nothing');
});

test('showing the Setup view brings Add me up to date', () => {
  const shown = page(null);
  assert.equal(shown.hooks.length, 1);
  const [pane, view, fn] = shown.hooks[0];
  assert.deepEqual([pane, view], ['libraryactions', 'setup']);
  shown.context.signedInAs = 'Alice';
  fn();
  assert.equal(shown.button.hidden, false);
  assert.equal(shown.button.textContent, 'Add me (Alice)');
});
