// The web literal scanner (PLAN §4.14b B11, §4.14e): in each listed script every string literal
// with a Latin word must be a catalog key, code (an identifier, class list, selector, route, URL,
// header name, MIME type, SVG path, CSS value, DOM key name, or markup whose every readable text
// and text attribute passes the same test) or a name the caller allows (brands). In each listed page
// every text a person can read with a Latin word must be one of those, fixed bilingual text
// (Latin and Cyrillic together), the static <title> (the English fallback a script replaces), or
// the text of an element whose data-i18n or data-i18n-<attribute> names a catalog key. A listed
// file must exist and yield at least one literal or text, so a wrong path cannot pass by finding
// nothing. The file list is the caller's: other surfaces join by adding their files. A single
// lowercase word reads as an identifier here, so the Russian render test of each page is what
// catches one shown to a person.

import { readFileSync } from 'node:fs';
import { stringLiterals, visibleText } from './source_text.mjs';

const LATIN_WORD = /[A-Za-z]{2,}/;
const CYRILLIC = /[Ѐ-ӿ]/;
const CODE_WORDS = new Set(['GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE', 'OPTIONS', 'use strict', 'Escape', 'Enter', 'Tab', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'UTC', '2-digit', '_blank']);
const CODE_MARK = /[-_.:#/[\]=()0-9]/;
const MARKUP = /<\/?[a-z][a-z0-9-]*(?:[\s/>{]|$)/;
const ATTRIBUTES = /^(?:\s*[a-z][a-z-]*="[^"]*")+$/;

export const CODE_SHAPES = {
  identifier: /^[a-z][a-z0-9]*(?:[-_:.][a-z0-9]+)*$/,
  camelCase: /^[a-z]+(?:[A-Z][a-z0-9]*)+$/,
  constant: /^[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+$/,
  headerName: /^[A-Z][a-z0-9]*(?:-[A-Z][A-Za-z0-9]*)+$/,
  pathOrUrl: /^(?:\.{0,2}\/|[a-z][a-z0-9+.-]*:\/\/)\S*$/,
  extension: /^\.[a-z0-9]+$/,
  selector: /^(?=.*[.#[:>])[a-z*.#[][\w.#[\]=^$*|"'()~>+:-]*$/,
  mime: /^[a-z]+\/[a-z0-9.+-]+(?:;\s*charset=[\w-]+)?$/,
  svgPath: /^(?=.*\d)[MmLlHhVvCcSsQqTtAaZz0-9.,\s-]+$/,
  classList: /^(?=.*-)[a-z][a-z0-9-]*(?:\s+[a-z][a-z0-9-]*)+$/,
  classPrefix: /^[a-z][a-z0-9-]*-$/,
  hashRoute: /^#\/[a-z0-9-]*(?:\?[a-z0-9=&-]*)?$/,
  urlPart: /^[&?#;][\w.;=:-]*$/,
  cssLength: /^-?\d*\.?\d+(?:px|em|rem|%|s|ms|deg|vh|vw|fr)(?:\s+-?\d*\.?\d+(?:px|em|rem|%|s|ms|deg|vh|vw|fr)?)*$/,
  cssProperty: /^--[a-z0-9-]+$/,
  cssDeclarations: /^(?:\s*-{0,2}[a-z][a-z-]*:[^;:]+;?)+\s*$/,
  cssFunction: /^[a-z-]+\(.*\)$/,
  mediaQuery: /^\([a-z-]+:\s*[a-z0-9.-]+\)$/,
  entity: /^&[a-z]+;$/,
};

// Whether `text` is code a person never reads as a word. A `{}` (a template's hole) counts as a
// digit here, so `{}px` and `ls{}` read as code and `{} days` does not.
export function isCode(text) {
  const trimmed = text.trim();
  const filled = trimmed.replace(/\{\}/g, '0');
  if (CODE_WORDS.has(trimmed)) return true;
  if (Object.values(CODE_SHAPES).some(shape => shape.test(trimmed) || shape.test(filled))) return true;
  const tokens = trimmed.split(/\s+/);
  return tokens.length > 1 && tokens.every(token => !LATIN_WORD.test(token) || (CODE_MARK.test(token) && isCode(token)));
}

// Every key of a catalog file: its sentences and its plurals.
export function catalogKeys(...catalogs) {
  const keys = new Set();
  for (const catalog of catalogs) {
    Object.keys(catalog.strings ?? {}).forEach(key => keys.add(key));
    Object.keys(catalog.plurals ?? {}).forEach(key => keys.add(key));
  }
  return keys;
}

function allowed(text, keys, allow) {
  const trimmed = text.trim();
  if (!LATIN_WORD.test(trimmed) || keys.has(trimmed) || allow.includes(trimmed) || isCode(trimmed)) return true;
  const markup = MARKUP.test(trimmed) ? trimmed : ATTRIBUTES.test(trimmed) ? `<x ${trimmed}>` : null;
  return markup !== null && visibleText(markup).every(item => allowed(item.text, keys, allow));
}

// The literals of one script that say words outside the catalogs: `{ count, hits }`.
export function scanScript(name, js, { keys, allow = [] }) {
  const literals = stringLiterals(js);
  const hits = literals
    .filter(literal => !allowed(literal.text, keys, allow))
    .map(literal => ({ file: name, line: literal.line, text: literal.text }));
  return { count: literals.length, hits };
}

function namesKey(element, keys) {
  return Object.entries(element?.attrs ?? {})
    .some(([attr, value]) => (attr === 'data-i18n' || attr.startsWith('data-i18n-')) && keys.has(value));
}

// The texts of one page that say words outside the catalogs: `{ count, hits }`.
export function scanPage(name, html, { keys, allow = [] }) {
  const texts = visibleText(html);
  const hits = texts
    .filter(item => {
      const holder = item.ancestors.at(-1);
      if (holder?.tag === 'title') return false;
      if (CYRILLIC.test(item.text) && LATIN_WORD.test(item.text)) return false;
      if (namesKey(holder, keys)) return false;
      return !allowed(item.text, keys, allow);
    })
    .map(item => ({ file: name, line: item.line, text: item.text }));
  return { count: texts.length, hits };
}

// Every hit over `files` (`{ name, path }`, scripts by .js and pages by .html), plus a hit for a
// file that is missing or yields nothing.
export function scanFiles(files, options) {
  const hits = [];
  for (const { name, path } of files) {
    let text;
    try {
      text = readFileSync(path, 'utf8').replace(/\r\n/g, '\n');
    } catch {
      hits.push({ file: name, line: 0, text: 'missing file' });
      continue;
    }
    const scan = name.endsWith('.html') ? scanPage(name, text, options) : scanScript(name, text, options);
    if (scan.count === 0) hits.push({ file: name, line: 0, text: 'nothing scanned' });
    hits.push(...scan.hits);
  }
  return hits;
}
