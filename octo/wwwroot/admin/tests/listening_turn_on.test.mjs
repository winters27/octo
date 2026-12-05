// Listening's "Turn on recording": the page's two words and its button (listening.js), the
// admin side that saves the setting and reads the page again, the dashboard's error words, and
// the family page offering nothing new.
//
//   node --test octo/wwwroot/admin/tests/listening_turn_on.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const listening = readFileSync(new URL('../listening.js', import.meta.url), 'utf8');
const family = readFileSync(new URL('../../family/family.js', import.meta.url), 'utf8');

function slice(source, from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is in the file`);
  return source.slice(start, end);
}

const errorsBlock = slice(admin, '// ── Errors', '// ── end Errors');
const pageBlock = slice(listening, 'const NO_ANSWER_WORDS =', 'function mount(container, options)');
const turnOnBlock = slice(admin, '// Turns recording on from the Listening page itself', '// Mounted the first time the page opens');
const mountBlock = slice(admin, 'let listeningPage = null;', "document.getElementById('listening-clear')");
const clearBlock = slice(admin, "document.getElementById('listening-clear')", '// ── How a download was tagged');

const esc = v => String(v ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function helpers() {
  const context = { esc };
  vm.createContext(context);
  vm.runInContext(pageBlock, context);
  return context;
}

test('recording off: the dashboard says it shortly with a button, the family page keeps its words', () => {
  const page = helpers();
  const off = { recording: false, keepDays: 90 };
  assert.equal(page.recordingNote(off, false), '<p class="ls-note">Recording is off on this server, so new plays are not kept.</p>');
  const withButton = page.recordingNote(off, true);
  assert.ok(withButton.includes("Recording is off, so new plays aren&#39;t kept."), withButton);
  assert.ok(withButton.includes('<button type="button" class="btn ls-turn-on">Turn on recording</button>'));
  assert.ok(withButton.includes('class="ls-turn-on-error" role="alert"'));
  assert.equal(page.recordingNote({ recording: true, keepDays: 30 }, true), '<p class="ls-note">Plays are kept on this server for 30 days.</p>');
  assert.equal(page.recordingNote({ recording: true }, false), '<p class="ls-note">Plays are kept on this server for 90 days.</p>');
});

function button() {
  const said = { textContent: 'old' };
  return { disabled: false, said, parentElement: { querySelector: () => said } };
}

test('the button disables while it works; true leaves the page to reload; words show and it can be pressed again', async () => {
  const page = helpers();
  const ok = button();
  let during = null;
  assert.equal(await page.turnOn(ok, async () => { during = ok.disabled; return true; }), true);
  assert.equal(during, true);
  assert.equal(ok.said.textContent, '', 'the last sentence is cleared when it starts');

  const refused = button();
  assert.equal(await page.turnOn(refused, async () => "Couldn't turn on recording. Use the Record listening switch below."), false);
  assert.equal(refused.disabled, false);
  assert.equal(refused.said.textContent, "Couldn't turn on recording. Use the Record listening switch below.");

  const odd = button();
  await page.turnOn(odd, async () => false);
  assert.equal(odd.said.textContent, "Octo didn't answer. Check that it's running, then try again.", 'no words given: the shared sentence');
  const threw = button();
  await page.turnOn(threw, async () => { throw new Error('boom'); });
  assert.equal(threw.said.textContent, "Octo didn't answer. Check that it's running, then try again.");
  assert.equal(threw.disabled, false);
});

test('a page that did not answer says so in the shared sentence, with no message read', () => {
  assert.ok(listening.includes('reply = { ok: false, error: NO_ANSWER_WORDS };'));
  assert.ok(!/e && e\.message/.test(listening));
  assert.ok(listening.includes('<p>${esc(message || NO_ANSWER_WORDS)}</p>'));
});

test('the filled page has a foot for the line, drawn only when recording is off and a turn-on exists', () => {
  assert.ok(listening.includes('<div class="ls-foot" data-part="recording"></div>'));
  assert.match(listening, /renderApps\(d\.rollup\);\s*renderRecording\(d\);/);
  assert.ok(listening.includes("!d.recording && typeof o.turnOnRecording === 'function' ? recordingNote(d, true) : ''"));
});

function adminWorld({ reply, settings = { Listening: { Enabled: false } } }) {
  const input = { checked: false, closest: tag => (tag === 'form' ? { id: 'listening-form' } : null) };
  const calls = { posts: [], rebased: [], reloads: 0 };
  const context = {
    console: { warn() {} },
    document: { getElementById: id => (id === 'f-listening-enabled' ? input : null) },
    currentSettings: settings,
    listeningPage: { reload: () => { calls.reloads += 1; } },
    rebaseSaved: (form, el) => calls.rebased.push([form.id, el === input]),
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  context.api = async (url, options) => {
    calls.posts.push({ url, method: options.method, body: JSON.parse(options.body) });
    if (reply === 'down') throw Object.assign(new TypeError('Failed to fetch'), { noAnswer: true });
    return { ok: reply.status === 200, status: reply.status, json: async () => reply.body, text: async () => JSON.stringify(reply.body) };
  };
  vm.runInContext(turnOnBlock, context);
  return { context, input, calls };
}

test('turning on saves Listening.Enabled, fixes the Recording card, and reads the page again', async () => {
  const world = adminWorld({ reply: { status: 200, body: { ok: true } } });
  assert.equal(await world.context.turnOnListeningRecording(), true);
  assert.deepEqual(world.calls.posts, [{ url: '/api/admin/settings', method: 'POST', body: { Listening: { Enabled: true } } }]);
  assert.equal(world.input.checked, true);
  assert.deepEqual(world.calls.rebased, [['listening-form', true]]);
  assert.equal(world.calls.reloads, 1);
  assert.equal(vm.runInContext('currentSettings.Listening.Enabled', world.context), true);
});

test('a refused or unanswered turn-on says why and changes nothing', async () => {
  const words = "Couldn't turn on recording. Use the Record listening switch below.";
  const engine = adminWorld({ reply: { status: 500, body: { error: 'HTTP 500 Internal Server Error' } } });
  assert.equal(await engine.context.turnOnListeningRecording(), words);
  assert.equal(engine.input.checked, false);
  assert.equal(engine.calls.reloads, 0);
  assert.deepEqual(engine.calls.rebased, []);
  const said = adminWorld({ reply: { status: 403, body: { error: 'Only an admin can change settings.' } } });
  assert.equal(await said.context.turnOnListeningRecording(), 'Only an admin can change settings.');
  const down = adminWorld({ reply: 'down' });
  assert.equal(await down.context.turnOnListeningRecording(), vm.runInContext('NO_ANSWER', down.context));
});

test('the dashboard mounts Listening with the turn-on and its own words for a refused read', async () => {
  let given = null;
  const answers = [];
  const context = {
    console: { warn() {} },
    listeningShown: false,
    listeningPage: null,
    document: { getElementById: id => (id === 'listening-root' ? {} : null) },
    window: { OctoListening: { mount: (holder, options) => { given = options; return { reload() {}, pause() {}, resume() {} }; } } },
    turnOnListeningRecording: () => true,
    ambientLoaded: true,
    renderLatestFetched() {},
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  context.api = async url => answers.shift()(url);
  vm.runInContext(mountBlock, context);
  context.showListening(true);
  assert.equal(given.turnOnRecording, context.turnOnListeningRecording);
  answers.push(async () => ({ ok: false, status: 500, json: async () => ({ error: 'HTTP 500 boom' }), text: async () => '{"error":"HTTP 500 boom"}' }));
  assert.equal((await given.fetch(7, null)).error, "Couldn't load listening. Try again in a moment.");
  answers.push(async () => ({ ok: false, status: 403, json: async () => ({ error: 'You can see only your own listening.' }) }));
  assert.equal((await given.fetch(7, null)).error, 'You can see only your own listening.');
});

test('Clear history shows the server\'s words or its own sentence, never a status or a message', async () => {
  const toasts = [];
  const handlers = {};
  const context = {
    console: { warn() {} },
    listeningPage: { reload() {} },
    document: { getElementById: id => (id === 'listening-clear' ? { addEventListener: (kind, fn) => { handlers[kind] = fn; } } : null) },
    askConfirm: async () => true,
    toast: (message, kind) => toasts.push([message, kind]),
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  vm.runInContext(clearBlock, context);
  context.api = async () => ({ ok: false, status: 500, json: async () => ({}), text: async () => '{}' });
  await handlers.click();
  assert.deepEqual(toasts.pop(), ["Couldn't clear the history. Try again in a moment.", 'err']);
  context.api = async () => ({ ok: false, status: 403, json: async () => ({ error: 'Only an admin can clear the history.' }), text: async () => '{"error":"Only an admin can clear the history."}' });
  await handlers.click();
  assert.deepEqual(toasts.pop(), ['Only an admin can clear the history.', 'err']);
  context.api = async () => ({ ok: true, status: 200, json: async () => ({ cleared: 1 }) });
  await handlers.click();
  assert.deepEqual(toasts.pop(), ['Cleared 1 play', undefined]);
});

test('the family page mounts Listening without the turn-on', () => {
  assert.ok(!family.includes('turnOnRecording'));
});
