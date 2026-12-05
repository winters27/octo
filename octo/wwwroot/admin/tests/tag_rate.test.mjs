// Runs admin.js's tag check rate (ensureTagRateChoice) and the tag check's line and buttons against
// a select like the one on Library health and answers shaped like the server's.
//
//   node --test octo/wwwroot/admin/tests/tag_rate.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function cut(text, from, to, name) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in ${name}, before ${to}`);
  return text.slice(start, end);
}

const ERRORS = cut(source, '// ── Errors', '// ── end Errors', 'admin.js');
const TAG = cut(source, 'function tagCheckWords(t, here = false) {', 'async function tagCheckToggle(button) {', 'admin.js');
const FORM = cut(html, '<form data-section="library-actions-tags" class="set-card" id="health-tag-check">', '</form>', 'index.html');
const HEALTH_PANE = cut(html, '<section data-pane="health">', '<section data-pane="libraryactions">', 'index.html');

function respond(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: name => (String(name).toLowerCase() === 'content-type' && body !== undefined ? 'application/json' : null) },
    json: async () => { if (body === undefined) throw new SyntaxError('Unexpected end of JSON input'); return body; },
    text: async () => (body === undefined ? '' : JSON.stringify(body)),
    clone() { return respond(status, body); },
  };
}

// A select as a browser keeps it: setting a value with no option selects nothing.
function select(choices) {
  const options = choices.map(([value, textContent]) => ({ value, textContent }));
  let chosen = '';
  return {
    options,
    get value() { return chosen; },
    set value(next) { chosen = options.some(option => option.value === String(next)) ? String(next) : ''; },
    insertBefore(option, after) { options.splice(after ? options.indexOf(after) : options.length, 0, option); },
  };
}

function tagPage(rate) {
  const status = { textContent: '' };
  const label = { textContent: '' };
  const toggle = { dataset: {}, disabled: false, querySelector: () => label };
  const notes = [];
  const els = { 'f-tag-check-rate': rate, 'tag-check-status': status, 'tag-check-toggle': toggle };
  const context = {
    console,
    document: { getElementById: id => els[id] ?? null, createElement: () => ({ value: '', textContent: '' }) },
    healthPlural: (n, one) => `${n} ${n === 1 ? one : `${one}s`}`,
    healthPaneOpen: () => false,
    loadHealth: () => {},
    note: (anchor, text, kind = 'ok') => notes.push({ anchor, text, kind }),
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  vm.runInContext(TAG, context);
  return { context, status, toggle, notes };
}

const CHOICES = [['0', 'Off'], ['30', '30 an hour'], ['60', '60 an hour'], ['120', '120 an hour']];

test('the rate is a choice of Off, 30, 60 and 120 an hour, in a Tag check card on Library health', () => {
  const options = [...FORM.matchAll(/<option value="(\d+)">([^<]+)<\/option>/g)].map(match => [match[1], match[2]]);
  assert.deepEqual(options, CHOICES);
  assert.match(FORM, /<select class="set-input" id="f-tag-check-rate" name="LibraryActions\.TagCheckPerHour" data-number="true">/);
  assert.ok(HEALTH_PANE.includes('<div class="set-section" data-spot="tag-check">'));
  assert.ok(HEALTH_PANE.includes('id="health-tag-check"'));
  assert.equal(html.split('name="LibraryActions.TagCheckPerHour"').length, 2, 'one control for the setting');
});

test('a saved rate that is not a choice gets one of its own, in order, and Undo returns to it', () => {
  const rate = select(CHOICES);
  const { context } = tagPage(rate);
  rate.value = '45';
  assert.equal(rate.value, '', 'with no choice for it, the saved 45 would select nothing');

  context.ensureTagRateChoice(45);
  assert.deepEqual(rate.options.map(option => [option.value, option.textContent]),
    [['0', 'Off'], ['30', '30 an hour'], ['45', '45 an hour'], ['60', '60 an hour'], ['120', '120 an hour']]);
  rate.value = '45';
  assert.equal(rate.value, '45');

  rate.value = '60';
  context.ensureTagRateChoice(45);
  assert.equal(rate.options.length, 5, 'no second 45');
  rate.value = '45';
  assert.equal(rate.value, '45');

  for (const odd of [-1, 361, 2.5, 'x', undefined]) context.ensureTagRateChoice(odd);
  assert.equal(rate.options.length, 5);
});

test('the choice is added before the fill, before an Undo restores, and a save reloads the tag check', () => {
  assert.match(source, /ensureKeepDaysChoice\(currentSettings\?\.Listening\?\.KeepDays\);\r?\n {2}ensureTagRateChoice\(currentSettings\?\.LibraryActions\?\.TagCheckPerHour\);/);
  assert.match(source, /function revertForm\(form\) \{\r?\n {2}if \(form\.querySelector\('\[name="LibraryActions\.TagCheckPerHour"\]'\)\) ensureTagRateChoice\(currentSettings\?\.LibraryActions\?\.TagCheckPerHour\);/);
  assert.ok(source.includes("if (form.dataset.section === 'library-actions-tags') setTimeout(loadTagCheck, 700);"));
});

test('the tag check line leaves out where the findings are, and shows the server\'s words or a fallback', async () => {
  const { context, status, toggle, notes } = tagPage(select(CHOICES));
  context.api = async () => respond(200, { tagCheck: { line: 'Checking.', found: 3, sure: 2, perHour: 60, paused: false, state: 'Running' } });
  await context.loadTagCheck();
  assert.equal(status.textContent, 'Checking.');
  assert.equal(toggle.disabled, false);

  context.api = async () => respond(500);
  await context.loadTagCheck();
  assert.equal(status.textContent, 'Octo could not read the tag check. Try again.');

  const refusal = 'Set how many songs an hour to check under Tag check, on this page, first.';
  context.api = async () => respond(409, { error: refusal });
  const button = { disabled: false };
  await context.tagCheckPost(button, '/api/admin/health/tags/start', 'Carrying on.');
  assert.deepEqual([notes[0].anchor, notes[0].text, notes[0].kind], [button, refusal, 'error']);
  assert.equal(button.disabled, false);

  context.api = async () => respond(500);
  await context.tagCheckPost(button, '/api/admin/health/tags/start', 'Carrying on.');
  assert.deepEqual([notes[1].text, notes[1].kind], ['Octo could not change the tag check. Try again.', 'error']);
});
