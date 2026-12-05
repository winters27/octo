// The Your library and System pages and their code, read as the words people see: none of the old
// words, no bold inside a page's descriptions, and nothing about rehearsal or what a fix "would
// do" on Library health or in Recently removed.
//
//   node --test octo/wwwroot/admin/tests/area3_words.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast, stringLiterals, stripComments, visibleText } from './lib/source_text.mjs';
import { area3Slices } from './lib/area3_ranges.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const html = read('../index.html');
const admin = read('../admin.js');
const crashes = read('../crashes.js');

const PANES = ['health', 'lossy', 'tags', 'covers', 'lyrics', 'libraryactions', 'raw', 'about', 'crashes'];

// Words these pages no longer use, each with the pattern that finds it.
const OLD_WORDS = [
  ['lossless', /lossless/i],
  ['quarantine', /quarantin/i],
  ['dry run', /dry[ -]run/i],
  ['soft cover', /soft covers?\b/i],
  ['Soft under', /soft under/i],
  ['centre', /\bcentre\b/i],
  ['catalogue', /catalogue/i],
  ['YouTube shim', /youtube shim/i],
];
// A fix started on the dashboard acts for real, so these never show on Library health.
const REAL_ONLY = [
  ['rehears', /rehears/i],
  ['would do', /would do/i],
];
const READ_ATTRIBUTES = new Set(['title', 'aria-label', 'placeholder', 'alt', 'data-restart-label']);
const DESCRIPTION = /<div class="set-info-d(?:\s[^"]*)?"[^>]*>((?:(?!<\/div>)[\s\S])*)<\/div>/g;

function paneHtml(pane) {
  const start = html.indexOf(`<section data-pane="${pane}"`);
  const end = html.indexOf('</section>', start);
  assert.ok(start > 0 && end > start, `the ${pane} pane is in index.html`);
  return html.slice(start, end);
}

// A literal that is code, not words: an id, one lowercase token, a path, an address or a selector.
function codeShaped(text) {
  return /^[a-z0-9]+(-[a-z0-9]+)+$/.test(text)
    || /^[a-z][a-zA-Z0-9_]*$/.test(text)
    || /^(\/|#|\.\/|http)/.test(text)
    || /^[.#[]/.test(text)
    || text.includes('[data-');
}

// Markup inside a literal keeps only the attribute values people read.
function wordsOf(text) {
  if (!text.includes('<')) return text;
  return text.replace(/([\w:-]+)\s*=\s*"[^"]*"/g, (whole, name) => (READ_ATTRIBUTES.has(name) ? whole : name));
}

// Every string literal of the area 3 ranges of admin.js and of crashes.js that is not code.
function areaLiterals() {
  return [...area3Slices(admin), { name: 'crashes.js', text: crashes }].flatMap(({ name, text }) =>
    stringLiterals(stripComments(text))
      .filter(item => !codeShaped(item.text))
      .map(item => ({ where: name, raw: item.raw, words: wordsOf(item.text) })));
}

function oldWords(where, text) {
  const hits = OLD_WORDS.filter(([, pattern]) => pattern.test(text)).map(([name]) => `${where}: "${text.trim()}" holds ${name}`);
  if (text.trim() === 'Track' || /<th\b[^>]*>\s*Track\s*<\/th>/.test(text)) hits.push(`${where}: a "Track" column header`);
  return hits;
}

test('the Your library and System pages show none of the old words', () => {
  const items = PANES.flatMap(pane => visibleText(paneHtml(pane)).map(item => ({ where: pane, text: item.text })));
  atLeast('visible texts on the area 3 pages', items, 30);
  assert.deepEqual(items.flatMap(({ where, text }) => oldWords(where, text)), []);
});

test('the code of those pages holds none of the old words', () => {
  const items = areaLiterals();
  atLeast('string literals in area 3 code', items, 30);
  assert.deepEqual(items.flatMap(({ where, words }) => oldWords(where, words)), []);
});

test('no description on those pages holds bold text', () => {
  const descriptions = PANES.flatMap(pane => [...paneHtml(pane).matchAll(DESCRIPTION)].map(match => ({ where: pane, html: match[0], inner: match[1] })));
  atLeast('descriptions on the area 3 pages', descriptions, 30);
  assert.deepEqual(descriptions.filter(item => /<strong\b/i.test(item.inner)).map(item => `${item.where}: ${item.html}`), []);
});

test('Library health and Recently removed never speak of rehearsal or of what a fix would do', () => {
  const items = [
    ...visibleText(paneHtml('health')).map(item => ({ where: 'health', text: item.text })),
    ...areaLiterals()
      .filter(item => item.where === 'library health' || item.where === 'recently removed')
      .map(item => ({ where: item.where, text: item.words })),
  ];
  atLeast('texts on Library health and in its code', items, 30);
  const hits = items.flatMap(({ where, text }) => REAL_ONLY
    .filter(([, pattern]) => pattern.test(text))
    .map(([name]) => `${where}: "${text.trim()}" holds ${name}`));
  assert.deepEqual(hits, []);
});
