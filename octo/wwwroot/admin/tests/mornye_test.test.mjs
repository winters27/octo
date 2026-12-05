// The Mornye page's Test connection button: what it sends, that the whole answer goes to the checks
// list, and what the bar says when the server refuses or nothing answers. Runs the block of
// admin.js between `const TEST_CONNECTION_FAILED` and the buttons' listeners, with the real
// renderTestChecks (wrapped to record its calls) and a saveStatus that records its calls.
//
//   node --test octo/wwwroot/admin/tests/mornye_test.test.mjs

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

const start = source.indexOf('const TEST_CONNECTION_FAILED');
const end = source.indexOf("document.getElementById('soulseek-test-connection')?.addEventListener(", start);
assert.ok(start > 0 && end > start, 'the Test connection functions are in admin.js');
const block = source.slice(start, end);

const drawStart = source.indexOf('function renderTestChecks(listId, answer) {');
const drawEnd = source.indexOf('\n}\n', drawStart);
assert.ok(drawStart > 0 && drawEnd > drawStart, 'renderTestChecks is in admin.js');
const drawBlock = source.slice(drawStart, drawEnd + 3);

function page({ reply = { status: 200, body: {} }, noAnswer = null } = {}) {
  const values = {
    'f-slskd-url': 'http://slskd:5030',
    'f-slskd-user': 'octo',
    'f-slskd-pass': 'secret',
    'f-spotiflac-url': 'http://mornye:8080',
    'f-spotiflac-token': 'tok',
    'f-spotiflac-folder': '/music',
  };
  const calls = { posts: [], checks: [], bar: [] };
  const row = { hidden: true };
  const list = { innerHTML: '', closest: selector => (selector === '.set-row' ? row : null) };
  const context = {
    document: {
      getElementById: id => {
        if (id === 'f-spotiflac-enabled') return { checked: true };
        if (id in values) return { value: values[id] };
        if (id === 'spotiflac-test') return list;
        return { id };
      },
    },
    ...errorHelpers,
    api: async (url, options = {}) => {
      if (noAnswer) throw noAnswer;
      calls.posts.push({ url, method: options.method, body: JSON.parse(options.body) });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    icon: name => `<svg data-icon="${name}"></svg>`,
    esc: value => String(value ?? ''),
    saveStatus: (form, message, kind) => calls.bar.push({ message, kind }),
  };
  vm.createContext(context);
  vm.runInContext(`${drawBlock}\n${block}`, context);
  const draw = context.renderTestChecks;
  context.renderTestChecks = (id, answer) => {
    calls.checks.push({ id, answer });
    draw(id, answer);
  };
  return { context, calls, row, list };
}

const button = () => ({ disabled: false });
// Objects made inside the vm have another Object prototype, which deepEqual compares.
const plain = value => JSON.parse(JSON.stringify(value));

test('Mornye sends what the page holds and shows the answer in its own list', async () => {
  const answer = { ok: true, checks: [{ state: 'ok', text: 'Mornye answered.' }] };
  const { context, calls, row, list } = page({ reply: { status: 200, body: answer } });
  await context.testMornyeConnection(button());
  assert.deepEqual(calls.posts, [{ url: '/api/admin/spotiflac/test', method: 'POST', body: { url: 'http://mornye:8080', token: 'tok', folder: '/music', enabled: true } }]);
  assert.deepEqual(plain(calls.checks), [{ id: 'spotiflac-test', answer }]);
  assert.deepEqual(calls.bar.at(-1), { message: 'Mornye is ready.', kind: 'ok' });
  assert.equal(row.hidden, false, 'the row shows once there is something to read');
  assert.ok(list.innerHTML.includes('Mornye answered.'));
});

test('a Mornye test that failed leaves the bar quiet and a refused one says why', async () => {
  const failed = { ok: false, checks: [{ state: 'fail', text: 'No answer from Mornye.' }] };
  const first = page({ reply: { status: 200, body: failed } });
  await first.context.testMornyeConnection(button());
  assert.deepEqual(first.calls.bar.at(-1), { message: '', kind: 'ok' });
  const second = page({ reply: { status: 502, body: { error: 'Mornye is not reachable.' } } });
  await second.context.testMornyeConnection(button());
  assert.deepEqual(plain(second.calls.checks), [{ id: 'spotiflac-test', answer: { checks: [] } }]);
  assert.deepEqual(second.calls.bar.at(-1), { message: 'Mornye is not reachable.', kind: 'error' });
  assert.equal(second.row.hidden, true, 'a thrown request leaves the row hidden');
  assert.equal(first.row.hidden, false, 'a failed test lists what is missing');
});

test('the list sits in a hidden row of its own on the page, and the button is wired', () => {
  assert.ok(html.includes('<div class="set-row stack" id="spotiflac-test-row" hidden>'));
  assert.ok(source.includes("document.getElementById('spotiflac-test-connection')?.addEventListener('click', event => testMornyeConnection(event.currentTarget));"));
});
