// Runs the dashboard's ListenBrainz token editor (the block of admin.js that starts at
// `const LB_CHECK_WORDS`) against a small fake of the page: the full redraw, the merge of
// listeners, the hidden field the rows feed, and the two Check buttons.
//
//   node --test wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, el, makeDocument } from './lib/fake_dom.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const errors = between('// ── Errors', '// ── end Errors');
const editor = between('const LB_CHECK_WORDS', '// ── Notifications');

const PLACEHOLDER = '••••';
const flush = async () => { for (let i = 0; i < 6; i += 1) await new Promise(resolve => setImmediate(resolve)); };
const reply = (body, status = 200) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });

function page(answer = () => reply({})) {
  const doc = makeDocument();
  const rows = doc.add(el('div', 'lb-token-rows'));
  const empty = el('div', 'lb-token-empty');
  const list = el('div', 'lb-token-list');
  const newUser = el('input', 'lb-token-new-user');
  const addButton = el('button', 'lb-token-add');
  rows.append(empty, list, el('div', '', newUser, addButton));
  const field = doc.add(el('textarea', 'f-lb-user-tokens'));
  const urlField = doc.add(el('textarea', 'f-lb-user-urls'));
  const mainUrl = doc.add(el('input', 'f-lb-url'));
  const mainToken = doc.add(el('input', 'f-lb-token'));
  const mainCheck = doc.add(el('button', 'lb-token-check-main'));
  const mainLine = doc.add(el('div', 'lb-token-check'));
  mainLine.hidden = true;

  const calls = [];
  const inputEvents = [];
  field.addEventListener('input', () => inputEvents.push(field.value));
  const context = {
    document: doc,
    Event,
    console: { warn() {}, log() {} },
    currentSettings: { _meta: { SecretPlaceholder: PLACEHOLDER } },
    syncs: 0,
    syncDependents() { context.syncs += 1; },
    holdControl() {},
  };
  vm.createContext(context);
  vm.runInContext(`${errors}\n${editor}`, context);
  context.api = async (url, options = {}) => {
    calls.push({ url, method: options.method || 'GET', body: options.body ? JSON.parse(options.body) : null });
    return answer(url, options);
  };

  const run = code => vm.runInContext(code, context);
  const rowNames = () => list.children.map(row => row.dataset.lbRow);
  const rowFor = name => list.children.find(row => row.dataset.lbRow === name);
  const inputOf = name => rowFor(name).querySelector('input');
  const checkOf = name => rowFor(name).querySelector('[data-lb-check]');
  const type = (name, value) => {
    const input = inputOf(name);
    input.value = value;
    input.fire('input');
  };
  return {
    context, run, calls, inputEvents, list, empty, field, urlField, newUser, addButton, mainUrl, mainToken, mainCheck, mainLine,
    rowNames, rowFor, inputOf, checkOf, type,
  };
}

test('the full redraw lists saved names in saved order, then listeners not among them', () => {
  const p = page();
  p.run("lbListeners = ['Maya', 'sam']");
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}', zed: '${PLACEHOLDER}' })`);

  assert.deepEqual(p.rowNames(), ['maya', 'zed', 'sam'], 'Maya is the saved maya, so she is not listed twice');
  assert.equal(p.inputOf('maya').value, PLACEHOLDER);
  assert.equal(p.inputOf('sam').value, '');
  assert.equal(p.empty.hidden, true);
  assert.equal(p.context.syncs, 1, 'the rows are held or freed as soon as they are drawn');
  assert.equal(p.field.value, '', 'a redraw leaves the hidden field as it is');
  assert.equal(p.inputEvents.length, 0);

  p.run('renderListenBrainzTokens({})');
  assert.deepEqual(p.rowNames(), ['Maya', 'sam']);
  p.run("lbListeners = []; renderListenBrainzTokens(undefined)");
  assert.deepEqual(p.rowNames(), []);
  assert.equal(p.empty.hidden, false, 'with no rows the empty line shows');
});

test('a listener read that fails leaves the rows as they are', async () => {
  const p = page(() => reply({ error: 'x' }, 500));
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}' })`);
  await p.run('loadListenBrainzListeners()');
  assert.deepEqual(p.rowNames(), ['maya']);
  assert.equal(p.calls.length, 1);

  p.context.api = async () => { throw new Error('offline'); };
  await p.run('loadListenBrainzListeners()');
  assert.deepEqual(p.rowNames(), ['maya']);
});

test('the hidden field holds the rows that have a value, and a saved placeholder passes through', () => {
  const p = page();
  p.run("lbListeners = ['sam']");
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}' })`);

  p.type('sam', 'tok-sam');
  assert.deepEqual(JSON.parse(p.field.value), { maya: PLACEHOLDER, sam: 'tok-sam' });

  p.type('maya', '');
  assert.deepEqual(JSON.parse(p.field.value), { sam: 'tok-sam' }, 'a cleared row is left out, so Save removes its token');
  assert.equal(p.inputEvents.length, 2, 'each edit tells the card it changed');
});

test('each row Check sends no token for the saved placeholder, the typed one otherwise', async () => {
  const answers = [
    { configured: true, valid: true, userName: 'maya' },
    { configured: true, valid: false, detail: 'Invalid token.' },
    { configured: true, valid: false, detail: 'HTTP 401 from the server' },
    { configured: false, detail: 'ignored' },
  ];
  const p = page(() => reply(answers.shift()));
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}', sam: '' })`);
  assert.equal(p.checkOf('sam').disabled, true, 'an empty row has nothing to check');

  p.checkOf('maya').fire('click');
  await flush();
  assert.deepEqual(p.calls[0].body, { user: 'maya', token: null, url: '' });
  const line = p.rowFor('maya').querySelector('.lfm-check');
  assert.equal(line.textContent, 'Valid, for maya.');
  assert.equal(line.hidden, false);
  assert.equal(p.checkOf('maya').disabled, false, 'the button comes back');

  p.type('maya', 'typed-token');
  p.checkOf('maya').fire('click');
  await flush();
  assert.deepEqual(p.calls[1].body, { user: 'maya', token: 'typed-token', url: '' });
  assert.equal(line.textContent, 'Invalid token.');

  p.checkOf('maya').fire('click');
  await flush();
  assert.equal(line.textContent, "This token wasn't accepted.", 'engine text is never shown');

  p.type('sam', 'abc');
  assert.equal(p.checkOf('sam').disabled, false, 'typing makes the row checkable');
  p.checkOf('sam').fire('click');
  await flush();
  assert.equal(p.rowFor('sam').querySelector('.lfm-check').textContent, 'No token saved or typed.');
});

test('the Check beside the main token checks what is typed and names no listener', async () => {
  const answers = [
    { configured: true, valid: true, userName: 'brandon' },
    { configured: true, valid: true, userName: 'brandon' },
  ];
  const p = page(() => reply(answers.shift()));
  p.mainToken.value = PLACEHOLDER;
  p.mainCheck.fire('click');
  await flush();
  assert.deepEqual(p.calls[0].body, { token: null, url: '' });
  assert.equal(p.mainLine.textContent, 'Valid, for brandon.');

  p.mainToken.value = ' typed ';
  p.mainUrl.value = ' http://koito.lan:4110 ';
  p.mainCheck.fire('click');
  await flush();
  assert.deepEqual(p.calls[1].body, { token: 'typed', url: 'http://koito.lan:4110' });
});

test('a reason that starts with a home address is shown, not taken for an error code', async () => {
  const detail = '192.168.1.5:4110 answered, but not the way ListenBrainz does. Check the address.';
  const p = page(() => reply({ configured: true, valid: false, detail }));
  p.mainCheck.fire('click');
  await flush();
  assert.equal(p.mainLine.textContent, detail);
});

test('a listener can have a server of their own, kept beside their token and gone with it', async () => {
  const p = page(() => reply({ configured: true, valid: true, userName: 'sam' }));
  p.mainUrl.value = 'http://koito.lan:4110';
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}', sam: 'tok' }, { Maya: 'https://maloja.example' })`);
  const addressOf = name => p.rowFor(name).querySelector('[data-lb-url]');
  assert.equal(addressOf('maya').value, 'https://maloja.example');
  assert.equal(addressOf('sam'), null, 'a ListenBrainz listener shows no address box');

  p.rowFor('sam').querySelector('[data-lb-elsewhere]').fire('click');
  assert.equal(addressOf('sam').value, 'http://koito.lan:4110', "it starts from the household's server");
  assert.equal(addressOf('sam').focusCount, 1);
  assert.deepEqual(JSON.parse(p.urlField.value), { maya: 'https://maloja.example', sam: 'http://koito.lan:4110' });

  p.checkOf('sam').fire('click');
  await flush();
  assert.deepEqual(p.calls[0].body, { user: 'sam', token: 'tok', url: 'http://koito.lan:4110' });

  addressOf('sam').value = '';
  const events = p.inputEvents.length;
  addressOf('sam').fire('input');
  assert.equal(p.inputEvents.length, events + 1, 'an address edit tells the card it changed');
  assert.deepEqual(JSON.parse(p.urlField.value), { maya: 'https://maloja.example' });

  p.type('maya', '');
  assert.deepEqual(JSON.parse(p.urlField.value), {});
  assert.deepEqual(JSON.parse(p.field.value), { sam: 'tok' });
});

test('a check that cannot reach the server says so in words, with the button back', async () => {
  const p = page(() => reply({}, 503));
  p.mainCheck.fire('click');
  await flush();
  assert.equal(p.mainLine.hidden, false);
  assert.doesNotMatch(p.mainLine.textContent, /HTTP|503/);
  assert.ok(p.mainLine.textContent.length > 10);
  assert.equal(p.mainCheck.disabled, false);

  const q = page(() => reply({ error: 'Rate limited, try later.' }, 429));
  q.mainCheck.fire('click');
  await flush();
  assert.equal(q.mainLine.textContent, 'Rate limited, try later.', 'the server\'s own sentence is used when it reads as one');
});

test('a typed row, an added name and a listener reload all stay, and a merge leaves the field alone', async () => {
  const p = page(() => reply({ users: [{ user: 'maya' }, { user: 'sam' }, { user: 'zed' }] }));
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}' })`);
  p.type('maya', 'new-maya');
  const before = p.field.value;
  const events = p.inputEvents.length;

  p.newUser.value = 'sam';
  p.addButton.fire('click');
  assert.deepEqual(p.rowNames(), ['maya', 'sam']);
  assert.equal(p.newUser.value, '', 'the box is cleared');
  assert.equal(p.inputOf('sam').focusCount, 1, 'the new row takes the cursor');

  await p.run('loadListenBrainzListeners()');
  assert.deepEqual(p.rowNames(), ['maya', 'sam', 'zed']);
  assert.equal(p.inputOf('maya').value, 'new-maya', 'what was typed is not drawn over');
  assert.equal(p.field.value, before);
  assert.equal(p.inputEvents.length, events, 'adding and merging never tell the card it changed');

  p.newUser.value = 'MAYA';
  p.addButton.fire('click');
  assert.deepEqual(p.rowNames(), ['maya', 'sam', 'zed'], 'an existing name is not added twice');
  assert.equal(p.inputOf('maya').focusCount, 1, 'it takes the cursor to that row');
});

test('typing a name to add changes no token, and Enter adds without submitting the card', () => {
  const p = page();
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}' })`);
  const events = p.inputEvents.length;

  p.newUser.value = 'sa';
  p.newUser.fire('input');
  assert.equal(p.field.value, '');
  assert.equal(p.inputEvents.length, events);

  p.newUser.value = 'sam';
  const enter = p.newUser.fire('keydown', { key: 'Enter' });
  assert.equal(enter.prevented, true);
  assert.deepEqual(p.rowNames(), ['maya', 'sam']);

  const other = p.newUser.fire('keydown', { key: 'a' });
  assert.equal(other.prevented, false);
});

test('a row holding the saved placeholder selects its text on focus, so typing replaces it', () => {
  const p = page();
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}', sam: '' })`);
  p.inputOf('maya').fire('focusin');
  p.inputOf('sam').fire('focusin');
  assert.equal(p.inputOf('maya').selectCount, 1);
  assert.equal(p.inputOf('sam').selectCount, 0);
});

test('runtime ListenBrainz submission troubles render on the affected listener row and main token line', async () => {
  const p = page(url => {
    if (url.includes('/api/admin/listenbrainz/status')) {
      return reply({
        troubles: {
          maya: { status: 401, kind: 'listen', message: 'ListenBrainz rejected this token. Check or regenerate it.' },
          sam: { status: 429, kind: 'listen', message: 'ListenBrainz rate-limited recent submissions. Octo will keep trying on future plays.' },
        },
        defaultTrouble: { status: 401, kind: 'listen', message: 'ListenBrainz rejected this token. Check or regenerate it.' },
      });
    }
    return reply({ users: [{ user: 'maya' }, { user: 'sam' }] });
  });
  p.run(`renderListenBrainzTokens({ maya: '${PLACEHOLDER}', sam: '${PLACEHOLDER}' })`);
  await p.run('loadListenBrainzListeners()');

  const mayaLine = p.rowFor('maya').querySelector('.lfm-check');
  assert.equal(mayaLine.hidden, false);
  assert.equal(mayaLine.className, 'lfm-check lfm-check-bad');
  assert.equal(mayaLine.textContent, 'ListenBrainz rejected this token. Check or regenerate it.');

  const samLine = p.rowFor('sam').querySelector('.lfm-check');
  assert.equal(samLine.hidden, false);
  assert.equal(samLine.className, 'lfm-check lfm-check-warn');
  assert.equal(samLine.textContent, 'ListenBrainz rate-limited recent submissions. Octo will keep trying on future plays.');

  assert.equal(p.mainLine.hidden, false);
  assert.equal(p.mainLine.className, 'lfm-check lfm-check-bad');
});
