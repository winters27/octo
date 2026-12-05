// Runs admin.js's Better quality block against a fake page whose elements are made on first
// ask, recording each element's listeners so a test can press its buttons.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

export const source = readFileSync(new URL('../../admin.js', import.meta.url), 'utf8');
export const html = readFileSync(new URL('../../index.html', import.meta.url), 'utf8');

const START = "// Better quality: the library's lossy songs, found again in higher quality";
const END = '// Updates: whether a newer release is out';

export function lossyBlock() {
  const start = source.indexOf(START);
  const end = source.indexOf(END, start);
  assert.ok(start > 0 && end > start, 'the Better quality block is in admin.js');
  return source.slice(start, end);
}

export function errorsBlock() {
  const start = source.indexOf('// ── Errors');
  const end = source.indexOf('// ── end Errors', start);
  assert.ok(start > 0 && end > start, 'the Errors block is in admin.js');
  return source.slice(start, end);
}

// The lossy pane's own HTML.
export function lossyPane() {
  const start = html.indexOf('<section data-pane="lossy">');
  const end = html.indexOf('</section>', start);
  assert.ok(start > 0 && end > start, 'the lossy pane is in index.html');
  return html.slice(start, end);
}

const CHECKBOXES = new Set(['lossy-youtube', 'lossy-hide-tried']);

function element(id) {
  const children = new Map();
  const attributes = new Map();
  const listeners = new Map();
  return {
    id, type: CHECKBOXES.has(id) ? 'checkbox' : '', value: '', checked: false, hidden: false, disabled: false,
    indeterminate: false, open: false, textContent: '', innerHTML: '', className: '', max: '', placeholder: '', dataset: {},
    listeners,
    addEventListener(type, handler) { listeners.set(type, handler); },
    setAttribute(name, value) { attributes.set(name, String(value)); },
    removeAttribute(name) { attributes.delete(name); },
    getAttribute(name) { return attributes.has(name) ? attributes.get(name) : null; },
    querySelector(selector) {
      if (!children.has(selector)) children.set(selector, element(selector));
      return children.get(selector);
    },
  };
}

export const esc = text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

// The block run in a fresh context. `withErrors` runs the Errors block first; `fakes` are set on
// the context afterwards, so a fake `api` replaces the Errors block's own.
export function lossyPage({ withErrors = false, fakes = {} } = {}) {
  const elements = new Map();
  const byId = id => {
    if (!elements.has(id)) elements.set(id, element(id));
    return elements.get(id);
  };
  const calls = { openFoldOnce: [], toast: [] };
  const context = {
    console: { warn() {}, log() {}, error() {} },
    document: { getElementById: byId, querySelector: () => null },
    esc,
    stateBlock: (kind, message) => `<state ${kind}>${message}</state>`,
    lossyFindButton: () => '',
    openFoldOnce: (fold, open) => { calls.openFoldOnce.push([fold, open]); if (open) fold.open = true; },
    toast: (message, kind) => calls.toast.push([message, kind]),
    askConfirm: async () => true,
    browseAuthenticate: async () => false,
    setTimeout: () => 0,
    clearTimeout: () => {},
  };
  vm.createContext(context);
  if (withErrors) vm.runInContext(errorsBlock(), context);
  vm.runInContext(lossyBlock(), context);
  Object.assign(context, fakes);
  const run = code => vm.runInContext(code, context);
  return { context, byId, calls, run, lossy: run('lossy') };
}

// Songs for the list: `n` compressed songs with ids s0, s1, ...
export function songs(n) {
  return Array.from({ length: n }, (_, i) => ({ id: `s${i}`, title: `Song ${i}`, artist: 'Artist', album: 'Album', suffix: 'mp3', bitRate: 192 }));
}

// Presses an element's listener for `type`, awaiting it when it is async.
export async function press(el, type = 'click') {
  const handler = el.listeners.get(type);
  assert.ok(handler, `${el.id} has a ${type} listener`);
  await handler({ target: el, preventDefault() {} });
}
