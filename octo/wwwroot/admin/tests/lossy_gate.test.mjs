// Runs admin.js's Better quality block on a fake page with the upgrades answers of the
// Rust-owned fixture: a closed gate shows the server's words and one button per page that fixes
// it, an open gate shows nothing, and the pace line prints the top-level why.
//
//   node --test octo/wwwroot/admin/tests/lossy_gate.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { esc, lossyPage, songs } from './lib/lossy_page.mjs';

const fixture = JSON.parse(readFileSync(new URL('./fixtures/contract/upgrades.json', import.meta.url), 'utf8'));
// One answer, or one answer per case.
const answers = fixture.gate ? [fixture] : Object.values(fixture).filter(value => value && typeof value === 'object' && value.gate);
const closedAnswer = answers.find(answer => answer.gate.open === false);
const openAnswer = answers.find(answer => answer.gate.open === true);

// The answer as the page gets it, with fields the fixture may hold as "<any>" made concrete.
const view = answer => ({ ...answer, jobs: [], plan: ['Soulseek'], soulseek: null, source: 'Soulseek', why: 'Two run at a time.' });

function drawn(answer) {
  const page = lossyPage();
  page.lossy.rows = songs(1);
  page.lossy.picked.add('s0');
  page.lossy.view = answer;
  page.run('renderLossy()');
  return page;
}

test('upgrades.json holds a closed gate with fix tabs and an open gate', () => {
  assert.ok(closedAnswer, 'upgrades.json has an answer whose gate.open is false');
  assert.ok(openAnswer, 'upgrades.json has an answer whose gate.open is true');
  assert.ok(Array.isArray(closedAnswer.gate.fixTabs) && closedAnswer.gate.fixTabs.length > 0, 'the closed gate names its fixes');
});

test('a closed gate shows its words and one button per fix tab, and Find stays off', () => {
  const answer = view(closedAnswer);
  const { byId } = drawn(answer);
  const gate = byId('lossy-gate');
  assert.equal(gate.hidden, false);
  const buttons = answer.gate.fixTabs
    .map(fix => ` <button type="button" class="link-button" data-open-tab="${esc(fix.tab)}">${esc(fix.label)}</button>`).join('');
  assert.equal(gate.innerHTML, `${esc(answer.gate.why)}${buttons}`);
  assert.equal(byId('lossy-go').disabled, true);
});

test('an open gate shows no banner, even with Library actions off', () => {
  const answer = view({ ...openAnswer, gate: { ...openAnswer.gate, enabled: false, allowed: false, betterQuality: false, dryRun: true } });
  const { byId } = drawn(answer);
  assert.equal(byId('lossy-gate').hidden, true);
  assert.equal(byId('lossy-go').disabled, false);
});

test('the pace line prints the top-level why after the source', () => {
  const { byId } = drawn(view(openAnswer));
  assert.equal(byId('lossy-source').textContent, 'Copies come from Soulseek. Two run at a time.');
  assert.equal(byId('lossy-source').hidden, false);
});

test('not signed in, the gate asks for the sign-in and offers no button', () => {
  const { byId } = drawn(null);
  assert.equal(byId('lossy-gate').innerHTML, 'Sign in with your Navidrome admin account to use this page.');
});

test('the queue line shows one badge per state that has songs, and hides when there are none', () => {
  const page = lossyPage();
  page.lossy.view = { ...view(openAnswer), jobs: [{ id: 'a', state: 'working' }, { id: 'b', state: 'upgraded' }, { id: 'c', state: 'upgraded' }] };
  page.run('renderLossy()');
  assert.equal(page.byId('lossy-queue').hidden, false);
  assert.equal(page.byId('lossy-queue').innerHTML, '<span class="dl-badge state">1 running</span><span class="dl-badge good">2 upgraded</span>');
  page.lossy.view = view(openAnswer);
  page.run('renderLossy()');
  assert.equal(page.byId('lossy-queue').hidden, true);
});
