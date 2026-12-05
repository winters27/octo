// Runs admin.js's Library health banner (renderHealth) and the Library health error lines against
// reports and answers shaped like the server's.
//
//   node --test octo/wwwroot/admin/tests/health_gate.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js, before ${to}`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors', '// ── end Errors');
const RENDER = between('function renderHealth() {', '// The check picked from the menu, or the first with findings once it has none left.');
const FIND = between('async function versionFind(query) {', 'async function versionCheckNow(');
const HEALTH = between("// Library health: the Octo app's checks and fixes, worked out on the server", '// Family: the page and its entry, hidden only on a server that has no Family');

const esc = text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const element = () => ({ hidden: true, innerHTML: '', textContent: '' });

// The banner as renderHealth draws it for a clean report with these permissions.
function gateFor(can) {
  const els = { 'health-body': element(), 'health-overview': element(), 'health-gate': element() };
  const context = {
    console,
    healthReport: { overview: 'Your library.', clean: true, allClear: 'All clear.', checks: [], can },
    healthPendingSpot: null,
    document: { getElementById: id => els[id] ?? null },
    esc,
    relTime: () => 'now',
    stateBlock: (kind, text) => `[${kind}] ${text}`,
    requestAnimationFrame: fn => fn(),
    showSpot: () => {},
  };
  vm.createContext(context);
  vm.runInContext(RENDER, context);
  context.renderHealth();
  return els['health-gate'];
}

test('the banner shows the server\'s words alone, with no "listed either way" and no link', () => {
  const gate = gateFor({ remove: false, edit: false, why: 'Only a Navidrome admin can fix these <here>.' });
  assert.equal(gate.hidden, false);
  assert.equal(gate.innerHTML, '<span>Only a Navidrome admin can fix these &lt;here&gt;.</span>');
});

test('the Open Library actions link shows only when the words name Library actions', () => {
  const gate = gateFor({ why: 'Turn on Library actions to fix these.' });
  assert.equal(gate.hidden, false);
  assert.ok(gate.innerHTML.startsWith('<span>Turn on Library actions to fix these.</span>'));
  assert.ok(gate.innerHTML.endsWith('data-open-tab="libraryactions">Open Library actions</button>'));
});

test('on default settings the report gives no why, so no banner shows', () => {
  // The Dashboard policy's can.*: every fix offered, nothing to say about who may fix.
  assert.equal(gateFor({ remove: true, edit: true, joinAlbums: true, addCover: true, upgrade: true, lookUp: true }).hidden, true);
  assert.equal(gateFor(undefined).hidden, true);
});

test('a version search that fails shows the server\'s words, or a fallback that says what to do', async () => {
  const box = element();
  let answer = null;
  const context = {
    console,
    document: { getElementById: id => (id === 'version-find-results' ? box : null) },
    stateBlock: (kind, text) => `[${kind}] ${text}`,
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  context.healthCall = async () => answer;
  vm.runInContext(FIND, context);

  answer = { ok: false, status: 500, data: {} };
  await context.versionFind('teardrop');
  assert.equal(box.innerHTML, "[error] Couldn't do that. Try again in a moment.");

  answer = { ok: false, status: 409, data: { error: 'Navidrome is reading your library. Try again in a minute.' } };
  await context.versionFind('teardrop');
  assert.equal(box.innerHTML, '[error] Navidrome is reading your library. Try again in a minute.');

  answer = { ok: false, status: 500, data: { error: 'HTTP 500 Internal Server Error' } };
  await context.versionFind('teardrop');
  assert.equal(box.innerHTML, "[error] Couldn't do that. Try again in a moment.");
});

test('no Library health line shows data.error raw, and no answer reads as NO_ANSWER', () => {
  const code = HEALTH.split('\n').filter(line => !line.trim().startsWith('//')).join('\n');
  assert.doesNotMatch(code, /\bdata\??\.error\b/);
  assert.ok(code.includes('data: { error: NO_ANSWER }'), "healthCall's catch answers NO_ANSWER");
  const fallbacks = code.match(/serverWords\(data, "Couldn't do that\. Try again in a moment\."\)/g) || [];
  assert.ok(fallbacks.length >= 7, `the seven Library health sites use the fallback (found ${fallbacks.length})`);
  assert.ok(code.includes(`serverWords(data, "Couldn't load Library health. Try Refresh.")`));
});
