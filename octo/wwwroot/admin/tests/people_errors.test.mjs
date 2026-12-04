// What a person reads when a call fails, in two parts. The lint scans admin.js, crashes.js and
// listening.js (comments stripped, the Errors block left out) for the ways engine text reaches the
// page, and every offender not yet converted sits in PENDING until its own page is rebuilt. The
// helper tests run the Errors block of admin.js in a vm: the words a refused call gives, the words
// for a call nothing answered or the page cancelled, and what loadSettings shows.
//
//   node --test octo/wwwroot/admin/tests/people_errors.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { atLeast, pendingCheck, stringLiterals, stripComments } from './lib/source_text.mjs';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const readFixture = name => readFileSync(new URL(`./fixtures/lint/${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');

// One entry per trimmed line, with how many hits it holds in all. A card that converts a site
// deletes that site's entry, or lowers its count. The areas convert the rest as they rebuild
// their pages, and the last card asserts this list is empty.
const PENDING = [
  { file: 'admin.js', line: "if (!r || !r.ok) { err.textContent = data.error || 'Octo did not answer.'; return; }", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(`HTTP ${r.status}`);", count: 16 },
  { file: 'admin.js', line: "if (body) body.textContent = `Octo did not answer: ${e.message}`;", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) error = result.error || `HTTP ${r.status}`;", count: 3 },
  { file: 'admin.js', line: "error = e?.message || 'no answer';", count: 1 },
  { file: 'admin.js', line: "note(input.closest('.set-row') || input, `Not saved: ${error}`, 'error');", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(view.error || `HTTP ${r.status}`);", count: 2 },
  { file: 'admin.js', line: "toast(e?.message || 'AcoustID did not answer. Try again in a moment.', 'error');", count: 1 },
  { file: 'admin.js', line: "status.textContent = error.message;", count: 1 },
  { file: 'admin.js', line: "const statusText = unsaved ? 'Unsaved changes' : '';", count: 1 },
  { file: 'admin.js', line: "if (status && status.textContent !== statusText) status.textContent = statusText;", count: 2 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(result.error || `HTTP ${r.status}`);", count: 15 },
  { file: 'admin.js', line: "saveStatus(form, `Not saved: ${err.message}`, 'error');", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) throw new Error(`HTTP ${response.status}`);", count: 24 },
  { file: 'admin.js', line: "note(button, `Could not clear: ${error.message}`, 'error');", count: 2 },
  { file: 'admin.js', line: "say(body.error || `Could not load the playlists (HTTP ${r.status}).`);", count: 3 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(body.error || `HTTP ${r.status}`);", count: 12 },
  { file: 'admin.js', line: "note(document.querySelector('#keep-ready-card > .set-row'), `Could not save: ${error.message}`, 'error');", count: 1 },
  { file: 'admin.js', line: "note(document.querySelector('#genre-form .genre-preset-actions'), `Could not load the preset: ${error.message}`, 'error');", count: 1 },
  { file: 'admin.js', line: "backfillNote(body.error || `Could not start: HTTP ${response.status}`, 'error');", count: 3 },
  { file: 'admin.js', line: "backfillNote(body.error || `Could not cancel: HTTP ${response.status}`, 'error');", count: 3 },
  { file: 'admin.js', line: "if (!response.ok) { backfillNote(body.error || 'Could not resume.', 'error'); return; }", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) { backfillNote(body.error || 'Could not undo.', 'error'); return; }", count: 1 },
  { file: 'admin.js', line: "tidyNote(answer.error || `Could not start: HTTP ${response.status}`, 'error');", count: 2 },
  { file: 'admin.js', line: "tidyNote(body.error || `Could not cancel: HTTP ${response.status}`, 'error');", count: 3 },
  { file: 'admin.js', line: "if (!response.ok) explicitNote(answer.error || `Could not do that: HTTP ${response.status}`, 'error');", count: 2 },
  { file: 'admin.js', line: "coverNote(body.error || `Could not start: HTTP ${response.status}`, 'error');", count: 3 },
  { file: 'admin.js', line: "if (!response.ok) { coverNote(body.error || 'Could not resume.', 'error'); return; }", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) { coverNote(body.error || 'Could not undo.', 'error'); return; }", count: 1 },
  { file: 'admin.js', line: "holder.innerHTML = stateBlock('error', error.message);", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) throw new Error(body.error || `HTTP ${response.status}`);", count: 24 },
  { file: 'admin.js', line: "toast(error.message, 'err');", count: 1 },
  { file: 'admin.js', line: "note(button, error.message, 'error');", count: 7 },
  { file: 'admin.js', line: "status.textContent = `Could not read the library check: ${error.message}`;", count: 1 },
  { file: 'admin.js', line: "status.textContent = `Could not read the YouTube check: ${error.message}`;", count: 1 },
  { file: 'admin.js', line: "status.textContent = `Could not read the tag check: ${error.message}`;", count: 1 },
  { file: 'admin.js', line: "status.textContent = `Could not read the analysis: ${error.message}`;", count: 1 },
  { file: 'admin.js', line: "summary.textContent = `Could not read what radio has learned: ${error.message}`;", count: 1 },
  { file: 'admin.js', line: "saveStatus(form, `Test failed: ${err.message}`, 'error');", count: 2 },
  { file: 'admin.js', line: "drawMornyeNow({ tone: 'bad', title: \"Octo could not read Mornye's state.\", lines: [{ state: 'fail', text: mornyeSentence(error.message || 'No answer') }], canPass: false, webUrl: null });", count: 1 },
  { file: 'admin.js', line: "if (!r.ok && !answer.state) return { started: false, why: answer.error || `Octo answered HTTP ${r.status}.` };", count: 2 },
  { file: 'admin.js', line: "throw new Error(body.error || `HTTP ${r.status}`);", count: 3 },
  { file: 'admin.js', line: "if (event.type !== 'mouseMoved') passNote(`Octo could not pass that on to Mornye's browser: ${mornyeSentence(error.message)}`);", count: 1 },
  { file: 'admin.js', line: "answer = { started: false, why: `Octo did not answer: ${error.message}` };", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(data.error || `HTTP ${r.status}`);", count: 6 },
  { file: 'admin.js', line: "if (status) status.textContent = `Could not load choices: ${err.message}`;", count: 1 },
  { file: 'admin.js', line: "rawError.textContent = `Could not load the settings file: ${e.message}`;", count: 1 },
  { file: 'admin.js', line: "rawError.textContent = e.message;", count: 1 },
  { file: 'admin.js', line: "rawError.textContent = err.message;", count: 1 },
  { file: 'admin.js', line: "rawError.textContent = `Not saved: ${err.message}`;", count: 1 },
  { file: 'admin.js', line: "if (loading) loading.innerHTML = stateBlock('error', `Could not load the values: ${e.message}`);", count: 1 },
  { file: 'admin.js', line: "const response = await api(`/api/admin/lastfm/radio${query}`); if (!response.ok) throw new Error(`HTTP ${response.status}`);", count: 2 },
  { file: 'admin.js', line: "} catch (error) { output.textContent = `Radio status unavailable: ${error.message}`; }", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) throw new Error(data.error || `HTTP ${response.status}`); toast(data.message || 'Radio history reset.'); await loadRadioStatus();", count: 3 },
  { file: 'admin.js', line: "} catch (error) { toast(`Reset failed: ${error.message}`, 'error'); } finally { button.disabled = false; }", count: 1 },
  { file: 'admin.js', line: "list.innerHTML = `<div class=\"radio-empty\">Scrobbling status unavailable: ${escapeHtml(e.message)}</div>`;", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error(d.error || `HTTP ${r.status}`);", count: 6 },
  { file: 'admin.js', line: "toast(`${verb} failed: ${e.message}`, 'error');", count: 1 },
  { file: 'admin.js', line: "box.textContent = `Check failed: ${e.message}`;", count: 1 },
  { file: 'admin.js', line: "box.textContent = 'Test failed: ' + (e?.message || 'unknown error');", count: 1 },
  { file: 'admin.js', line: "result.innerHTML = esc(data.error || 'Sign-in failed.');", count: 1 },
  { file: 'admin.js', line: "result.innerHTML = esc(data.error || `Browse failed (HTTP ${r.status}).`);", count: 3 },
  { file: 'admin.js', line: "result.textContent = 'Browse failed: ' + (e?.message || 'unknown error');", count: 1 },
  { file: 'admin.js', line: "if (result) result.textContent = 'Scan failed: ' + (e?.message || 'unknown error');", count: 1 },
  { file: 'admin.js', line: "list.innerHTML = stateBlock('error', `Couldn't load the log: ${e.message || 'error'}`);", count: 1 },
  { file: 'admin.js', line: "return { ok: r.ok, status: r.status, data, error: data?.error || `Octo answered ${r.status}.` };", count: 2 },
  { file: 'admin.js', line: "toast(`Couldn't clear the history: ${e.message}`, 'err');", count: 1 },
  { file: 'admin.js', line: "if (!body.path && !(body.artist && body.title)) {", count: 1 },
  { file: 'admin.js', line: "status.textContent = `Could not try it: ${e.message || 'error'}`;", count: 1 },
  { file: 'admin.js', line: "dlog.cache.set(cacheKey, { error: `Could not read the log: ${error.message}` });", count: 1 },
  { file: 'admin.js', line: "people = { error: `Could not read who is waiting: ${error.message}` };", count: 1 },
  { file: 'admin.js', line: "acqMenu.error.set(id, error.message === menu.none ? `Octo has nothing left to ${kind} for ${acqFor(label)}.` : error.message);", count: 2 },
  { file: 'admin.js', line: "out.innerHTML = stateBlock('error', `Couldn't search the fetched songs: ${e.message || 'error'}`);", count: 1 },
  { file: 'admin.js', line: ".catch(error => ({ error: error.message })),", count: 2 },
  { file: 'admin.js', line: "look.innerHTML = findTargetHead({ title: hint.title, artist: hint.artist }, hint) + stateBlock('error', error.message);", count: 1 },
  { file: 'admin.js', line: "finder.look = { ...finder.look, state: 'failed', error: error.message };", count: 1 },
  { file: 'admin.js', line: "setFindStatus(copyId, { kind: 'error', text: error.message });", count: 1 },
  { file: 'admin.js', line: "note(pick, error.message, 'error');", count: 1 },
  { file: 'admin.js', line: "return typeof body?.error === 'string' && body.error.trim() ? body.error : null;", count: 3 },
  { file: 'admin.js', line: "list.innerHTML = `<div class=\"notice notice-warn\">${escapeHtml(error.message)}</div>`;", count: 1 },
  { file: 'admin.js', line: "chartPeopleNote(body.error || 'Changed elsewhere just now; showing the latest.', 'error');", count: 1 },
  { file: 'admin.js', line: "chartPeopleNote(`Could not save: ${error.message}`, 'error');", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) throw new Error(body.error || body.title || `HTTP ${response.status}`);", count: 4 },
  { file: 'admin.js', line: "list.innerHTML = stateBlock('error', error.message);", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) { toast(body.error || `HTTP ${response.status}`, 'error'); return; }", count: 6 },
  { file: 'admin.js', line: "if (!response.ok) { toast(`HTTP ${response.status}`, 'error'); return; }", count: 2 },
  { file: 'admin.js', line: "} else line = info.error ? '' : 'Not checked yet.';", count: 1 },
  { file: 'admin.js', line: "if (info.enabled && info.error) line = `${line} ${info.error}`.trim();", count: 2 },
  { file: 'admin.js', line: ": info.error ? 'warn'", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) { toast(body.error || `HTTP ${response.status}`, 'error'); await loadUpdate(); return; }", count: 3 },
  { file: 'admin.js', line: "line.textContent = `Octo did not answer: ${e.message}`;", count: 1 },
  { file: 'admin.js', line: "note(document.getElementById('share-line'), e.message || 'Octo did not answer.', 'error');", count: 1 },
  { file: 'admin.js', line: "else note(button, body?.error || 'Octo did not answer.', 'error');", count: 1 },
  { file: 'admin.js', line: "const message = answer.message || answer.error || `HTTP ${response.status}`;", count: 2 },
  { file: 'admin.js', line: "impEl('imp-services').innerHTML = `<p class=\"set-info-d\">${esc(body?.error || 'Octo could not list the services. Reload the page to try again.')}</p>`;", count: 1 },
  { file: 'admin.js', line: "impShowResult({ error: answer.body.message || answer.body.error || `Octo answered HTTP ${answer.status}.` });", count: 3 },
  { file: 'admin.js', line: "impEl('imp-lists').innerHTML = stateBlock('error', error.message);", count: 1 },
  { file: 'admin.js', line: "if (!response.ok) { box.innerHTML = stateBlock('error', body.error || `HTTP ${response.status}`); return; }", count: 3 },
  { file: 'admin.js', line: "toast(answer.message || `HTTP ${response.status}`, response.ok ? 'ok' : 'error');", count: 2 },
  { file: 'admin.js', line: "body.innerHTML = stateBlock('error', data.error || 'Library health could not be read.');", count: 1 },
  { file: 'admin.js', line: "if (where) note(where, data.error || 'That did not work.', 'error');", count: 1 },
  { file: 'admin.js', line: "else showHealthResult(data.error || 'That did not work.', false);", count: 1 },
  { file: 'admin.js', line: "if (!ok) { box.innerHTML = stateBlock('error', data.error || 'The library could not be searched.'); return; }", count: 1 },
  { file: 'admin.js', line: "holder.innerHTML = `${stateBlock('error', data.error || 'The preview could not be made.')}${healthPreviewButtons(check, null)}`;", count: 1 },
  { file: 'admin.js', line: "if (holder && !holder.hidden) note(holder.querySelector('.health-preview-actions') || holder, data.error || 'That did not start.', 'error');", count: 1 },
  { file: 'admin.js', line: "else showHealthResult(data.error || 'That did not start.', false);", count: 1 },
  { file: 'admin.js', line: "if (!ok) { showHealthResult(data.error || 'Undo did not start.', false); return; }", count: 1 },
  { file: 'admin.js', line: "note(box.closest('.set-row') || box, `Not saved: ${data.error || 'the server said no'}`, 'error');", count: 1 },
  { file: 'admin.js', line: "if (!r.ok) throw new Error((await r.json().catch(() => ({}))).error || `HTTP ${r.status}`);", count: 2 },
  { file: 'admin.js', line: "box.replaceChildren(familyEl('p', { class: 'notice notice-error', role: 'alert' }, `Octo could not read the family: ${e.message}`));", count: 1 },
  { file: 'admin.js', line: "result.textContent = body.error || `HTTP ${r.status}`;", count: 3 },
  { file: 'crashes.js', line: "if (data && typeof data.error === 'string' && data.error) return data.error;", count: 6 },
  { file: 'crashes.js', line: "return `Octo could not load the crashes (error ${status}). Try Refresh.`;", count: 1 },
  { file: 'crashes.js', line: "return `Octo could not load the log (error ${status}). Try Refresh.`;", count: 1 },
  { file: 'listening.js', line: "reply = { ok: false, error: e && e.message };", count: 1 },
];

// The six ways engine text reaches a person. A hit is one match of one rule. Each pattern allows
// white space where a line may wrap, and the whole file is matched at once, so a wrapped chain
// (`err` on one line, `.message` on the next) is still one hit, on the line where it starts.
const RULES = [
  { id: 1, words: 'HTTP ${', pattern: /HTTP\s*\$\{/g },
  { id: 2, words: 'a status interpolated into text', pattern: /\$\{[^{}]*\bstatus\s*\}/g },
  { id: 3, words: 'body.title', pattern: /\bbody\s*\??\.\s*title\b/g },
  { id: 4, words: "a caught error's message", pattern: /\b(e|err|error|reason)\s*\??\.\s*message\b/g },
  { id: 5, words: "a body's error text", pattern: /\b(body|data|result|json|payload|info)\s*\??\.\s*error\b/g },
  { id: 6, words: 'statusText, String(error) or an error in a template', pattern: /statusText|String\(\s*(e|err|error)\s*\)|\$\{\s*(e|err|error|reason)\s*\}/g },
];

const OPT_OUT = /\/\/\s*error-words:\s*\S/;

// The lines of `text` the Errors block holds, markers included, or null when it has none.
function errorsBlock(text) {
  const lines = text.split('\n').map(line => line.trim());
  const start = lines.indexOf('// ── Errors');
  const end = lines.indexOf('// ── end Errors');
  if (start === -1 && end === -1) return null;
  assert.ok(start > 0 && end > start, 'the Errors block has its opening marker, then its closing one');
  return { first: start + 1, last: end + 1 };
}

// Every hit in one file, in file order: `{file, lineText, rule}`, where `lineText` is the whole
// trimmed line as written, the one the match starts on. A line that ends in
// `// error-words: <reason>` is left out, and so is everything inside the Errors block.
function collect(file, text) {
  const raw = text.split('\n');
  const stripped = stripComments(text);
  const block = errorsBlock(text);
  const hits = [];
  for (const rule of RULES) {
    let line = 1;
    let at = 0;
    for (const match of stripped.matchAll(rule.pattern)) {
      for (; at < match.index; at += 1) if (stripped[at] === '\n') line += 1;
      if (block && line >= block.first && line <= block.last) continue;
      if (OPT_OUT.test(raw[line - 1])) continue;
      hits.push({ file, lineText: raw[line - 1].trim(), rule: rule.id, line });
    }
  }
  return hits.sort((x, y) => x.line - y.line || x.rule - y.rule);
}

const FILES = ['admin.js', 'crashes.js', 'listening.js'];

test('no new engine text reaches a person: every hit is in the pending list, with its exact count', () => {
  const hits = FILES.flatMap(name => collect(name, read(name)));
  pendingCheck(hits, PENDING);
});

test('the lint scans enough: literals in the three files, the Errors block, and real file names', () => {
  const literals = FILES.reduce((sum, name) => sum + stringLiterals(read(name)).length, 0);
  atLeast('string literals scanned', literals, 3930);
  assert.ok(errorsBlock(read('admin.js')), 'admin.js has its Errors block');
  assert.ok(PENDING.every(entry => FILES.includes(entry.file)), 'every pending entry names one of the three files');
});

test('the seeded bad fixture reports exactly its hits, and leaves the opted-out line and the comment alone', () => {
  const hits = collect('errors-bad.js', readFixture('errors-bad.js'));
  assert.deepEqual(hits.map(h => [h.rule, h.lineText]), [
    [4, 'const a = e?.message;'],
    [5, 'const b = body.error;'],
    [6, 'const c = `Not saved: ${error}`;'],
    [6, 'const d = response.statusText;'],
    [1, "const f = 'https://ntfy.sh/x'; fail(`HTTP ${x}`);"],
    [2, 'const g = `Octo answered ${response.status}`;'],
    [3, 'const h = body.title;'],
    [6, 'const i = String(err);'],
    [4, 'const k = err'],
  ]);
});

test('a pending entry cannot absorb a new line, and a converted site cannot stay listed', () => {
  const hits = collect('errors-bad.js', readFixture('errors-bad.js'));
  const listed = hits.map(h => ({ file: h.file, line: h.lineText, count: 1 }));
  pendingCheck(hits, listed);
  assert.throws(() => pendingCheck(hits, listed.slice(1)), /unlisted hit/);
  assert.throws(() => pendingCheck(hits, [...listed, { file: 'errors-bad.js', line: 'gone();', count: 1 }]), /stale entry/);
});

// The Errors block of admin.js run in a vm, over a fake page.
function errorsWorld({ fetchImpl, signIn = async () => {} } = {}) {
  const source = read('admin.js');
  const start = source.indexOf('// ── Errors');
  const end = source.indexOf('// ── end Errors');
  assert.ok(start > 0 && end > start, 'the Errors block is in admin.js');
  const calls = { fetches: [], warned: [], signIns: 0, kicks: 0 };
  const context = vm.createContext({
    Headers,
    console: { warn: (...args) => calls.warned.push(args) },
    fetch: (url, options) => { calls.fetches.push({ url, options }); return fetchImpl(url, options, calls.fetches.length); },
    signInGate: async () => { calls.signIns += 1; await signIn(); },
    activityKick: () => { calls.kicks += 1; },
  });
  const api = vm.runInContext(`${source.slice(start, end)}\n({ NO_ANSWER, api, failure, serverWords, failureWords, peopleText });`, context);
  return { ...api, calls };
}

// A fake response: its body read once, as JSON, or failing to parse.
function answer(status, body) {
  const response = {
    status,
    ok: status >= 200 && status < 300,
    reads: 0,
    json: async () => {
      response.reads += 1;
      if (body === undefined) throw new SyntaxError('Unexpected token < in JSON');
      return body;
    },
  };
  return response;
}

test('peopleText accepts a plain sentence and drops a trailing HTTP note', () => {
  const { peopleText } = errorsWorld();
  assert.equal(peopleText('Pick a folder first.'), 'Pick a folder first.');
  assert.equal(peopleText('  Navidrome had an error (HTTP 500 Internal Server Error)  '), 'Navidrome had an error');
  assert.equal(peopleText('x'.repeat(400)), 'x'.repeat(400));
});

test('peopleText refuses engine text, the wrong kind of value, and too much or too little', () => {
  const { peopleText } = errorsWorld();
  for (const text of [
    'HTTP 500',
    'Octo answered HTTP 502 Bad Gateway',
    '500 Internal Server Error',
    'Unhandled Exception: boom',
    'thread main panicked at src/x.rs',
    'at Foo.bar(file.js:1)',
    'reqwest::Error { kind: Request }',
    'error sending request for url',
    'Permission denied (os error 13)',
    'No such file or directory',
    'invalid JSON: expected value',
    'empty body',
    '{"error":"x"}',
    '<html>Bad gateway</html>',
    '[1,2]',
    '',
    '   ',
    'x'.repeat(401),
    null,
    undefined,
    42,
    { error: 'x' },
  ]) assert.equal(peopleText(text), false, JSON.stringify(text));
});

test('failure uses the server\'s own sentence, reads the body once, and keeps the status', async () => {
  const { failure } = errorsWorld();
  const response = answer(409, { error: 'Pick a folder first.' });
  const error = await failure(response, 'Not saved.');
  assert.equal(error.message, 'Pick a folder first.');
  assert.equal(error.people, true);
  assert.equal(error.status, 409);
  assert.equal(error.noAnswer, undefined);
  assert.equal(response.reads, 1);
});

test('failure falls back for engine text, a JSON body with no sentence, and never reads the title', async () => {
  const { failure } = errorsWorld();
  for (const body of [
    { error: 'HTTP 500' },
    { error: 'Permission denied (os error 13)' },
    { error: 'at Foo.bar(x)' },
    { error: '{"nested":true}' },
    { error: 'x'.repeat(401) },
    { error: 7 },
    { title: 'Bad Request', status: 400 },
    { title: 'Pick a folder first.' },
    {},
    [],
    'text',
  ]) {
    const error = await failure(answer(500, body), 'Not saved. Try again.');
    assert.equal(error.message, 'Not saved. Try again.', JSON.stringify(body));
    assert.equal(error.people, true);
    assert.equal(error.noAnswer, undefined);
  }
});

test('failure reads a 502, 503 or 504 with no JSON body as no answer, and a 500 with none as the fallback', async () => {
  const { failure, failureWords, NO_ANSWER } = errorsWorld();
  for (const status of [502, 503, 504]) {
    const error = await failure(answer(status, undefined), 'Not saved.');
    assert.equal(error.noAnswer, true);
    assert.equal(error.status, status);
    assert.equal(failureWords(error, 'Not saved.'), NO_ANSWER);
  }
  const plain = await failure(answer(500, undefined), 'Not saved.');
  assert.equal(plain.noAnswer, undefined);
  assert.equal(plain.message, 'Not saved.');
  const json503 = await failure(answer(503, { error: 'Navidrome is restarting.' }), 'Not saved.');
  assert.equal(json503.noAnswer, undefined);
  assert.equal(json503.message, 'Navidrome is restarting.');
});

test('serverWords gives the sentence or the fallback, and never the title', () => {
  const { serverWords } = errorsWorld();
  assert.equal(serverWords({ error: 'Nothing to save.' }, 'F'), 'Nothing to save.');
  assert.equal(serverWords({ error: 'HTTP 404' }, 'F'), 'F');
  assert.equal(serverWords({ title: 'Not Found' }, 'F'), 'F');
  assert.equal(serverWords(null, 'F'), 'F');
  assert.equal(serverWords(undefined, 'F'), 'F');
});

test('failureWords says the people words, nothing for a cancelled call, NO_ANSWER for none, else the fallback', async () => {
  const { failure, failureWords, NO_ANSWER, calls } = errorsWorld();
  assert.equal(failureWords(await failure(answer(400, { error: 'Pick one.' }), 'F'), 'F'), 'Pick one.');
  assert.equal(failureWords(Object.assign(new Error('The operation was aborted'), { aborted: true }), 'F'), '');
  assert.equal(failureWords(Object.assign(new TypeError('Failed to fetch'), { noAnswer: true }), 'F'), NO_ANSWER);
  assert.equal(failureWords(new TypeError('x is not a function'), 'Not saved.'), 'Not saved.');
  assert.equal(failureWords(undefined, 'Not saved.'), 'Not saved.');
  assert.equal(failureWords('plain text', 'Not saved.'), 'Not saved.');
  assert.equal(NO_ANSWER, "Octo didn't answer. If it's restarting, wait a moment and try again.");
  assert.equal(calls.warned.length, 6, 'each caught error goes to the console');
});

test('api marks a call nothing answered as noAnswer, and a cancelled one as aborted', async () => {
  const down = errorsWorld({ fetchImpl: async () => { throw new TypeError('Failed to fetch'); } });
  await assert.rejects(down.api('/api/admin/status'), error => error.noAnswer === true && error.aborted === undefined && error instanceof TypeError);
  const cancelled = errorsWorld({ fetchImpl: async () => { throw Object.assign(new Error('The operation was aborted'), { name: 'AbortError' }); } });
  await assert.rejects(cancelled.api('/api/admin/status'), error => error.aborted === true && error.noAnswer === undefined);
});

test('api still sends the write header, asks for sign-in on a 401 and sends the call again', async () => {
  const signInBody = { signIn: true };
  const world = errorsWorld({
    fetchImpl: async (url, options, n) => (n === 1
      ? { status: 401, ok: false, clone: () => ({ json: async () => signInBody }) }
      : { status: 200, ok: true }),
  });
  const response = await world.api('/api/admin/settings', { method: 'POST', body: '{}' });
  assert.equal(response.status, 200);
  assert.equal(world.calls.signIns, 1);
  assert.equal(world.calls.fetches.length, 2);
  assert.equal(world.calls.fetches[0].options.headers.get('X-Octo-Admin'), '1');
  assert.equal(world.calls.kicks, 1);
  const get = errorsWorld({ fetchImpl: async () => ({ status: 200, ok: true }) });
  await get.api('/api/admin/status');
  assert.equal(get.calls.fetches[0].options.headers.get('X-Octo-Admin'), null);
});

test('a call nothing answers after the sign-in is marked noAnswer too', async () => {
  const world = errorsWorld({
    fetchImpl: async (url, options, n) => {
      if (n === 1) return { status: 401, ok: false, clone: () => ({ json: async () => ({ signIn: true }) }) };
      throw new TypeError('Failed to fetch');
    },
  });
  await assert.rejects(world.api('/api/admin/settings'), error => error.noAnswer === true);
  assert.equal(world.calls.signIns, 1);
});

// loadSettings up to the point it reads the settings, over the Errors block.
function settingsWorld(fetchImpl) {
  const source = read('admin.js');
  const start = source.indexOf('async function loadSettings()');
  const stop = source.indexOf('  currentSettings = await r.json();', start);
  const constStart = source.indexOf('const SETTINGS_UNREADABLE');
  assert.ok(constStart > 0 && start > constStart && stop > start, 'loadSettings and its fallback are in admin.js');
  const shown = [];
  const world = errorsWorld({ fetchImpl });
  const context = vm.createContext({
    api: world.api,
    failure: world.failure,
    failureWords: world.failureWords,
    setSettingsAvailable: (ok, words) => shown.push([ok, words]),
    console: { warn() {} },
  });
  vm.runInContext(`${source.slice(constStart, source.indexOf('\n', constStart))}\n${source.slice(start, stop)}\n}\nthis.loadSettings = loadSettings;`, context);
  return { loadSettings: context.loadSettings, shown, NO_ANSWER: world.NO_ANSWER };
}

test('loadSettings shows the fixed words for a refusal, the server\'s sentence when it has one, and NO_ANSWER for none', async () => {
  const unreadable = "Octo couldn't read its settings. Reload the page to try again.";
  const refused = settingsWorld(async () => ({ status: 500, ok: false, json: async () => ({ error: 'HTTP 500' }) }));
  await refused.loadSettings();
  assert.deepEqual(refused.shown, [[false, unreadable]]);
  const worded = settingsWorld(async () => ({ status: 503, ok: false, json: async () => ({ error: 'Octo is still starting.' }) }));
  await worded.loadSettings();
  assert.deepEqual(worded.shown, [[false, 'Octo is still starting.']]);
  const down = settingsWorld(async () => { throw new TypeError('Failed to fetch'); });
  await down.loadSettings();
  assert.deepEqual(down.shown, [[false, down.NO_ANSWER]]);
  const cancelled = settingsWorld(async () => { throw Object.assign(new Error('aborted'), { name: 'AbortError' }); });
  await cancelled.loadSettings();
  assert.deepEqual(cancelled.shown, [[false, unreadable]]);
  for (const text of [unreadable, down.NO_ANSWER]) assert.ok(!/HTTP|\(.*\)/.test(text), 'no engine words');
});

test('parityError and lyricsError speak through failure, and keep working for their callers', async () => {
  const source = read('admin.js');
  const parity = source.slice(source.indexOf('const PARITY_FALLBACK'), source.indexOf('// "3:07" from seconds.'));
  const lyrics = source.slice(source.indexOf('const LYRICS_FALLBACK'), source.indexOf('// ---- Better lyrics'));
  assert.ok(parity.includes('async function parityError(response, fallback = PARITY_FALLBACK)'), 'parityError keeps its one-argument calls');
  assert.ok(lyrics.includes('async function lyricsError(response)'), 'lyricsError keeps its call');
  {
    const world = errorsWorld();
    const context = vm.createContext({ failure: world.failure, failureWords: world.failureWords, console: { warn() {} } });
    vm.runInContext(`${parity}\n${lyrics}\nthis.parityError = parityError; this.lyricsError = lyricsError;`, context);
    assert.equal(await context.parityError(answer(400, { error: 'Pick a folder first.' })), 'Pick a folder first.');
    assert.equal(await context.parityError(answer(500, { title: 'Internal Server Error' })), "Octo couldn't do that. Try again in a moment.");
    assert.equal(await context.parityError(answer(500, { error: 'HTTP 500' }), 'Own words.'), 'Own words.');
    assert.equal(await context.parityError(answer(502, undefined)), world.NO_ANSWER);
    assert.equal(await context.lyricsError(answer(404, { error: 'No lyrics here.' })), 'No lyrics here.');
    assert.equal(await context.lyricsError(answer(500, undefined)), "Couldn't reach the lyrics sources. Try again in a moment.");
    assert.equal(await context.lyricsError(answer(500, { error: 'HTTP 500' })), "Couldn't reach the lyrics sources. Try again in a moment.");
  }
});
