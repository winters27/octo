// Runs admin.js's `loadQualityUpgrade` against scripted fakes of the page and the admin API: the
// routine words of the weekly upgrade stay on its status line, and what stopped it goes in the
// warning under the row.
//
//   node --test octo/wwwroot/admin/tests/quality_upgrade.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const start = source.indexOf('// ── Weekly upgrade');
const end = source.indexOf('// ── end Weekly upgrade', start);
assert.ok(start > 0 && end > start, 'loadQualityUpgrade is in admin.js');
const block = source.slice(start, end);
const valueStart = source.indexOf('function noticeValue(');
const valueBlock = valueStart > 0 ? source.slice(valueStart, source.indexOf('\n}\n', valueStart) + 3) : '';

const FAILED = "Octo could not read your library from Navidrome. Navidrome had an error. Check Navidrome's own log, then try again.";

// The warning: its words, or the parts put into it.
function warning() {
  let text = '';
  let parts = [];
  return {
    hidden: true,
    get textContent() { return text; },
    set textContent(words) { text = words; parts = []; },
    get parts() { return parts; },
    replaceChildren(...next) { parts = next; text = ''; },
  };
}

// The status line: the text of what was put into it, a hidden button reading as nothing.
function statusLine() {
  return {
    textContent: '',
    replaceChildren(...parts) {
      this.textContent = parts.map(part => (typeof part === 'string' ? part : part.hidden ? '' : part.textContent)).join('');
    },
  };
}

function page(answer) {
  const status = statusLine();
  const reason = warning();
  const fix = { hidden: true, textContent: '', dataset: {} };
  const rehearsing = { hidden: true };
  const context = {
    document: {
      getElementById: id => ({
        'quality-upgrade-status': status,
        'quality-upgrade-reason': reason,
        'quality-upgrade-fix': fix,
        'quality-upgrade-rehearsing': rehearsing,
      }[id] ?? null),
      createElement: tag => ({ tag, className: '', textContent: '' }),
    },
    api: async () => answer(),
  };
  vm.createContext(context);
  vm.runInContext(valueBlock, context);
  vm.runInContext(block, context);
  return { context, status, reason };
}
const says = body => () => ({ ok: true, json: async () => body });

test('what stopped the upgrade is a warning of its own, not part of the status line', async () => {
  const body = { perWeek: 5, off: null, lastRunUtc: '2026-11-27T12:00:00Z', lastOutcome: 'Applied', nextDueUtc: '2026-11-28T12:00:00Z', reason: FAILED };
  const { context, status, reason } = page(says(body));
  await context.loadQualityUpgrade();
  assert.equal(reason.hidden, false);
  assert.equal(reason.textContent, FAILED);
  assert.ok(status.textContent.startsWith('Last ran ') && status.textContent.includes('(upgraded).'));
  assert.ok(!status.textContent.includes('Navidrome'), status.textContent);
});

test('a setting the warning asks for stands whole on a line of its own, under the words', async () => {
  const reasons = [
    [
      'Octo could not read your library from Navidrome. Navidrome cannot list more than 50,000 songs for Octo. Set ND_DEVOFFSETOPTIMIZE=1073741824 on it.',
      'Octo could not read your library from Navidrome. Navidrome cannot list more than 50,000 songs for Octo. Set this on it:',
      'ND_DEVOFFSETOPTIMIZE=1073741824',
    ],
    [
      "Navidrome's list kept changing while Octo read it. Octo tries again later; setting ND_DEVOFFSETOPTIMIZE=1073741824 on Navidrome lets Octo read it in an order that changes less.",
      "Navidrome's list kept changing while Octo read it. Octo tries again later; setting this on Navidrome lets Octo read it in an order that changes less:",
      'ND_DEVOFFSETOPTIMIZE=1073741824',
    ],
    ['Set ND_SCANNER_2=off.', 'Set this:', 'ND_SCANNER_2=off'],
    ['It stopped. ND_A=1 is missing.', 'It stopped. This is missing:', 'ND_A=1'],
  ];
  for (const [words, line, value] of reasons) {
    const { context, reason } = page(says({ perWeek: 5, reason: words }));
    await context.loadQualityUpgrade();
    assert.equal(reason.hidden, false);
    const [shown, code, ...none] = reason.parts;
    assert.equal(shown, line);
    assert.equal(code?.tag, 'code');
    assert.equal(code.className, 'notice-value');
    assert.equal(code.textContent, value);
    assert.deepEqual(none, []);
  }
});

test('ordinary words with an equals sign stay words', async () => {
  for (const words of [
    'The rate is kbps=320 now.',
    'Navidrome said Error=timeout.',
    'x=1 and A=b do not match.',
    'HTTP = 500 from Navidrome.',
    'Read http://navidrome/rest?SIZE=500 first.',
    'It answered ERROR= and nothing more.',
    'myND_VALUE=1 is not a setting.',
  ]) {
    const { context, reason } = page(says({ perWeek: 5, reason: words }));
    await context.loadQualityUpgrade();
    assert.equal(reason.textContent, words);
    assert.deepEqual(reason.parts, [], words);
  }
});

test('the warning goes once nothing stops the upgrade, or its answer cannot be read', async () => {
  for (const answer of [says({ perWeek: 5, reason: null }), () => ({ ok: false }), () => { throw new Error('offline'); }]) {
    const { context, reason } = page(answer);
    reason.hidden = false;
    reason.textContent = FAILED;
    await context.loadQualityUpgrade();
    assert.equal(reason.hidden, true);
    assert.equal(reason.textContent, '');
  }
});

test('the warning sits under the upgrade row as a warning band', () => {
  assert.match(
    html,
    /id="quality-upgrade-status"[^>]*><\/div><\/div>\s*<input [^>]*UpgradePerWeek[^>]*>\s*<\/div>\s*<div class="notice notice-warn" id="quality-upgrade-reason" role="status" hidden><\/div>/,
  );
});
