// The Family pages that stand alone (sign in, join, sign in on this device): no strip kept for a
// scrollbar, and Octo's mark and name in line with the words under them at every width.
//   node --test wwwroot/admin/tests/family_solo_layout.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const css = read('../../family/family.css').replace(/\/\*[\s\S]*?\*\//g, '');
const adminCss = read('../admin.css');
const familySrc = read('../../family/family.js');

function declarations(selector, source = css) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  return [...source.matchAll(new RegExp(`(?:^|[}\\n])\\s*${escaped}\\s*\\{([^}]*)\\}`, 'g'))].map(m => m[1]);
}

test('only the pages that stand alone give back the space kept for a scrollbar', () => {
  assert.match(adminCss, /html \{[^}]*scrollbar-gutter: stable/);
  const rules = [...css.matchAll(/([^{}]+)\{[^{}]*scrollbar-gutter:\s*([^;}]+)/g)].map(m => [m[1].trim(), m[2].trim()]);
  assert.deepEqual(rules, [['html:has(.fam-center, .fam-join-shell)', 'auto']]);
  for (const page of ['join.html', 'signin.html']) {
    assert.match(read(`../../family/${page}`), /class="fam-join-shell"/, page);
  }
  assert.equal(familySrc.match(/fam-center/g).length, 1);
  assert.match(familySrc, /function renderSignIn[\s\S]*class: 'fam-center'/);
  assert.doesNotMatch(read('../../family/index.html'), /fam-center|fam-join-shell/);
});

test("the dashboard's folded sidebar never hides or centers the name on those pages", () => {
  assert.match(adminCss, /\.sidebar-brand-text \{ display: none; \}/);
  assert.match(declarations('.fam-solo-brand')[0], /justify-content: flex-start/);
  assert.match(declarations('.fam-solo-brand .sidebar-brand-text')[0], /display: flex/);
});

test("Octo's mark starts where the words under it do", () => {
  assert.match(declarations('.fam-solo-brand')[0], /--mark-inset: 9px/);
  assert.deepEqual(
    declarations('.fam-solo > .fam-solo-brand').map(d => d.trim()),
    [
      'padding-left: calc(var(--s-page) + 1px - var(--mark-inset));',
      'padding-left: calc(var(--s-xl) + 1px - var(--mark-inset));',
    ],
  );
  assert.match(declarations('.fam-join-shell > .fam-solo-brand')[0], /margin-left: calc\(-1 \* var\(--mark-inset\)\)/);
});

test("a gap above a line inside a card outranks the card's own paragraph spacing", () => {
  assert.match(declarations('.info-card p', adminCss)[0], /margin:/);
  assert.match(declarations('.fam-gap, .info-card .fam-gap')[0], /margin-top: var\(--s-l\)/);
});
