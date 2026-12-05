// noteOrToast in admin.js's Page views block (T3-7): an answer for a button whose view was left
// becomes a toast; a button on screen gets its note beside it.
//   node --test octo/wwwroot/admin/tests/note_or_toast.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { El, loadViews, makeDocument, viewsPane } from './lib/views_world.mjs';

test('a button in a hidden view gets a toast, a button on screen gets a note (T3-7)', () => {
  const shown = new El('button');
  const away = new El('button');
  const document = makeDocument(viewsPane('libraryactions', ['setup', 'checks'], { inside: { setup: [shown], checks: [away] } }));
  const { context, calls } = loadViews({ document, hash: '#libraryactions' });

  context.noteOrToast(away, 'Scan started.');
  context.noteOrToast(away, 'Octo could not start the scan. Try again.', 'error');
  assert.deepEqual(calls.toasts, [['Scan started.', 'ok'], ['Octo could not start the scan. Try again.', 'error']]);
  assert.equal(calls.notes.length, 0);

  context.noteOrToast(shown, 'Scan started.');
  context.noteOrToast(shown, 'Checking', 'busy');
  assert.equal(calls.notes.length, 2);
  assert.equal(calls.notes[0][0], shown);
  assert.equal(calls.notes[0][1], 'Scan started.');
  assert.equal(calls.notes[0][2], 'ok');
  assert.equal(calls.notes[1][2], 'busy');

  context.showView('libraryactions', 'checks');
  context.noteOrToast(away, 'Scan started.');
  assert.equal(calls.notes.length, 3, 'its view is on screen again');
  assert.equal(calls.notes[2][0], away);
  context.noteOrToast(shown, '');
  assert.equal(calls.notes.length, 4, 'clearing a note is never a toast');
  assert.equal(calls.toasts.length, 2);
});
