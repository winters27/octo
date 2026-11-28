// Runs the words of a Library health check page (the part of admin.js from the comment before
// `healthWhyNot` to `healthSection`) over reports the server could send.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const start = source.indexOf('// Who can fix a check, and why a fix is not offered here');
const end = source.indexOf('function healthSection(check) {');
assert.ok(start > 0 && end > start, 'the words block is in admin.js');
const block = source.slice(start, end);

function load(can = {}) {
  const context = {
    healthReport: { can },
    esc: text => String(text).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;'),
  };
  vm.createContext(context);
  vm.runInContext(`${block}\nglobalThis.whyNot = healthWhyNot; globalThis.words = healthWords;`, context);
  return context;
}

const OWNER = "Only your server's owner can fix these copies, from Library health in the Octo app or on Octo's dashboard.";
const BLOCKED = "To fix these copies here, open Library actions on Octo's dashboard and turn on the Delete action.";

test('the server says who can fix a check, and nothing is said when a fix is offered', () => {
  const page = load({ remove: false });
  const check = { check: 'duplicates', whoCanFix: BLOCKED, handLine: 'By hand: Remove the others.' };
  assert.equal(page.whyNot(check, { all: null }), BLOCKED);
  assert.equal(page.whyNot(check, { all: 'Fix 3 songs' }), '');
});

test('the banner already says what it says, so the check says nothing of it', () => {
  const page = load({ why: 'To fix things here, open Library actions on Octo\'s dashboard and turn library actions on.' });
  assert.equal(page.whyNot({ check: 'noYear', whoCanFix: null }, { all: null }), '');
});

test('the lines that are the page\'s own stay', () => {
  const page = load({ edit: true });
  assert.equal(
    page.whyNot({ check: 'noYear', fixAllLabel: null, whoCanFix: null }, { all: null }),
    'No song here has an album that agrees on it, so they can only be looked up.'
  );
  assert.equal(page.whyNot({ check: 'tags', noneSure: 'None of these is sure.' }, { all: null }), 'None of these is sure.');
});

test('a check page says what to do, who can fix it and the hand edit, each on its own line', () => {
  const page = load();
  const check = { fixMeaning: 'Keeps the best copy.', advice: 'Remove the others.', handLine: 'By hand: Remove the others.' };
  const refused = page.words(check, false, OWNER);
  assert.equal(
    refused,
    `<div class="set-info-d hw-who">${OWNER}</div><div class="set-info-d hw-hand">By hand: Remove the others.</div>`
  );
  // A fixable check says only what the fix does here; its hand line closes the card instead.
  const fixable = page.words(check, true, '');
  assert.equal(fixable, '<div class="set-info-d">Keeps the best copy.</div>');
});

test('a hand line that is a card\'s only content reads as the answer, not as a footnote', () => {
  const page = load();
  assert.equal(
    page.words({ handLine: 'By hand: Remove the others.' }, false, ''),
    '<div class="set-info-d">By hand: Remove the others.</div>'
  );
});

test('on a fixable check the hand line follows the notes and closes the card as the alternative', () => {
  const sectionStart = source.indexOf('function healthSection(check) {');
  const sectionEnd = source.indexOf('\n}\n', sectionStart) + 3;
  const context = {
    healthReport: { can: {} },
    esc: text => String(text),
    icon: () => '',
    healthFixes: () => ({ all: 'Fix 3 songs', lookUp: null, busy: false }),
    healthKeepRatedRow: () => '',
    healthItems: () => '',
    healthTagCheckRow: () => '',
    healthVersionSection: () => '',
  };
  vm.createContext(context);
  vm.runInContext(`${block}\n${source.slice(sectionStart, sectionEnd)}\nglobalThis.section = healthSection;`, context);
  const shown = context.section({
    check: 'duplicates', title: 'Second copies', countLabel: '3 songs', meaning: 'Same song twice.',
    fixMeaning: 'Keeps the best copy.', handLine: 'By hand: Remove the others.',
  });
  const more = shown.indexOf('Every fix below shows what it changes first');
  const holder = shown.indexOf('id="health-preview-duplicates"');
  const hand = shown.indexOf('<div class="set-row health-hand-row"><div class="set-info-d hw-hand">By hand: Remove the others.</div></div>');
  assert.ok(more > 0 && holder > more && hand > holder, shown);
  assert.equal(shown.split('By hand: Remove the others.').length - 1, 1, 'said once');
});

test('a refusal under Library actions links to them, and a page with no hand line keeps its advice', () => {
  const page = load();
  const withLink = page.words({ handLine: 'By hand: x' }, false, BLOCKED);
  assert.match(withLink, /data-open-tab="libraryactions">Open Library actions<\/button>/);
  assert.doesNotMatch(page.words({ handLine: 'By hand: x' }, false, 'This server cannot look covers up.'), /button/);
  // The server's own tag check has no hand line: its advice is what the page says.
  assert.equal(
    page.words({ advice: 'Change the tags <b>in</b> your tagger.' }, false, ''),
    '<div class="set-info-d">Change the tags &lt;b&gt;in&lt;/b&gt; your tagger.</div>'
  );
});
