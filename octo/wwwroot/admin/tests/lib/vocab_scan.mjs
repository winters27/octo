// The vocabulary scan behind vocabulary.test.mjs: the needles, what is stripped before
// matching, and the allowed contexts. It also runs by itself over a folder holding the four
// dashboard files, to count hits before and after stripping:
//
//   node octo/wwwroot/admin/tests/lib/vocab_scan.mjs <folder with admin.js, crashes.js, listening.js, index.html>

import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { stringLiterals, stripComments, visibleText } from './source_text.mjs';

export const NEEDLES = [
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
  { name: 'em-dash', pattern: /\u{2014}/gu },
];

// Never allowed anywhere, not even in a Status card foot or a More text.
export const NEVER_ALLOWED = new Set(['lossless', 'em-dash']);
// Text in these classes may name any other needle.
export const ALLOWED_CLASSES = ['status-card-foot', 'set-info-more'];
// Whole literals the JS side may keep, one per entry: { text, reason }.
export const JS_ALLOWED_LITERALS = [];

const SHOWN_ATTRIBUTES = new Set(['title', 'aria-label', 'placeholder', 'alt', 'data-restart-label']);
const DOM_CALLS = /(?:getElementById|querySelector|querySelectorAll|closest|matches|setAttribute|getAttribute|removeAttribute|classList\.(?:add|remove|toggle|contains))\(\s*$/;

export const classesOf = ancestor => [].concat(ancestor.classes ?? ancestor.class ?? []).flatMap(value => String(value).split(/\s+/)).filter(Boolean);
export const allowOf = ancestor => ancestor.vocabAllow ?? ancestor.dataVocabAllow ?? ancestor['data-vocab-allow'] ?? null;

// A server layout field in braces, such as {Track Artist} or {Track:00}: a name the server defines, not a word.
const LAYOUT_FIELD = /\{[A-Z][A-Za-z]*(?: [A-Z][A-Za-z]*)*(?::\d+)?\}/g;

// Every needle match in one piece of text: [{needle, match}].
export function needleHits(text) {
  const hits = [];
  for (const needle of NEEDLES) {
    let subject = text.replace(LAYOUT_FIELD, ' ');
    if (needle.except) subject = subject.replace(needle.except, ' ');
    for (const match of subject.matchAll(needle.pattern)) hits.push({ needle: needle.name, match: match[0] });
  }
  return hits;
}

// Markup inside a literal: every attribute value that is not a shown one is removed.
export function withoutCodeAttributes(text) {
  return text.replace(/<[a-zA-Z][^>]*>/g, tag => tag.replace(/([\w:-]+)\s*=\s*(?:"[^"]*"|'[^']*')/g, (whole, name) => (SHOWN_ATTRIBUTES.has(name.toLowerCase()) ? whole : name)));
}

const CODE_SHAPED = [
  text => /^[a-z0-9]+(?:-[a-z0-9]+)+$/.test(text),
  text => /^[a-z][a-zA-Z0-9_]*$/.test(text),
  text => /^(?:\/|#|\.\/|http)/.test(text),
  text => /^[.#[]/.test(text) || text.includes('[data-'),
];

// Why a literal is not words a person reads, or null when it is.
export function strippedReason(literal, before, after) {
  if (/^\s*\{\}\s*$/.test(literal.text)) return 'placeholder only';
  if (CODE_SHAPED.some(test => test(literal.text))) return 'code-shaped';
  if (DOM_CALLS.test(before)) return 'dom-call argument';
  if (/\bcase\s*$/.test(before)) return 'case label';
  if (/(?:===|!==)\s*$/.test(before) || /^\s*(?:===|!==)/.test(after)) return 'comparison operand';
  return null;
}

// Hits in the page's visible text. A hit is { file, line, needle, text, allowed }.
export function scanHtml(html, file = 'index.html') {
  const hits = [];
  for (const item of visibleText(html)) {
    const found = needleHits(item.text);
    if (!found.length) continue;
    const classes = item.ancestors.flatMap(classesOf);
    const allows = item.ancestors.map(allowOf).filter(Boolean);
    for (const { needle, match } of found) {
      const inClass = ALLOWED_CLASSES.some(name => classes.includes(name)) && !NEVER_ALLOWED.has(needle);
      const carried = allows.includes(needle) && !NEVER_ALLOWED.has(needle);
      hits.push({ file, line: item.line, needle, text: item.text, match, allowed: inClass || carried });
    }
  }
  return hits;
}

// Hits in a script's literals. `stripped` lists the hits that stripping removed, so the counts
// before and after stripping both come from one pass.
export function scanScript(js, file) {
  const code = stripComments(js);
  const lineStart = [0];
  for (let at = code.indexOf('\n'); at >= 0; at = code.indexOf('\n', at + 1)) lineStart.push(at + 1);
  const hits = [];
  const stripped = [];
  const literals = stringLiterals(code);
  for (const literal of literals) {
    const start = code.indexOf(literal.raw, lineStart[literal.line - 1] ?? 0);
    if (start < 0) throw new Error(`${file}:${literal.line}: a literal was not found in the source`);
    const before = code.slice(Math.max(0, start - 80), start);
    const after = code.slice(start + literal.raw.length, start + literal.raw.length + 12);
    const everything = needleHits(literal.text);
    if (!everything.length) continue;
    const reason = strippedReason(literal, before, after);
    const allowedWhole = JS_ALLOWED_LITERALS.some(entry => entry.text === literal.text);
    const kept = reason ? [] : needleHits(literal.text.includes('<') ? withoutCodeAttributes(literal.text) : literal.text);
    const keptNames = kept.map(hit => `${hit.needle}:${hit.match.toLowerCase()}`);
    for (const { needle, match } of everything) {
      const survives = !reason && keptNames.includes(`${needle}:${match.toLowerCase()}`);
      const record = { file, line: literal.line, needle, text: literal.text, match, allowed: allowedWhole };
      (survives ? hits : stripped).push(record);
    }
  }
  return { hits, stripped, literals: literals.length };
}

const lineCount = hits => new Set(hits.map(hit => `${hit.file}:${hit.line}`)).size;

// Counts across the dashboard files before and after stripping.
export function measure(folder) {
  const read = name => readFileSync(join(folder, name), 'utf8');
  const html = read('index.html');
  const page = scanHtml(html);
  const result = { page: { items: visibleText(html).length, before: page.length, beforeLines: lineCount(page), after: page.filter(hit => !hit.allowed).length } };
  result.page.afterLines = lineCount(page.filter(hit => !hit.allowed));
  result.scripts = {};
  for (const name of ['admin.js', 'crashes.js', 'listening.js']) {
    const scanned = scanScript(read(name), name);
    const all = [...scanned.hits, ...scanned.stripped];
    result.scripts[name] = {
      literals: scanned.literals,
      before: all.length,
      beforeLines: lineCount(all),
      after: scanned.hits.filter(hit => !hit.allowed).length,
      afterLines: lineCount(scanned.hits.filter(hit => !hit.allowed)),
      afterAt: [...new Set(scanned.hits.filter(hit => !hit.allowed).map(hit => hit.line))].join(' '),
    };
  }
  return result;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const folder = process.argv[2];
  if (!folder) throw new Error('give the folder holding admin.js, crashes.js, listening.js and index.html');
  console.log(JSON.stringify(measure(folder), null, 2));
}
