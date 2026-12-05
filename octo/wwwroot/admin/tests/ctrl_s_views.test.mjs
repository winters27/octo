// The Ctrl+S handler of admin.js (T3-5): it saves only a card in the view on screen, and on the
// settings file page it shows the Edit view before it saves the editor.
//   node --test octo/wwwroot/admin/tests/ctrl_s_views.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import vm from 'node:vm';
import { El, adminSource, makeDocument, sliceBetween, viewsPane } from './lib/views_world.mjs';

const ctrlS = sliceBetween(adminSource, '// Ctrl+S (Cmd+S on a Mac) saves the card being edited', '// What a save said');

function card(section, saved) {
  const submit = new El('button', { type: 'submit' });
  const form = new El('form', { 'data-section': section, class: 'unsaved' }, [submit]);
  form.requestSubmit = button => { saved.push([section, button === submit]); };
  return form;
}

function press(document, extra = {}) {
  const context = { document, rawDirty: false, rawForm: null, showView: () => false, ...extra };
  vm.createContext(context);
  vm.runInContext(ctrlS, context);
  document.dispatch('keydown', { ctrlKey: true, metaKey: false, altKey: false, key: 's', target: document.body, preventDefault() {} });
}

test('Ctrl+S saves the unsaved card on screen, never one in a hidden view (T3-5)', () => {
  const saved = [];
  const shown = card('library-actions-form', saved);
  const hidden = card('library-actions-review', saved);
  const document = makeDocument(viewsPane('libraryactions', ['setup', 'checks'], { inside: { setup: [shown], checks: [hidden] } }));
  press(document);
  assert.deepEqual(saved, [['library-actions-form', true]], 'the card in the hidden view is not counted');

  shown.classList.remove('unsaved');
  press(document);
  assert.deepEqual(saved, [['library-actions-form', true]], 'a lone unsaved card in a hidden view is not saved');
});

test('Ctrl+S on the settings file page shows Edit, then saves the editor (T3-5)', () => {
  const saved = [];
  const submit = new El('button', { type: 'submit' });
  const rawForm = new El('form', { id: 'raw-form' }, [submit]);
  rawForm.requestSubmit = button => { saved.push(['raw', button === submit]); };
  const document = makeDocument(viewsPane('raw', ['edit', 'values'], { inside: { edit: [rawForm] } }));
  const edit = document.getElementById('view-raw-edit');
  const values = document.getElementById('view-raw-values');
  edit.hidden = true;
  values.hidden = false;
  const shown = [];
  const showView = (pane, id) => {
    shown.push([pane, id]);
    edit.hidden = id !== 'edit';
    values.hidden = id === 'edit';
    return true;
  };

  press(document, { rawDirty: false, rawForm, showView });
  assert.deepEqual(shown, []);
  assert.deepEqual(saved, [], 'nothing to save');

  press(document, { rawDirty: true, rawForm, showView });
  assert.deepEqual(shown, [['raw', 'edit']]);
  assert.deepEqual(saved, [['raw', true]]);
});
