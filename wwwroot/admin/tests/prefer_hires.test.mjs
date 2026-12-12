// Prefer higher-resolution audio (Soulseek.PreferHigherResolution): one restart switch in the
// Searching and downloading card, right after Preferred file type, with words a person reads
// and none of the vocabulary needles.
//
//   node --test octo/wwwroot/admin/tests/prefer_hires.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { scanHtml } from './lib/vocab_scan.mjs';

const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

const start = html.indexOf('<form data-section="soulseek-search"');
const end = html.indexOf('</form>', start);
const card = html.slice(start, end);
const inputs = [...html.matchAll(/<input[^>]*name="Soulseek\.PreferHigherResolution"[^>]*>/g)];

// The set-row holding the switch.
function rowOf(text, at) {
  const open = text.lastIndexOf('<div class="set-row">', at);
  const close = text.indexOf('</label>\n            </div>', at);
  return text.slice(open, close);
}

test('the switch is on the page once, in the Searching and downloading card', () => {
  assert.equal(inputs.length, 1);
  assert.ok(start > 0 && end > start, 'the Searching card is in index.html');
  assert.ok(card.includes('name="Soulseek.PreferHigherResolution"'));
  assert.ok(card.indexOf('name="Soulseek.PreferredExtension"') < card.indexOf('name="Soulseek.PreferHigherResolution"'), 'after Preferred file type');
});

test('it is a checkbox switch that asks for a restart, with a clear label', () => {
  const tag = inputs[0][0];
  assert.ok(tag.includes('type="checkbox"'), tag);
  assert.ok(tag.includes('data-restart="true"'), tag);
  assert.ok(tag.includes('data-restart-label="Prefer higher-resolution audio"'), tag);
  const id = /\bid="([^"]+)"/.exec(tag)?.[1];
  assert.ok(id, 'the switch has an id');
  assert.ok(html.includes(`<label class="set-info-t" for="${id}">Prefer higher-resolution audio</label>`), 'the row title names it');
});

test('the row explains both choices and the fallback', () => {
  const row = rowOf(card, card.indexOf('name="Soulseek.PreferHigherResolution"'));
  const d = /<div class="set-info-d">([^<]*)<\/div>/.exec(row)?.[1] ?? '';
  const more = /<div class="set-info-more">([^<]*)<\/div>/.exec(row)?.[1] ?? '';
  assert.ok(/16-bit, 44\.1 kHz/.test(d) && /24-bit/.test(d), d);
  assert.ok(/24-bit or above 48 kHz go first, then copies that do not say, then CD quality/.test(d), 'On names the ranking order');
  assert.ok(/larger file/.test(more) && /CD quality/.test(more), more);
  assert.ok(/flac/.test(more), 'More says which file types carry the quality');
  assert.ok(!/—/.test(row), 'no em dash');
});

test('the row holds none of the vocabulary needles', () => {
  const row = rowOf(card, card.indexOf('name="Soulseek.PreferHigherResolution"'));
  assert.deepEqual(scanHtml(row).map(hit => `${hit.needle}: ${hit.text}`), []);
  assert.ok(!/lossless/i.test(row));
});
