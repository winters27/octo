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
  const words = JSON.parse(read('../../i18n/family/en.json')).strings;
  assert.match(signIn, /F\.t\('family\.signin\.who'\)/);
  assert.match(words['family.signin.who'], /the password from their invite link\. The owner uses the server admin sign-in\./);
  assert.match(signIn, /if \(reply\.status === 401\) pass\.value = '';/, 'a server that did not answer keeps what was typed');
  const join = read('../../family/join.js');
  assert.equal(join.match(/autocomplete: 'new-password', minlength: 8, required: true/g).length, 2);
  assert.match(join, /F\.t\('family\.join\.login_help'\)/);
  assert.equal(words['family.join.login_help'], 'Your username and this password are your login for Octo and any other music app.');
});

test("a gap above a line inside a card outranks the card's own paragraph spacing", () => {
  assert.match(declarations('.info-card p', adminCss)[0], /margin:/);
  assert.match(declarations('.fam-gap, .info-card .fam-gap')[0], /margin-top: var\(--s-l\)/);
});

// Every rule as [@media, selector, declarations], whatever order its properties came in.
function rules(source) {
  const out = [];
  for (const part of source.matchAll(/(@media[^{]+)\{((?:[^{}]*\{[^{}]*\})*[^{}]*)\}|([^{}@]+)\{([^{}]*)\}/g)) {
    const [, media, inside, selector, own] = part;
    const blocks = media ? [...inside.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(m => [m[1], m[2]]) : [[selector, own]];
    for (const [names, body] of blocks) {
      const set = Object.fromEntries(body.split(';').map(d => d.split(/:(.*)/s).map(s => s?.trim())).filter(d => d[1]));
      for (const name of names.split(',')) out.push([media?.trim() ?? '', name.trim(), set]);
    }
  }
  return out;
}

const asWide = /(^|\s)100(%|vw|dvw|svw)$/;

// What a rule takes sideways when it is as wide as its place and has a side margin as well.
function tooWide({ width, 'min-width': min, 'flex-basis': basis, flex, margin, 'margin-left': left, 'margin-right': right }) {
  const full = [width, min, basis, flex].some(value => value && asWide.test(value));
  const parts = margin ? margin.replace(/calc\((?:[^()]|\([^()]*\))*\)|var\([^()]*\)/g, 'x').split(/\s+/) : [];
  const sides = [left, right, parts[1] ?? parts[0], parts[3] ?? parts[1] ?? parts[0]];
  return full && sides.some(side => side && !/^(0(px)?|auto)$/.test(side));
}

test('nothing on the Family pages is as wide as the page with a margin beside it, so nothing runs off a phone', () => {
  assert.equal(tooWide({ 'margin-left': '52px', 'flex-basis': '100%' }), true);
  assert.equal(tooWide({ margin: '0 12px', width: '100%' }), true);
  assert.equal(tooWide({ 'margin-left': '52px', flex: '1 1 calc(100% - 52px)' }), false);
  assert.equal(tooWide({ margin: '12px auto 0', width: '100%' }), false);
  for (const source of [css, lookCss]) {
    const found = rules(source);
    assert.ok(found.length > 50, `${found.length} rules read`);
    for (const [media, selector, set] of found) {
      const before = media ? found.filter(([at, name]) => !at && name === selector).map(rule => rule[2]) : [];
      assert.equal(tooWide(Object.assign({}, ...before, set)), false, `${selector} ${media}`);
    }
  }
  const header = rules(css).filter(([media, selector]) => /max-width: 760px/.test(media) && selector.startsWith('.page-header'));
  assert.deepEqual(header.map(([, selector, set]) => [selector, set['flex-wrap'] ?? set.flex]), [
    ['.page-header:has(> .fam-head-actions)', 'wrap'],
    ['.page-header > .fam-head-actions', '1 1 calc(100% - 52px)'],
  ]);
});

test("a member's More menu hangs from its row on a phone, never from the button, so it can't open off the side", () => {
  const phone = Object.fromEntries(rules(css).filter(([media, selector]) => /max-width: 760px/.test(media) && /fam-more/.test(selector))
    .map(([, selector, set]) => [selector, set]));
  assert.equal(phone['.fam-actions:has(> .fam-more)'].position, 'relative');
  assert.equal(phone['.fam-actions > .fam-more'].position, 'static');
  const menu = phone['.fam-actions > .fam-more > .fam-more-menu'];
  assert.deepEqual([menu.left, menu.right, menu['max-width']], ['var(--s-xl)', 'auto', 'calc(100% - var(--s-xl))']);
});
