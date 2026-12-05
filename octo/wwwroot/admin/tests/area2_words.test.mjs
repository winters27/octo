// The words on area 2's pages: the visible text of its eleven panes in index.html and the string
// literals of its blocks of admin.js (tests/lib/area2_ranges.mjs) hold no vocabulary needle
// outside the allowed places, and none of the retired radio and import words. The needles, what
// is stripped first and the allowed places are the same as the dashboard-wide vocabulary lint's;
// this copy holds area 2's pages to them now.
//
//   node --test octo/wwwroot/admin/tests/area2_words.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast, stringLiterals, stripComments, visibleText } from './lib/source_text.mjs';
import { area2JsRanges, area2PaneHtml } from './lib/area2_ranges.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const panes = area2PaneHtml(read('../index.html'));
const ranges = area2JsRanges(read('../admin.js'));

const NEEDLES = [
  { name: 'client', pattern: /\bSubsonic (?:app|client)s?\b|\bclients?\b/gi },
  { name: 'heart-source', pattern: /\bheart sources?\b/gi },
  { name: 'ytdlp-shim', pattern: /yt-dlp shim/gi },
  { name: 'octo-sonic', pattern: /octo-sonic/gi },
  { name: 'acoustid-key', pattern: /AcoustID (?:application |user )?key/gi },
  { name: 'quarantine', pattern: /quarantin/gi },
  { name: 'dry-run', pattern: /dry[ -]run/gi },
  { name: 'track', pattern: /\btracks?\b/gi, except: /track number/gi },
  { name: 'lossless', pattern: /lossless/gi },
  { name: 'soft', pattern: /\bsoft\b/gi },
  { name: 'admin-token', pattern: /admin (?:token|identity)/gi },
  { name: 'bearer', pattern: /Bearer/g },
  { name: 'slskd', pattern: /\bslskd\b/gi, except: /SLSKD_\w+|slskd\.yml|http:\/\/slskd:5030/gi },
  { name: 'uk-spelling', pattern: /catalogue|centre|colour|favourite|behaviour|organis|licence\b/gi },
  { name: 'em-dash', pattern: new RegExp(String.fromCodePoint(0x2014), 'gu') },
];
const NEVER_ALLOWED = new Set(['lossless', 'em-dash']);
const ALLOWED_CLASSES = ['status-card-foot', 'set-info-more'];
// Whole literals a later card rewrites, each with why it is still here.
const LATER = [{ text: 'Lossless', reason: "the stream-source value the page stores; the vocabulary card renames it 'Soulseek'" }];
// Words the radio and import pages no longer use, in any letter case and in any place.
const RETIRED = /snapshot|dynamic stations?|pinned|continuous radio/i;

const SHOWN_ATTRIBUTES = new Set(['title', 'aria-label', 'placeholder', 'alt', 'data-restart-label']);
const DOM_CALLS = /(?:getElementById|querySelector|querySelectorAll|closest|matches|setAttribute|getAttribute|removeAttribute|classList\.(?:add|remove|toggle|contains))\(\s*$/;
// A server layout field in braces, such as {Track Artist} or {Track:00}: a name the server defines, not a word.
const LAYOUT_FIELD = /\{[A-Z][A-Za-z]*(?: [A-Z][A-Za-z]*)*(?::\d+)?\}/g;

function needleHits(text) {
  const hits = [];
  for (const needle of NEEDLES) {
    let subject = text.replace(LAYOUT_FIELD, ' ');
    if (needle.except) subject = subject.replace(needle.except, ' ');
    for (const match of subject.matchAll(needle.pattern)) hits.push({ needle: needle.name, match: match[0] });
  }
  return hits;
}

// Markup inside a literal: every attribute value that is not a shown one is removed.
function withoutCodeAttributes(text) {
  return text.replace(/<[a-zA-Z][^>]*>/g, tag => tag.replace(/([\w:-]+)\s*=\s*(?:"[^"]*"|'[^']*')/g, (whole, name) => (SHOWN_ATTRIBUTES.has(name.toLowerCase()) ? whole : name)));
}

const CODE_SHAPED = [
  text => /^[a-z0-9]+(?:-[a-z0-9]+)+$/.test(text),
  text => /^[a-z][a-zA-Z0-9_]*$/.test(text),
  text => /^(?:\/|#|\.\/|http)/.test(text),
  text => /^[.#[]/.test(text) || text.includes('[data-'),
];

// Why a literal is not words a person reads, or null when it is.
function strippedReason(literal, before, after) {
  if (/^\s*\{\}\s*$/.test(literal.text)) return 'placeholder only';
  if (CODE_SHAPED.some(check => check(literal.text))) return 'code-shaped';
  if (DOM_CALLS.test(before)) return 'dom-call argument';
  if (/\bcase\s*$/.test(before)) return 'case label';
  if (/(?:===|!==)\s*$/.test(before) || /^\s*(?:===|!==)/.test(after)) return 'comparison operand';
  return null;
}

// One pane's problems (`pane:line: what`) and how many visible text items it holds.
function paneProblems({ name, html }) {
  const problems = [];
  const items = visibleText(html);
  for (const item of items) {
    const classes = item.ancestors.flatMap(ancestor => ancestor.classes ?? []);
    const allows = item.ancestors.map(ancestor => ancestor.vocabAllow).filter(Boolean);
    for (const { needle, match } of needleHits(item.text)) {
      const allowed = !NEVER_ALLOWED.has(needle) && (ALLOWED_CLASSES.some(allowedClass => classes.includes(allowedClass)) || allows.includes(needle));
      if (!allowed) problems.push(`${name}:${item.line}: ${needle} "${match}" in "${item.text}"`);
    }
    const retired = RETIRED.exec(item.text);
    if (retired) problems.push(`${name}:${item.line}: retired word "${retired[0]}" in "${item.text}"`);
  }
  if (/set-opt">\s*optional/i.test(html)) problems.push(`${name}: a set-opt says optional`);
  return { problems, items: items.length };
}

// One block's problems (`block +line: what`), how many literals it holds, and the literals left
// for a later card.
function blockProblems({ from, code: raw }) {
  const code = stripComments(raw);
  const lineStart = [0];
  for (let at = code.indexOf('\n'); at >= 0; at = code.indexOf('\n', at + 1)) lineStart.push(at + 1);
  const literals = stringLiterals(code);
  const problems = [];
  const later = [];
  for (const literal of literals) {
    const start = code.indexOf(literal.raw, lineStart[literal.line - 1] ?? 0);
    assert.ok(start >= 0, `${from}: the literal on line ${literal.line} is in its block`);
    const before = code.slice(Math.max(0, start - 80), start);
    const after = code.slice(start + literal.raw.length, start + literal.raw.length + 12);
    if (strippedReason(literal, before, after)) continue;
    const words = literal.text.includes('<') ? withoutCodeAttributes(literal.text) : literal.text;
    const hits = needleHits(words);
    const retired = RETIRED.exec(words);
    if (!hits.length && !retired) continue;
    const waiting = LATER.find(entry => entry.text === literal.text);
    if (waiting) { later.push(waiting); continue; }
    for (const { needle, match } of hits) problems.push(`${from} +${literal.line}: ${needle} "${match}" in ${literal.raw}`);
    if (retired) problems.push(`${from} +${literal.line}: retired word "${retired[0]}" in ${literal.raw}`);
  }
  return { problems, literals: literals.length, later };
}

test('the area 2 panes show no needle outside the allowed places and no retired word', () => {
  const found = panes.map(paneProblems);
  atLeast('visible text items in the area 2 panes', found.reduce((sum, one) => sum + one.items, 0), 359);
  assert.deepEqual(found.flatMap(one => one.problems), []);
});

test('the area 2 blocks of admin.js show no needle and no retired word in their words', () => {
  const found = ranges.map(blockProblems);
  atLeast('string literals in the area 2 blocks', found.reduce((sum, one) => sum + one.literals, 0), 901);
  assert.deepEqual(found.flatMap(one => one.problems), []);
});

test('the checks find a needle, a retired word and an optional marker, and pass what is allowed', () => {
  const pane = paneProblems({
    name: 'seeded',
    html: '<section data-pane="seeded"><p>Pick a Subsonic client.</p><p class="set-info-more">Any client works.</p><p data-vocab-allow="slskd">slskd answers.</p><p>Your snapshot</p><span class="set-opt">optional</span></section>',
  });
  assert.deepEqual(pane.problems.map(problem => problem.replace(/^seeded:\d+: /, '')), [
    'client "Subsonic client" in "Pick a Subsonic client."',
    'retired word "snapshot" in "Your snapshot"',
    'seeded: a set-opt says optional',
  ]);
  const block = blockProblems({
    from: 'seeded',
    code: [
      "const a = 'Mornye is the only lossless source';",
      "const b = 'Lossless';",
      'const c = `<div class="track-row">Pinned stations</div>`;',
      "if (kind === 'tracks') run();",
    ].join('\n'),
  });
  assert.equal(block.problems.length, 2, block.problems.join('\n'));
  assert.ok(block.problems[0].includes('lossless'));
  assert.ok(block.problems[1].includes('retired word "Pinned"'));
  assert.deepEqual(block.later.map(entry => entry.text), ['Lossless']);
});
