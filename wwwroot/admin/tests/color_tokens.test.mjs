// Text colors come from tokens, and each reads at 4.5:1 on the brightest lit glass the dashboard
// draws. The surface is the lightest real one measured on the status hero and the update banner.
//
//   node --test wwwroot/admin/tests/color_tokens.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8');
const css = read('admin.css');
const listening = read('listening.css');
const BRIGHTEST = [74, 82, 88];

const channel = v => { const s = v / 255; return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; };
const luminance = ([r, g, b]) => 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b);
const contrast = (a, b) => { const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x); return (hi + 0.05) / (lo + 0.05); };
const hex = value => [1, 3, 5].map(i => parseInt(value.slice(i, i + 2), 16));
const token = name => css.match(new RegExp(`--${name}:\\s*([^;]+);`))[1].trim();

test('no text color is a loose hex: the ink tokens carry them', () => {
  for (const loose of ['#ff7b72', '#ff9a8f', '#7ee38d', '#ffbf66', '#ff8a80', '#0c0c0d']) {
    assert.ok(!css.includes(loose) && !listening.includes(loose), loose);
  }
});

test('error, warning and good ink read at 4.5:1 on the brightest glass', () => {
  for (const name of ['bad-ink', 'warn-ink', 'good-ink']) {
    const ratio = contrast(hex(token(name)), BRIGHTEST);
    assert.ok(ratio >= 4.5, `${name} is ${ratio.toFixed(2)}:1`);
  }
});

test('white words read at 4.5:1 on the red button, held or not, and on the red count', () => {
  for (const name of ['destructive', 'destructive-hover']) {
    const ratio = contrast([255, 255, 255], hex(token(name)));
    assert.ok(ratio >= 4.5, `${name} is ${ratio.toFixed(2)}:1`);
  }
  assert.match(css, /\.btn-primary\.btn-destructive \{ background: var\(--destructive\); color: #fff; \}/);
  assert.match(css, /\.sidebar-nav-badge\.bad\s+\{ display: inline-block; background: var\(--destructive\); color: #fff; \}/);
});

test('with nothing running, the work pill does not follow the scroll over the page', () => {
  assert.match(css, /\.admin-work-pill-wrap:has\(\.admin-work-pill\.is-idle\[aria-expanded="false"\]\) \{\s*position: relative;\s*top: 0;/);
});

test('a row left out in Octo mode takes the line under it along', () => {
  assert.match(css, /\.set-card > :not\(\[hidden\]\):not\(\[data-manage-hidden\]\):not\(\[type="hidden"\]\) ~ :not\(\[type="hidden"\]\) \{ border-top:/);
});

test('muted words read at 4.5:1 on the brightest glass', () => {
  const alpha = Number(token('text-muted').match(/([\d.]+)\)$/)[1]);
  const shown = BRIGHTEST.map(v => Math.round(255 * alpha + v * (1 - alpha)));
  const ratio = contrast(shown, BRIGHTEST);
  assert.ok(ratio >= 4.5, `text-muted is ${ratio.toFixed(2)}:1`);
});

test('a held row keeps its words readable: it is not dimmed by opacity', () => {
  assert.ok(!/\.is-held \.set-info\s*\{[^}]*opacity/.test(css));
  assert.match(css, /\.is-held \.set-info-t, \.is-held \.set-info-d \{ color: var\(--text-muted\); \}/);
});
