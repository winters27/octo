// The About page's update card with automatic checks off (renderUpdate and startUpdate in
// admin.js), run in a vm against answers built from the update.json contract fixture: Check for
// updates stays, the line says what a check by hand found, a failed check says why, and a refused
// Update now shows the server's words.
//
//   node --test octo/wwwroot/admin/tests/update_off.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const FIXTURE = JSON.parse(readFileSync(new URL('./fixtures/contract/update.json', import.meta.url), 'utf8'));

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors\n', '// ── end Errors\n');
const ESCAPE = between('function escapeHtml(s) {', 'function relTime(iso) {');
const GLOBALS = between('let updateInfo = null;', '// Release notes are Markdown');
const HELPERS = between('function updateRunActive(', '// Opens About');
const CARD = between('// A long path breaks once', 'async function loadUpdate(');
const START = between('async function startUpdate() {', "document.getElementById('update-now')?.addEventListener('click', startUpdate);");

const IDS = [
  'update-line', 'update-now', 'update-helper-old', 'update-helper-old-where', 'update-reinstall-command',
  'update-notes', 'update-check', 'update-steps', 'update-log', 'update-manual', 'update-manual-where',
  'update-native-steps', 'update-native-all', 'update-command-row', 'update-command', 'update-image-line',
  'update-helper-hint', 'update-native-fine', 'update-image-command', 'update-banner', 'update-banner-text',
  'update-banner-go', 'update-dot',
];

const NEWEST = { tag: '2026.11.20', name: '2026.11.20', notes: '', url: 'https://github.com/winters27/octo/releases/tag/2026.11.20' };
const RUNNING = { tag: '2026.11.16', name: '2026.11.16', notes: '', url: 'https://github.com/winters27/octo/releases/tag/2026.11.16' };
const NO_ANSWER = "Octo didn't answer. If it's restarting, wait a moment and try again.";

// update.json with every field renderUpdate reads set here: automatic checks off, nobody has
// checked by hand, nothing known yet, and a current helper on a Docker host.
function answer(extra = {}) {
  return {
    ...FIXTURE,
    enabled: false,
    askedByHand: false,
    repo: 'winters27/octo',
    running: '2026.11.16',
    latest: null,
    newer: [],
    updateAvailable: false,
    standing: 'behind',
    checkedUtc: null,
    error: null,
    helper: { installed: true, version: '3', mode: 'git', outdated: false, dir: '/opt/octo' },
    reinstallCommand: 'scripts/updater/install-updater.sh',
    pending: false,
    pendingId: null,
    unanswered: null,
    run: null,
    command: 'git fetch --tags && docker compose up -d',
    imageCommand: 'docker compose pull octo && docker compose up -d octo',
    install: 'docker',
    native: null,
    ...extra,
  };
}

function element() {
  const classes = new Set();
  return {
    hidden: false,
    disabled: false,
    innerHTML: '',
    textContent: '',
    className: '',
    classList: { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c) },
  };
}

const reply = (status, body) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

function world() {
  const byId = Object.fromEntries(IDS.map(id => [id, element()]));
  const calls = { toast: [], loadUpdate: 0 };
  const context = {
    console: { warn() {} },
    document: { getElementById: id => byId[id] ?? null, querySelector: () => null, querySelectorAll: () => [] },
    localStorage: { getItem: () => null },
    relTime: () => 'just now',
    requestAnimationFrame: () => 0,
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  vm.runInContext(ESCAPE + GLOBALS + HELPERS + CARD + START, context);
  Object.assign(context, {
    toast: (words, tone) => calls.toast.push([words, tone]),
    loadUpdate: async () => { calls.loadUpdate += 1; },
    askConfirm: async () => true,
  });
  const show = info => vm.runInContext(`updateInfo = ${JSON.stringify(info)}; renderUpdate();`, context);
  return { context, calls, byId, show };
}

test('checks off and nobody has checked: Check for updates is on the card, and the line says it looks once', () => {
  const w = world();
  w.show(answer());
  assert.equal(w.byId['update-check'].hidden, false);
  assert.equal(w.byId['update-check'].disabled, false);
  assert.equal(w.byId['update-line'].textContent, 'Automatic checks are off. Check for updates looks once.');
  assert.equal(w.byId['update-dot'].className, 'status-dot off');
  assert.equal(w.byId['update-now'].hidden, true);
});

test('checks off after a check by hand: the usual line, then that checks are off', () => {
  const w = world();
  w.show(answer({ askedByHand: true, latest: NEWEST, newer: [{ tag: NEWEST.tag }], updateAvailable: true }));
  assert.equal(w.byId['update-line'].textContent, 'Octo 2026.11.20 is out. Automatic checks are off.');
  assert.equal(w.byId['update-now'].hidden, false, 'Update now follows updateAvailable');
  assert.equal(w.byId['update-dot'].className, 'status-dot new');
  assert.equal(w.byId['update-check'].hidden, false);

  w.show(answer({ askedByHand: true, latest: RUNNING, standing: 'current', checkedUtc: '2026-12-01T10:00:00Z' }));
  assert.equal(w.byId['update-line'].textContent, 'Up to date, checked just now. Automatic checks are off.');
  assert.equal(w.byId['update-dot'].className, 'status-dot ok');
});

test('a failed check by hand says why, in words a person can act on', () => {
  const w = world();
  w.show(answer({ askedByHand: true, error: "GitHub didn't answer in time. Try again in a few minutes." }));
  assert.equal(w.byId['update-line'].textContent, "GitHub didn't answer in time. Try again in a few minutes. Automatic checks are off.");
  assert.equal(w.byId['update-dot'].className, 'status-dot warn');

  w.show(answer({ askedByHand: true, error: 'error sending request for url (https://api.github.com/repos/winters27/octo/releases)' }));
  assert.equal(w.byId['update-line'].textContent, "Couldn't check for updates. Try again in a moment. Automatic checks are off.");

  w.show(answer({ askedByHand: false, error: "GitHub didn't answer in time. Try again in a few minutes." }));
  assert.equal(w.byId['update-line'].textContent, 'Automatic checks are off. Check for updates looks once.', 'an old error waits for a check by hand');
});

test('with checks on, the line and the error read as before', () => {
  const w = world();
  w.show(answer({ enabled: true, error: "GitHub didn't answer in time. Try again in a few minutes." }));
  assert.equal(w.byId['update-line'].textContent, "GitHub didn't answer in time. Try again in a few minutes.");
  assert.equal(w.byId['update-dot'].className, 'status-dot warn');
});

test("a refused Update now shows the server's words, the fallback for engine text, or the no-answer words", async () => {
  const cases = [
    [reply(409, { error: 'Press Check for updates first, so Octo knows which release is newest.' }), 'Press Check for updates first, so Octo knows which release is newest.'],
    [reply(502, { error: 'HTTP 502 Bad Gateway' }), 'Octo could not start the update. Try again.'],
    [Object.assign(new Error('Failed to fetch'), { noAnswer: true }), NO_ANSWER],
  ];
  for (const [next, words] of cases) {
    const w = world();
    w.show(answer({ askedByHand: true, latest: NEWEST, newer: [{ tag: NEWEST.tag }], updateAvailable: true }));
    w.context.api = async () => { if (next instanceof Error) throw next; return next; };
    await w.context.startUpdate();
    assert.deepEqual(w.calls.toast, [[words, 'error']]);
    assert.equal(w.calls.loadUpdate, 1);
  }
});
