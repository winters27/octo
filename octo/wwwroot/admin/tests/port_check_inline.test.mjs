// The Soulseek page's two instant switches: Share my library and Check the port every 6 hours.
// Each saves through saveInline under its own key. Runs the block of admin.js between
// `const SHARE_SAVE_FAILED` and the Test the port button's listener against a fake page, first
// with a saveInline that records what it was given (so the test calls the save and restore
// itself), then on the real saveInline with no settle time.
//
//   node --test octo/wwwroot/admin/tests/port_check_inline.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const errorHelpers = (() => {
  const start = source.indexOf('// ── Errors');
  const end = source.indexOf('// ── end Errors');
  assert.ok(start > 0 && end > start, 'the Errors block is in admin.js');
  return vm.runInNewContext(`${source.slice(start, end)}\n({ NO_ANSWER, failure, serverWords, failureWords, peopleText });`, { console: { warn() {} } });
})();

const start = source.indexOf('const SHARE_SAVE_FAILED');
const end = source.indexOf("document.getElementById('share-test-port')?.addEventListener(", start);
assert.ok(start > 0 && end > start, 'the share handlers are in admin.js');
const block = source.slice(start, end);

function page(reply = { status: 200, body: {} }) {
  const listeners = {};
  const element = id => ({
    id,
    checked: false,
    closest: () => ({ row: id }),
    addEventListener: (type, fn) => { listeners[id] = fn; },
  });
  const elements = { 'share-switch': element('share-switch'), 'f-port-check': element('f-port-check'), 'share-line': element('share-line') };
  const calls = { posts: [], runs: [], rendered: [], notes: [] };
  const loadSharing = () => {};
  const context = {
    document: { getElementById: id => elements[id] ?? null },
    ...errorHelpers,
    api: async (url, options = {}) => {
      calls.posts.push({ url, method: options.method, body: options.body });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    saveInline: (key, options) => { calls.runs.push({ key, options }); },
    renderSharing: report => calls.rendered.push(report),
    note: (anchor, message, kind) => calls.notes.push({ message, kind }),
    loadSharing,
    currentSettings: { Soulseek: { Enabled: true, CheckListenPort: true } },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, elements, listeners, calls, loadSharing };
}

test('the port check saves as soon as it changes, under its own key, and reads the report again after', async () => {
  const { elements, listeners, calls, loadSharing, context } = page();
  elements['f-port-check'].checked = false;
  listeners['f-port-check']({ currentTarget: elements['f-port-check'] });
  assert.equal(calls.runs.length, 1);
  const { key, options } = calls.runs[0];
  assert.equal(key, 'port-check');
  assert.equal(options.was, true);
  assert.equal(options.want, false);
  assert.equal(options.after, loadSharing, 'the sharing report is read again once the save went through');
  await options.save(false);
  assert.deepEqual(calls.posts, [{ url: '/api/admin/settings', method: 'POST', body: '{"Soulseek":{"CheckListenPort":false}}' }]);
  assert.equal(vm.runInContext('currentSettings.Soulseek.CheckListenPort', context), false);
  assert.equal(vm.runInContext('currentSettings.Soulseek.Enabled', context), true, 'the rest kept');
  options.restore(true);
  assert.equal(elements['f-port-check'].checked, true, 'a refusal puts the switch back');
});

test('a refused port check save throws the server\'s words', async () => {
  const { elements, listeners, calls, context } = page({ status: 409, body: { error: 'settings.json is not valid JSON.' } });
  listeners['f-port-check']({ currentTarget: elements['f-port-check'] });
  await assert.rejects(calls.runs[0].options.save(true), error => {
    assert.equal(context.failureWords(error, 'fallback'), 'settings.json is not valid JSON.');
    return true;
  });
  assert.equal(vm.runInContext('currentSettings.Soulseek.CheckListenPort', context), true, 'the saved copy is untouched');
});

test('the share switch saves under the key share and sends the state it ended on', async () => {
  const report = { reachable: true, switch: { on: true } };
  const { elements, listeners, calls } = page({ status: 200, body: report });
  elements['share-switch'].checked = true;
  listeners['share-switch']({ currentTarget: elements['share-switch'] });
  assert.equal(calls.notes.at(-1).message, 'Turning sharing on…');
  const { key, options } = calls.runs[0];
  assert.equal(key, 'share');
  assert.equal(options.was, false);
  assert.equal(options.want, true);
  await options.save(true);
  assert.equal(calls.posts[0].url, '/api/admin/soulseek/sharing/share');
  assert.equal(calls.posts[0].body, '{"on":true}');
  assert.deepEqual(calls.rendered, [report]);
  assert.equal(calls.notes.at(-1).message, 'Sharing is on. Soulseek is reading your library.');
  options.restore(false);
  assert.equal(elements['share-switch'].checked, false);
});

test('the port check switch is on the page, in no form, in the Sharing card', () => {
  const tag = html.match(/<input[^>]*id="f-port-check"[^>]*>/)?.[0] ?? '';
  assert.ok(tag.includes('name="Soulseek.CheckListenPort"'), tag);
  const before = html.slice(0, html.indexOf(tag));
  const lastForm = before.lastIndexOf('<form');
  const lastEnd = before.lastIndexOf('</form>');
  assert.ok(lastForm < lastEnd, 'the last form before the switch is closed');
  assert.ok(before.lastIndexOf('id="share-card"') > lastEnd, 'the switch is inside the Sharing card');
});

// The same handlers on the real saveInline (waiting no time before it sends), so what the design
// says about quick changes and failures is proved on the code that runs.
const savingStart = source.indexOf('const wait = ms => new Promise');
const savingEndMark = 'function inlineBusy(key) { return inlineRuns.has(key); }';
const savingEnd = source.indexOf(savingEndMark, savingStart);
assert.ok(savingStart > 0 && savingEnd > savingStart, 'saveInline is in admin.js');
assert.ok(source.slice(savingStart, savingEnd).includes('INLINE_SETTLE_MS = 300'), 'the settle time is a let that a test can set');
const savingBlock = source.slice(savingStart, savingEnd + savingEndMark.length).replace('INLINE_SETTLE_MS = 300', 'INLINE_SETTLE_MS = 0');

function realPage(reply = { status: 200, body: {} }) {
  const listeners = {};
  const element = id => ({ id, checked: false, closest: () => ({ row: id }), addEventListener: (type, fn) => { listeners[id] = fn; } });
  const elements = { 'share-switch': element('share-switch'), 'f-port-check': element('f-port-check'), 'share-line': element('share-line') };
  const calls = { posts: [], marks: [], loads: 0, rendered: [] };
  const promises = [];
  const context = {
    document: { getElementById: id => elements[id] ?? null },
    ...errorHelpers,
    setTimeout,
    console,
    api: async (url, options = {}) => {
      calls.posts.push({ url, body: options.body });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    savedMark: (row, options) => calls.marks.push(options ? 'error' : 'saved'),
    syncDependents() {},
    renderSharing: report => calls.rendered.push(report),
    note() {},
    loadSharing: () => { calls.loads += 1; },
    currentSettings: { Soulseek: { CheckListenPort: true } },
  };
  vm.createContext(context);
  vm.runInContext(`${savingBlock}\n${block}`, context);
  const real = context.saveInline;
  context.saveInline = (key, options) => {
    const run = real(key, options);
    promises.push(run);
    return run;
  };
  return { context, elements, listeners, calls, settle: () => Promise.all(promises) };
}

test('three quick changes of the port check send one request, and the report is read once after', async () => {
  const { elements, listeners, calls, settle } = realPage();
  const box = elements['f-port-check'];
  for (const state of [false, true, false]) {
    box.checked = state;
    listeners['f-port-check']({ currentTarget: box });
  }
  await settle();
  assert.deepEqual(calls.posts, [{ url: '/api/admin/settings', body: '{"Soulseek":{"CheckListenPort":false}}' }]);
  assert.equal(calls.loads, 1);
  assert.deepEqual(calls.marks, ['saved']);
});

test('a refused port check puts the switch back, shows the error and reads nothing again', async () => {
  const { elements, listeners, calls, settle } = realPage({ status: 409, body: { error: 'settings.json is not valid JSON.' } });
  const box = elements['f-port-check'];
  box.checked = false;
  listeners['f-port-check']({ currentTarget: box });
  await settle();
  assert.equal(calls.posts.length, 1);
  assert.equal(box.checked, true, 'back to what was saved');
  assert.deepEqual(calls.marks, ['error']);
  assert.equal(calls.loads, 0);
});

test('the share switch is busy under its own key while its request runs', async () => {
  const { context, elements, listeners, calls, settle } = realPage({ status: 200, body: { reachable: true, switch: { on: true } } });
  elements['share-switch'].checked = true;
  listeners['share-switch']({ currentTarget: elements['share-switch'] });
  assert.equal(vm.runInContext("inlineBusy('share')", context), true);
  assert.equal(vm.runInContext("inlineBusy('port-check')", context), false);
  await settle();
  assert.equal(vm.runInContext("inlineBusy('share')", context), false);
  assert.equal(calls.posts[0].body, '{"on":true}');
  assert.equal(calls.rendered.length, 1);
});
