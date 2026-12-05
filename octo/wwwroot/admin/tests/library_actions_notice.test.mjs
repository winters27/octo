// Reads the Library actions page of index.html into a small DOM and runs admin.js's notice code
// on it: the warning shows while Enabled is checked, saved or not, and the calm line while off.
//
//   node --test octo/wwwroot/admin/tests/library_actions_notice.test.mjs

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
const SAVING = between(source, '// ── Saving', '// ── end Saving', 'the Saving block');

const WARNING = "This removes files. A song a music app asks to remove moves to Octo's trash inside your music folder, and is deleted after the days set under Trash and history. One tap in a music app does it, with no confirm, on files Octo did not download too. Keep rehearsal on until a run looks right.";
const OFF = "Library actions are off, so music apps can't change any file. Fixes you start on Library health, Better quality and the other Your library pages work either way.";

function page() {
  const doc = parseHtml(`<body>${PANE}</section></body>`);
  const context = {
    document: doc,
    Event,
    signedInAs: null,
    note: () => {},
    onViewShow: () => {},
    syncLibraryActionsInput: () => true,
    renderLibraryActions: () => {},
  };
  vm.createContext(context);
  vm.runInContext(USERS, context);
  return { doc, context, el: id => doc.getElementById(id) };
}

test('the Setup view opens with one of two notices, and the warning is its only bold text', () => {
  const { el } = page();
  const setup = el('view-libraryactions-setup');
  const warning = el('library-actions-warning');
  const off = el('library-actions-off');
  assert.ok(setup.contains(warning) && setup.contains(off));
  assert.equal(warning.className, 'notice notice-warn');
  assert.equal(off.className, 'notice notice-info');
  assert.equal(warning.textContent, WARNING);
  assert.equal(off.textContent, OFF);
  assert.equal(warning.hidden, true, 'before settings load the switch reads off');
  assert.equal(off.hidden, false);
  const bold = [...setup.querySelectorAll('strong')];
  assert.equal(bold.length, 1);
  assert.equal(bold[0].parentElement, warning);
  assert.equal(bold[0].textContent, 'This removes files.');
});

test('switching Enabled on shows the warning before any save, and off shows the calm line', () => {
  const { el } = page();
  const enabled = el('f-library-actions-enabled');
  enabled.checked = true;
  enabled.dispatchEvent(new Event('change', { bubbles: true }));
  assert.equal(el('library-actions-warning').hidden, false);
  assert.equal(el('library-actions-off').hidden, true);
  enabled.checked = false;
  enabled.dispatchEvent(new Event('change', { bubbles: true }));
  assert.equal(el('library-actions-warning').hidden, true);
  assert.equal(el('library-actions-off').hidden, false);
});

test('a revert puts the notice back with the switch, and every settings load draws it', () => {
  const { el, context } = page();
  const enabled = el('f-library-actions-enabled');
  enabled.checked = true;
  context.syncLibraryActionsNotice();
  assert.equal(el('library-actions-warning').hidden, false);
  enabled.checked = false;
  context.syncLibraryActionsNotice();
  assert.equal(el('library-actions-warning').hidden, true);
  assert.equal(el('library-actions-off').hidden, false);

  const at = SAVING.indexOf('function revertForm(form) {');
  const notice = SAVING.indexOf('\n  syncLibraryActionsNotice();\n', at);
  const sync = SAVING.indexOf('\n  syncDependents();\n', at);
  assert.ok(at > 0 && notice > at && sync > notice, 'revertForm draws the notice before syncDependents');
  assert.ok(source.includes('  renderLibraryActionUsers(currentSettings?.LibraryActions?.AllowedUsers);\n  syncLibraryActionsNotice();\n'), 'loadSettings draws it');
});

test('turning rehearsal off asks in the page words', () => {
  assert.ok(source.includes(`askConfirm('Turn off rehearsal?', "From the next check, a song added to an action playlist, or rated if ratings are on, moves a real file to Octo's trash.", 'Turn off rehearsal', true)`));
  assert.equal(source.includes('Turn off rehearsal mode?'), false);
});
