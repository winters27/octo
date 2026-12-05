// Runs admin.js's weekly upgrade block against a fake page and the Rust-owned quality-upgrade
// answer: why it is not running carries a button to the page that fixes it, what stopped a run
// is a warning of its own, rehearsal has its own line, and the card reloads when its page opens
// and after a Library actions save.
//
//   node --test octo/wwwroot/admin/tests/weekly_upgrade.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const fixture = JSON.parse(readFileSync(new URL('./fixtures/contract/quality-upgrade.json', import.meta.url), 'utf8'));

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}
const block = slice('// ── Weekly upgrade', '// ── end Weekly upgrade');

// The answer for one case: the fixture's shape with this case's fields.
const answer = fields => ({
  ...fixture, perWeek: 5, off: null, offTab: null, reason: null, rehearsing: false,
  lastRunUtc: null, lastOutcome: null, nextDueUtc: null, ...fields,
});

function element() {
  return {
    hidden: true, textContent: '', dataset: {}, parts: [],
    replaceChildren(...parts) {
      this.parts = parts;
      this.textContent = parts.map(part => (typeof part === 'string' ? part : part.hidden ? '' : part.textContent)).join('');
    },
  };
}

function page(body, { withFix = true, withRehearsing = true, sidebar = {}, resolve = null } = {}) {
  const status = element();
  const reason = element();
  const fix = withFix ? element() : null;
  const rehearsing = withRehearsing ? element() : null;
  const asked = [];
  const context = {
    document: {
      getElementById: id => ({
        'quality-upgrade-status': status,
        'quality-upgrade-reason': reason,
        'quality-upgrade-fix': fix,
        'quality-upgrade-rehearsing': rehearsing,
      }[id] ?? null),
      querySelector: selector => {
        const pane = /data-tab="([^"]+)"/.exec(selector)?.[1];
        return pane && sidebar[pane] ? { textContent: ` ${sidebar[pane]} ` } : null;
      },
      createElement: tag => ({ tag, className: '', textContent: '' }),
    },
    noticeValue: value => ({ tag: 'code', className: 'notice-value', textContent: value }),
    api: async url => { asked.push(url); return { ok: true, json: async () => body }; },
  };
  if (resolve) context.resolveTab = resolve;
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, status, reason, fix, rehearsing, asked };
}

test('quality-upgrade.json carries the fields the card reads', () => {
  for (const key of ['perWeek', 'off', 'offTab', 'reason', 'rehearsing']) assert.ok(Object.hasOwn(fixture, key), key);
});

test('(a) why it is off, then a button to the page that fixes it, inside the status line', async () => {
  const off = 'Library actions are off. The weekly upgrade runs only while they are on.';
  const { context, status, reason, fix } = page(answer({ off, offTab: 'libraryactions/library-actions-enable' }));
  await context.loadQualityUpgrade();
  assert.deepEqual(status.parts, [`Not running: ${off}`, ' ', fix]);
  assert.equal(fix.hidden, false);
  assert.equal(fix.textContent, 'Open Library actions');
  assert.equal(fix.dataset.openTab, 'libraryactions/library-actions-enable');
  assert.equal(reason.hidden, true);
});

test('(a) the button words follow the tab', async () => {
  const cases = [
    ['soulseek', 'Open Soulseek'],
    ['lidarr', 'Open Lidarr'],
    ['libraryactions/library-actions-users', 'Open Library actions'],
    ['subsonic/navidrome-admin', 'Open Music server'],
  ];
  for (const [tab, label] of cases) {
    const { context, fix } = page(answer({ off: 'Off for a reason.', offTab: tab }));
    await context.loadQualityUpgrade();
    assert.equal(fix.textContent, label, tab);
  }
  const named = page(answer({ off: 'Off for a reason.', offTab: 'radio/sound-analysis' }), {
    resolve: () => ({ pane: 'radio', spot: 'sound-analysis' }), sidebar: { radio: 'Radio' },
  });
  await named.context.loadQualityUpgrade();
  assert.equal(named.fix.textContent, 'Open Radio');
  const nowhere = page(answer({ off: 'Off for a reason.', offTab: 'gone' }), { resolve: () => null });
  await nowhere.context.loadQualityUpgrade();
  assert.equal(nowhere.fix.hidden, true);
  assert.equal(nowhere.status.textContent, 'Not running: Off for a reason.');
});

test('(b) what stopped a run alone is the warning, with no button', async () => {
  const words = "Octo could not read your library from Navidrome. Navidrome had an error. Check Navidrome's own log, then try again.";
  const { context, status, reason, fix } = page(answer({ reason: words }));
  await context.loadQualityUpgrade();
  assert.equal(reason.hidden, false);
  assert.equal(reason.textContent, words);
  assert.equal(fix.hidden, true);
  assert.equal(status.textContent, '');
  assert.deepEqual(status.parts, [fix]);
});

test('(c) both show, each in its own place', async () => {
  const { context, status, reason, fix } = page(answer({
    off: 'Nobody is on the Library actions allowed list, so the weekly upgrade has no one to act for.',
    offTab: 'libraryactions/library-actions-users',
    reason: 'Navidrome had an error.',
    lastRunUtc: '2026-11-27T12:00:00Z', lastOutcome: 'Applied',
  }));
  await context.loadQualityUpgrade();
  assert.equal(status.parts[0], 'Not running: Nobody is on the Library actions allowed list, so the weekly upgrade has no one to act for.');
  assert.equal(status.parts[2], fix);
  assert.ok(status.textContent.includes('Last ran ') && status.textContent.endsWith('(upgraded).'), status.textContent);
  assert.equal(fix.hidden, false);
  assert.equal(reason.hidden, false);
  assert.equal(reason.textContent, 'Navidrome had an error.');
});

test('a week of 0 shows no off words and no button', async () => {
  const { context, status, fix } = page(answer({ perWeek: 0, off: 'Off.' }));
  await context.loadQualityUpgrade();
  assert.equal(status.textContent, '');
  assert.equal(fix.hidden, true);
});

test('(d) rehearsal has its own line, shown only while the run rehearses', async () => {
  const on = page(answer({ rehearsing: true }));
  await on.context.loadQualityUpgrade();
  assert.equal(on.rehearsing.hidden, false);
  const off = page(answer({ rehearsing: false }));
  off.rehearsing.hidden = false;
  await off.context.loadQualityUpgrade();
  assert.equal(off.rehearsing.hidden, true);
});

test('the button stays in the status line, hidden, once there is nothing to fix', async () => {
  let body = answer({ off: 'Off for a reason.', offTab: 'lidarr' });
  const built = page(body);
  built.context.api = async () => ({ ok: true, json: async () => body });
  await built.context.loadQualityUpgrade();
  assert.equal(built.fix.hidden, false);
  body = answer({ nextDueUtc: '2026-11-28T12:00:00Z' });
  await built.context.loadQualityUpgrade();
  assert.equal(built.fix.hidden, true);
  assert.equal(built.fix.dataset.openTab, undefined);
  assert.equal(built.status.parts.at(-1), built.fix);
});

test('without the button or the rehearsal line on the page, the words still draw', async () => {
  const { context, status } = page(answer({ off: 'Off for a reason.', offTab: 'lidarr', rehearsing: true }), { withFix: false, withRehearsing: false });
  await context.loadQualityUpgrade();
  assert.equal(status.textContent, 'Not running: Off for a reason.');
});

test('(e) opening Better quality and a Library actions save both read the card again', async () => {
  const built = page(answer({}));
  // activateTab's body: from its declaration to the next top-level function.
  const from = source.indexOf('function activateTab(');
  assert.ok(from > 0, 'activateTab is in admin.js');
  const next = source.slice(from + 1).search(/\n(async )?function /);
  const activate = next < 0 ? source.slice(from) : source.slice(from, from + 1 + next);
  const opens = /\n\s*(if \(name === 'lossy' && typeof loadQualityUpgrade === 'function'\) loadQualityUpgrade\(\);)/.exec(activate);
  assert.ok(opens, 'activateTab reloads the weekly upgrade on the lossy pane');
  built.context.name = 'lossy';
  vm.runInContext(opens[1], built.context);
  await Promise.resolve();
  assert.deepEqual(built.asked, ['/api/admin/quality-upgrade']);
  built.context.name = 'health';
  vm.runInContext(opens[1], built.context);
  await Promise.resolve();
  assert.equal(built.asked.length, 1);

  const saving = slice('// ── Saving', '// ── end Saving');
  const lines = saving.split('\n').map(line => line.trim()).filter(line => line.includes('setTimeout(loadQualityUpgrade, 700)'));
  assert.equal(lines.length, 1, 'saveForm schedules the reload once');
  for (const [section, scheduled] of [['library-actions-review', true], ['library-actions-upgrade', true], ['downloads', false]]) {
    const timers = [];
    const context = { form: { dataset: { section } }, setTimeout: (fn, ms) => timers.push([fn, ms]), loadQualityUpgrade: built.context.loadQualityUpgrade };
    vm.createContext(context);
    vm.runInContext(lines[0], context);
    assert.deepEqual(timers.map(([fn, ms]) => [fn === built.context.loadQualityUpgrade, ms]), scheduled ? [[true, 700]] : [], section);
  }
});
