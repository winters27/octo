// The unsaved marks of admin.js (T3-6, its form part; the raw editor's own writers are tested in
// raw_config_save.test.mjs): a view button carries the dot and the hidden words while its view
// holds an unsaved form, and so does the sidebar item.
//   node --test octo/wwwroot/admin/tests/view_unsaved.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import vm from 'node:vm';
import { El, adminSource, makeDocument, sliceBetween, viewsPane } from './lib/views_world.mjs';

const marks = sliceBetween(adminSource, '// The sidebar item of a page with unsaved edits', "window.addEventListener('beforeunload'");

test('an unsaved form marks its view button and its sidebar item, once, and the mark goes with the edit (T3-6)', () => {
  const review = new El('form', { 'data-section': 'library-actions-review' });
  const rawForm = new El('form', { id: 'raw-form' });
  const document = makeDocument(
    viewsPane('libraryactions', ['setup', 'checks'], { inside: { checks: [review] } }),
    viewsPane('raw', ['edit', 'values'], { active: false, inside: { edit: [rawForm] } }),
  );
  const navItems = ['libraryactions', 'raw'].map(tab => new El('button', { class: 'sidebar-nav-item', 'data-tab': tab }));
  const context = { document, navItems };
  vm.createContext(context);
  vm.runInContext(marks, context);
  const tab = (pane, view) => document.getElementById(`view-tab-${pane}-${view}`);
  const marked = el => el.classList.contains('has-unsaved');
  const hints = el => el.querySelectorAll('.unsaved-hint');

  review.classList.add('unsaved');
  context.updateNavDirty();
  context.updateNavDirty();
  assert.equal(marked(tab('libraryactions', 'checks')), true);
  assert.equal(hints(tab('libraryactions', 'checks')).length, 1, 'one hint, however often it runs');
  assert.equal(hints(tab('libraryactions', 'checks'))[0].textContent, ' (unsaved changes)');
  assert.ok(hints(tab('libraryactions', 'checks'))[0].classList.contains('visually-hidden'));
  assert.equal(marked(tab('libraryactions', 'setup')), false);
  assert.equal(marked(navItems[0]), true);
  assert.equal(marked(navItems[1]), false);

  // Any unsaved form counts, so the settings file's editor marks its Edit view (EXACT-3 pick E1).
  rawForm.classList.add('unsaved');
  context.updateNavDirty();
  assert.equal(marked(tab('raw', 'edit')), true);
  assert.equal(marked(tab('raw', 'values')), false);
  assert.equal(marked(navItems[1]), true);

  review.classList.remove('unsaved');
  rawForm.classList.remove('unsaved');
  context.updateNavDirty();
  for (const el of [tab('libraryactions', 'checks'), tab('raw', 'edit'), ...navItems]) {
    assert.equal(marked(el), false);
    assert.equal(hints(el).length, 0);
  }
});
