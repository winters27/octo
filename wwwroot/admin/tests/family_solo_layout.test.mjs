// The Family pages that stand alone (sign in, join, sign in on this device): all three are drawn in
// the sign-ins' one look, with no strip kept for a scrollbar, and keep nothing of the old card.
//   node --test wwwroot/admin/tests/family_solo_layout.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const css = read('../../family/family.css').replace(/\/\*[\s\S]*?\*\//g, '');
const lookCss = read('../../brand/signin.css').replace(/\/\*[\s\S]*?\*\//g, '');
const adminCss = read('../admin.css');
const familySrc = read('../../family/family.js');

function declarations(selector, source = css) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  return [...source.matchAll(new RegExp(`(?:^|[}\\n])\\s*${escaped}\\s*\\{([^}]*)\\}`, 'g'))].map(m => m[1]);
}

test('only a page in the sign-in look gives back the space kept for a scrollbar', () => {
  assert.match(adminCss, /html \{[^}]*scrollbar-gutter: stable/);
  assert.doesNotMatch(css, /scrollbar-gutter/);
  assert.match(declarations('html:has(.hz:not([hidden]))', lookCss)[0], /scrollbar-gutter: auto/);
  for (const page of ['join.html', 'signin.html']) {
    assert.match(read(`../../family/${page}`), /<div class="hz[ "]/, page);
  }
  assert.match(familySrc, /function renderSignIn[\s\S]*?class: 'hz' \}[\s\S]*?\n  \}/);
  assert.doesNotMatch(read('../../family/index.html'), /class="hz/);
});

test('nothing of the old sign-in card is left', () => {
  const sources = [css, familySrc, ...['join.js', 'signin.js', 'join.html', 'signin.html'].map(name => read(`../../family/${name}`))];
  for (const source of sources) {
    assert.doesNotMatch(source, /fam-center|fam-solo|fam-join-shell|fam-join-head|fam-progress|fam-signin-steps/);
  }
});

test('the Family sign-in keeps its ids and what a password manager needs', () => {
  const signIn = familySrc.slice(familySrc.indexOf('function renderSignIn('), familySrc.indexOf('// ── You: Overview'));
  assert.match(signIn, /id: 'username', name: 'username', autocomplete: 'username'/);
  assert.match(signIn, /id: 'password', name: 'password', type: 'password', autocomplete: 'current-password'/);
  assert.match(signIn, /the password from their invite link\. The owner uses the server admin sign-in\./);
  assert.match(signIn, /if \(reply\.status === 401\) pass\.value = '';/, 'a server that did not answer keeps what was typed');
  const join = read('../../family/join.js');
  assert.equal(join.match(/autocomplete: 'new-password', minlength: 8, required: true/g).length, 2);
  assert.match(join, /Your username and this password are your login for Octo and any other music app\./);
});

test("a gap above a line inside a card outranks the card's own paragraph spacing", () => {
  assert.match(declarations('.info-card p', adminCss)[0], /margin:/);
  assert.match(declarations('.fam-gap, .info-card .fam-gap')[0], /margin-top: var\(--s-l\)/);
});
