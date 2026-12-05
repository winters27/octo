// The Soulseek page's Test connection button: what it sends, that the whole answer goes to the checks
// list, and what the bar says when the server refuses or nothing answers. Runs the block of
// admin.js between `const TEST_CONNECTION_FAILED` and the buttons' listeners, with the real
// renderTestChecks (wrapped to record its calls) and a saveStatus that records its calls.
//
//   node --test octo/wwwroot/admin/tests/soulseek_test.test.mjs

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
        if (id === 'soulseek-test') return list;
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

test('Soulseek sends the three fields as typed and hands the whole answer to the checks list', async () => {
  const answer = { ok: true, message: 'Connected.', checks: [{ state: 'ok', text: 'slskd answered.' }] };
  const { context, calls, row, list } = page({ reply: { status: 200, body: answer } });
  const press = button();
  await context.testSoulseekConnection(press);
  assert.deepEqual(calls.posts, [{ url: '/api/admin/soulseek/test', method: 'POST', body: { baseUrl: 'http://slskd:5030', username: 'octo', password: 'secret' } }]);
  assert.deepEqual(plain(calls.checks), [{ id: 'soulseek-test', answer }]);
  assert.equal(calls.bar[0].message, 'Testing…');
  assert.deepEqual(calls.bar.at(-1), { message: '', kind: 'ok' }, 'the list says what passed, so the bar clears');
  assert.equal(press.disabled, false);
  assert.equal(row.hidden, false, 'the row shows once there is something to read');
  assert.ok(list.innerHTML.includes('slskd answered.') && list.innerHTML.includes('Connected.'));
});

test('a refused Soulseek test says the server\'s words and clears the list', async () => {
  const { context, calls, row } = page({ reply: { status: 400, body: { error: 'Enter the slskd address first.' } } });
  await context.testSoulseekConnection(button());
  assert.deepEqual(plain(calls.checks), [{ id: 'soulseek-test', answer: { checks: [] } }]);
  assert.deepEqual(calls.bar.at(-1), { message: 'Enter the slskd address first.', kind: 'error' });
  assert.equal(row.hidden, true, 'an old result does not stay on screen');
});

test('a Soulseek test nothing answered says what the shared helper says for it', async () => {
  const thrown = new TypeError('Failed to fetch');
  const { context, calls, row } = page({ noAnswer: thrown });
  await context.testSoulseekConnection(button());
  assert.deepEqual(plain(calls.checks), [{ id: 'soulseek-test', answer: { checks: [] } }]);
  const words = errorHelpers.failureWords(thrown, "Couldn't test the connection. Try again in a moment.");
  assert.ok(words, 'a request nothing answered has words');
  assert.deepEqual(calls.bar.at(-1), { message: words, kind: 'error' });
  assert.equal(row.hidden, true);
});

test('the list sits in a hidden row of its own on the page, and the button is wired', () => {
  assert.ok(html.includes('<div class="set-row stack" id="soulseek-test-row" hidden>'));
  assert.ok(html.includes('<ul class="test-checks" id="soulseek-test" role="status" aria-live="polite"></ul>'));
  assert.ok(source.includes("document.getElementById('soulseek-test-connection')?.addEventListener('click', event => testSoulseekConnection(event.currentTarget));"));
});
