// Reads the dashboard's source text for the lint tests: JavaScript with its comments removed, the
// string and template literals of a JavaScript file, the text a person can read in index.html, and
// the two checks every lint ends with (a pending list, a floor).
//
// The JavaScript reader walks the file once, character by character, so a `//` inside a quoted
// string, a template literal (nested `${}` included) or a regular expression is never taken for a
// comment. It decides "regular expression or division" from the last significant character before
// the slash, which is right for every file in this folder.

import assert from 'node:assert/strict';

// What may precede a `/` that starts a regular expression, and the words after which one may start.
const BEFORE_REGEX = new Set(['', '(', ',', '=', ':', '[', '!', '&', '|', '?', '{', '}', ';', '+', '-', '*', '%', '<', '>', '~', '^']);
const WORDS_BEFORE_REGEX = new Set(['return', 'typeof', 'case', 'do', 'else', 'in', 'of', 'instanceof', 'new', 'delete', 'void', 'throw', 'yield', 'await']);

// One pass over `js`: where every comment is, and every quoted or template literal with its parts.
function scan(js) {
  const comments = [];
  const literals = [];
  const n = js.length;
  let i = 0;

  const isSpace = ch => ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r' || ch === '\f' || ch === '\v' || ch === ' ' || ch === '﻿';

  function regexMayStart(lastChar, lastIndex) {
    if (BEFORE_REGEX.has(lastChar)) return true;
    if (!/[\w$]/.test(lastChar)) return false;
    const word = /[\w$]+$/.exec(js.slice(Math.max(0, lastIndex - 20), lastIndex + 1));
    return word !== null && WORDS_BEFORE_REGEX.has(word[0]);
  }

  function scanQuoted(quote) {
    const start = i;
    i += 1;
    while (i < n && js[i] !== quote && js[i] !== '\n') i += js[i] === '\\' ? 2 : 1;
    const closed = js[i] === quote;
    if (closed) i += 1;
    literals.push({ start, end: i, kind: 'quoted', parts: [js.slice(start + 1, closed ? i - 1 : i)] });
  }

  function scanTemplate() {
    const start = i;
    const parts = [];
    let partStart = i + 1;
    i += 1;
    while (i < n && js[i] !== '`') {
      if (js[i] === '\\') {
        i += 2;
      } else if (js[i] === '$' && js[i + 1] === '{') {
        parts.push(js.slice(partStart, i));
        i += 2;
        scanCode(true);
        partStart = i;
      } else {
        i += 1;
      }
    }
    parts.push(js.slice(partStart, Math.min(i, n)));
    if (i < n) i += 1;
    literals.push({ start, end: i, kind: 'template', parts });
  }

  function scanRegex() {
    i += 1;
    let inClass = false;
    while (i < n && js[i] !== '\n') {
      const ch = js[i];
      if (ch === '\\') { i += 2; continue; }
      if (ch === '[') inClass = true;
      else if (ch === ']') inClass = false;
      else if (ch === '/' && !inClass) { i += 1; break; }
      i += 1;
    }
    while (i < n && /[a-z]/.test(js[i])) i += 1;
  }

  // Code up to the end of the file, or (inside `${`) up to the `}` that closes it.
  function scanCode(untilBrace) {
    let depth = 0;
    let last = '';
    let lastIndex = -1;
    while (i < n) {
      const ch = js[i];
      const next = js[i + 1];
      if (ch === '/' && next === '/') {
        const start = i;
        while (i < n && js[i] !== '\n') i += 1;
        comments.push([start, i]);
      } else if (ch === '/' && next === '*') {
        const start = i;
        const close = js.indexOf('*/', i + 2);
        i = close < 0 ? n : close + 2;
        comments.push([start, i]);
      } else if (ch === '"' || ch === "'") {
        scanQuoted(ch);
        last = 'v';
      } else if (ch === '`') {
        scanTemplate();
        last = 'v';
      } else if (ch === '/') {
        if (regexMayStart(last, lastIndex)) {
          scanRegex();
          last = 'v';
        } else {
          i += 1;
          last = '/';
        }
        lastIndex = i - 1;
      } else {
        if (ch === '{') depth += 1;
        if (ch === '}') {
          if (untilBrace && depth === 0) { i += 1; return; }
          depth -= 1;
        }
        if (!isSpace(ch)) { last = ch; lastIndex = i; }
        i += 1;
      }
      if (last === 'v') lastIndex = i - 1;
    }
  }

  scanCode(false);
  return { comments, literals };
}

// A function from a character index in `text` to its 1-based line number.
function lineFinder(text) {
  const breaks = [];
  for (let at = text.indexOf('\n'); at !== -1; at = text.indexOf('\n', at + 1)) breaks.push(at);
  return index => {
    let low = 0;
    let high = breaks.length;
    while (low < high) {
      const mid = (low + high) >> 1;
      if (breaks[mid] < index) low = mid + 1;
      else high = mid;
    }
    return low + 1;
  };
}

const ESCAPES = { n: '\n', t: '\t', r: '\r', b: '\b', f: '\f', v: '\v', 0: '\0' };

function unescape(text) {
  return text.replace(/\\(u\{[0-9a-fA-F]+\}|u[0-9a-fA-F]{4}|x[0-9a-fA-F]{2}|\r\n|[\s\S])/g, (all, code) => {
    if (code[0] === 'u') return String.fromCodePoint(parseInt(code.replace(/[u{}]/g, ''), 16));
    if (code[0] === 'x' && code.length === 3) return String.fromCharCode(parseInt(code.slice(1), 16));
    if (code === '\n' || code === '\r\n') return '';
    return Object.hasOwn(ESCAPES, code) ? ESCAPES[code] : code;
  });
}

// `js` with every `//` and `/* */` comment removed and nothing else touched. A block comment keeps
// its line breaks, so line numbers still match the file; a one-line block comment becomes a space.
export function stripComments(js) {
  const { comments } = scan(js);
  let out = '';
  let from = 0;
  for (const [start, end] of comments) {
    out += js.slice(from, start);
    const text = js.slice(start, end);
    if (text.startsWith('/*')) out += text.includes('\n') ? text.replace(/[^\n]/g, '') : ' ';
    from = end;
  }
  return out + js.slice(from);
}

// Every quoted and template literal, in file order: `raw` is the source text with its quotes,
// `text` the words (escapes resolved, each `${...}` shown as `{}`), `line` where it starts.
export function stringLiterals(js) {
  const lineAt = lineFinder(js);
  return scan(js).literals
    .sort((a, b) => a.start - b.start)
    .map(lit => ({
      raw: js.slice(lit.start, lit.end),
      text: lit.parts.map(unescape).join('{}'),
      line: lineAt(lit.start),
    }));
}

const VOID_TAGS = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'param', 'source', 'track', 'wbr']);
const TEXT_ATTRIBUTES = ['title', 'aria-label', 'placeholder', 'alt', 'data-restart-label'];
const ENTITIES = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ', mdash: '—', ndash: '–', hellip: '…', middot: '·', rarr: '→', larr: '←', ldquo: '“', rdquo: '”', lsquo: '‘', rsquo: '’' };

function decode(text) {
  return text.replace(/&(#x[0-9a-fA-F]+|#\d+|[a-zA-Z]+);/g, (all, name) => {
    if (name[0] === '#') return String.fromCodePoint(name[1] === 'x' ? parseInt(name.slice(2), 16) : parseInt(name.slice(1), 10));
    return Object.hasOwn(ENTITIES, name) ? ENTITIES[name] : all;
  });
}

function readAttributes(inner) {
  const attrs = {};
  const found = [];
  for (const m of inner.matchAll(/([^\s"'<>\/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g)) {
    const value = m[2] ?? m[3] ?? m[4] ?? '';
    attrs[m[1].toLowerCase()] = value;
    found.push({ name: m[1].toLowerCase(), value, offset: m.index });
  }
  return { attrs, found };
}

// What a person can read in `html`: `[{text, line, ancestors}]`. Text nodes (whitespace collapsed),
// plus the `title`, `aria-label`, `placeholder`, `alt` and `data-restart-label` values. `ancestors`
// runs from the outermost element to the one holding the text (for an attribute, the element
// carrying it): `{tag, classes, id, vocabAllow, attrs}`, where `vocabAllow` is the value of
// `data-vocab-allow` or null. Script and style bodies and comments are skipped.
export function visibleText(html) {
  const out = [];
  const stack = [];
  const lineAt = lineFinder(html);
  const snapshot = () => stack.map(el => ({ tag: el.tag, classes: el.classes, id: el.id, vocabAllow: el.vocabAllow, attrs: el.attrs }));
  const tagPattern = /<([a-zA-Z][^\s\/>]*)((?:"[^"]*"|'[^']*'|[^'">])*)>/y;
  let i = 0;
  let textStart = 0;
  const flush = end => {
    const raw = html.slice(textStart, end);
    const text = decode(raw).replace(/\s+/g, ' ').trim();
    if (text) out.push({ text, line: lineAt(textStart + raw.search(/\S/)), ancestors: snapshot() });
  };
  while (i < html.length) {
    if (html[i] !== '<') { i += 1; continue; }
    if (html.startsWith('<!--', i)) {
      flush(i);
      const close = html.indexOf('-->', i + 4);
      i = close < 0 ? html.length : close + 3;
      textStart = i;
      continue;
    }
    if (html.startsWith('<!', i)) {
      flush(i);
      const close = html.indexOf('>', i);
      i = close < 0 ? html.length : close + 1;
      textStart = i;
      continue;
    }
    if (html.startsWith('</', i)) {
      flush(i);
      const close = html.indexOf('>', i);
      const name = html.slice(i + 2, close < 0 ? html.length : close).trim().toLowerCase();
      for (let at = stack.length - 1; at >= 0; at -= 1) {
        if (stack[at].tag === name) { stack.length = at; break; }
      }
      i = close < 0 ? html.length : close + 1;
      textStart = i;
      continue;
    }
    tagPattern.lastIndex = i;
    const m = tagPattern.exec(html);
    if (!m) { i += 1; continue; }
    flush(i);
    const tag = m[1].toLowerCase();
    const { attrs, found } = readAttributes(m[2]);
    const el = {
      tag,
      classes: (attrs.class ?? '').split(/\s+/).filter(Boolean),
      id: attrs.id ?? null,
      vocabAllow: attrs['data-vocab-allow'] ?? null,
      attrs,
    };
    const tagLine = lineAt(i);
    stack.push(el);
    for (const name of TEXT_ATTRIBUTES) {
      const attr = found.find(f => f.name === name);
      const text = attr ? decode(attr.value).replace(/\s+/g, ' ').trim() : '';
      if (text) out.push({ text, line: tagLine + (m[2].slice(0, attr.offset).match(/\n/g) ?? []).length, ancestors: snapshot() });
    }
    i += m[0].length;
    if (VOID_TAGS.has(tag) || m[0].endsWith('/>')) {
      stack.pop();
    } else if (tag === 'script' || tag === 'style') {
      const close = html.toLowerCase().indexOf(`</${tag}`, i);
      i = close < 0 ? html.length : close;
    }
    textStart = i;
  }
  flush(html.length);
  return out;
}

// Compares what a lint found with its pending list. A hit is `{file, lineText}` (the whole trimmed
// line). An entry is `{file, line, count}`. A hit belongs to an entry only when the file and the
// trimmed line are both equal, and the count must match exactly. Throws one error listing every
// unlisted hit, wrong count, stale entry and repeated entry.
export function pendingCheck(hits, PENDING) {
  const found = new Map();
  for (const hit of hits) {
    const key = JSON.stringify([hit.file, hit.lineText]);
    found.set(key, (found.get(key) ?? 0) + 1);
  }
  const problems = [];
  const listed = new Set();
  for (const entry of PENDING) {
    const key = JSON.stringify([entry.file, entry.line]);
    if (listed.has(key)) problems.push(`repeated entry: ${entry.file}: ${JSON.stringify(entry.line)}`);
    listed.add(key);
    const count = found.get(key) ?? 0;
    if (count === 0) problems.push(`stale entry (no hit): ${entry.file}: ${JSON.stringify(entry.line)}`);
    else if (count !== entry.count) problems.push(`wrong count (listed ${entry.count}, found ${count}): ${entry.file}: ${JSON.stringify(entry.line)}`);
  }
  for (const [key, count] of found) {
    if (!listed.has(key)) {
      const [file, lineText] = JSON.parse(key);
      problems.push(`unlisted hit (${count}): ${file}: ${JSON.stringify(lineText)}`);
    }
  }
  assert.equal(problems.length, 0, `pending list does not match the hits:\n${problems.join('\n')}`);
}

// Fails when a collector found fewer than `floor` items, so a broken collector cannot pass by
// finding nothing. Returns how many it found.
export function atLeast(name, items, floor) {
  const count = Array.isArray(items) ? items.length : items;
  assert.ok(count >= floor, `${name}: found ${count}, expected at least ${floor}`);
  return count;
}
