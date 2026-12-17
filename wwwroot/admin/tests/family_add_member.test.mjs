// Adding a Family member: someone the server already has an account for is offered as they are, with
// their favorites, instead of only a new account that starts with none.
//
//   node --test wwwroot/admin/tests/family_add_member.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { words } from './lib/family_words.mjs';
import { parseHtml } from './lib/mini_dom.mjs';

const read = name => readFileSync(new URL(`../../family/${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const family = read('family.js');
const { i18n: EN } = await words('en');
const ROLE_WORDS = /\n {2}var ROLE_WORDS = \{[\s\S]*?\n {2}\};\n/.exec(family)[0];

function inner(head) {
  const start = family.indexOf(head);
  const stop = family.indexOf('\n  }\n', start);
  assert.ok(start > 0 && stop > start, `${head} is in family.js`);
  return family.slice(start, stop + 5);
}

async function sheet(accounts, answer = { ok: true, data: { member: {} } }) {
  const document = parseHtml('<body></body>');
  const sent = [];
  const context = vm.createContext({ document, window: { OctoI18n: EN }, fetch: () => new Promise(() => {}), navigator: {}, location: {}, session: { role: 'Owner' } });
  vm.runInContext(read('common.js'), context);
  const F = context.F = context.window.OctoFamily;
  context.el = (tag, ...rest) => {
    const node = F.el(tag, ...rest);
    if (tag === 'select') Object.defineProperty(node, 'value', { writable: true, value: '' });
    return node;
  };
  let form, submit;
  F.openSheet = (title, body, options) => { form = body; submit = options.foot[1]; };
  F.errorOf = reply => reply.error;
  Object.assign(context, {
    api: async (method, url, body) => {
      if (method === 'GET') return url === '/accounts' ? accounts : { ok: false };
      sent.push(JSON.parse(JSON.stringify(body)));
      return answer;
    },
    librariesPicker: async () => Object.defineProperty(F.el('div'), 'value', { value: () => 'All' }),
    presetWords: () => '', inviteDialog() {}, refreshFamily() {},
  });
  vm.runInContext(ROLE_WORDS, context);
  vm.runInContext(['function switchControl(', 'function setRow(', 'function rowsCard(', 'function segmented(', 'function accountPicker(', 'async function addMemberSheet('].map(inner).join('\n'), context);
  await context.addMemberSheet();
  const fire = (node, type) => Promise.all([...(node._listeners.get(type) || [])].map(listener => listener.call(node, { target: node, preventDefault() {} })));
  const by = id => form.querySelector(`#${id}`);
  return {
    by, sent, submit: () => submit, form,
    pick: async name => { by('new-account').value = name; await fire(by('new-account'), 'change'); },
    type: async name => { by('new-username').value = name; await fire(by('new-username'), 'input'); },
    send: () => fire(form, 'submit'),
  };
}

const BOTH = { ok: true, data: [{ username: 'bob', name: 'Bob Stone' }, { username: 'cat', name: 'cat' }] };

test('an account the server has joins as it is, and says its favorites stay', async () => {
  const s = await sheet(BOTH);
  assert.match(s.form.textContent, /Someone new starts with no favorites/);
  await s.pick('bob');
  assert.match(s.form.textContent, /Their favorites, ratings and playlists stay with them/);
  assert.equal(s.by('new-username').value, 'bob');
  assert.equal(s.by('new-username').readOnly, true);
  assert.equal(s.by('new-name').value, 'Bob Stone');
  assert.equal(s.submit().textContent, 'Bring them into the family');
  await s.send();
  assert.equal(s.sent[0].username, 'bob');
  assert.equal(s.sent[0].adopt, true);
});

test('going back to someone new asks for a new account', async () => {
  const s = await sheet(BOTH);
  await s.pick('bob');
  await s.pick('');
  assert.equal(s.by('new-username').value, '');
  assert.equal(s.by('new-username').readOnly, false);
  await s.type('dan');
  await s.send();
  assert.equal(s.sent[0].adopt, false);
});

test('with no account to offer, or none that could be read, the sheet is as it was', async () => {
  for (const accounts of [{ ok: true, data: [] }, { ok: false }]) {
    const s = await sheet(accounts);
    assert.equal(s.by('new-account'), null);
    assert.equal(s.submit().textContent, 'Add');
  }
});

test('a choice to bring one account in never carries over to another name', async () => {
  const s = await sheet({ ok: false }, { ok: false, status: 409, error: 'bob already has a Navidrome account.' });
  await s.type('bob');
  await s.send();
  assert.equal(s.submit().textContent, 'Bring them into the family');
  await s.type('cat');
  assert.equal(s.submit().textContent, 'Add');
  await s.send();
  assert.deepEqual(s.sent.map(body => body.adopt), [false, false]);
});
