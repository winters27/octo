// A small stand-in for the browser's DOM, for the dashboard tests that need real markup:
// parse a string of HTML into elements, then query, change and listen the way admin.js does.
// It covers what the tests use (attributes, dataset, classList, form values, selectors, events
// that bubble to the document) and nothing else.

const VOID = new Set(['area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input', 'link', 'meta', 'source', 'track', 'wbr']);
const RAW_TEXT = new Set(['script', 'style', 'textarea']);

const decode = text => text.replace(/&(amp|lt|gt|quot|#39);/g, (_, name) => ({ amp: '&', lt: '<', gt: '>', quot: '"', '#39': "'" })[name]);
const encode = text => String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
const kebab = name => name.replace(/[A-Z]/g, letter => `-${letter.toLowerCase()}`);

export class Event {
  constructor(type, init = {}) {
    this.type = type;
    this.bubbles = Boolean(init.bubbles);
    this.cancelable = Boolean(init.cancelable);
    this.defaultPrevented = false;
    this.target = null;
  }
  preventDefault() { this.defaultPrevented = true; }
  stopPropagation() {}
}

// What querySelectorAll answers: indexable, iterable and with forEach, and no array methods, as in a
// browser, so code that forgets Array.from fails here too.
class NodeList {
  constructor(items, withForEach = true) {
    items.forEach((item, index) => { this[index] = item; });
    this.length = items.length;
    if (withForEach) this.forEach = (fn, thisArg) => items.forEach((item, index) => fn.call(thisArg, item, index, this));
    this[Symbol.iterator] = () => items[Symbol.iterator]();
    Object.defineProperty(this, 'items', { value: items, enumerable: false });
  }
  item(index) { return this.items[index] ?? null; }
}

class Text {
  constructor(data) { this.nodeType = 3; this.data = data; this.parentNode = null; }
  get textContent() { return this.data; }
}

// ── Selectors: lists, descendant and child combinators, tag, #id, .class, [attr], [attr=v],
// [attr^=v], [attr$=v], [attr*=v] and :not(one compound).
function splitTop(text, separator) {
  const parts = [];
  let depth = 0;
  let quote = '';
  let from = 0;
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (quote) { if (char === quote) quote = ''; continue; }
    if (char === '"' || char === "'") quote = char;
    else if (char === '[' || char === '(') depth += 1;
    else if (char === ']' || char === ')') depth -= 1;
    else if (char === separator && depth === 0) { parts.push(text.slice(from, i)); from = i + 1; }
  }
  parts.push(text.slice(from));
  return parts.map(part => part.trim()).filter(Boolean);
}

function parseCompound(text) {
  const compound = { tag: null, id: null, classes: [], attrs: [], not: [] };
  let rest = text;
  const tag = /^(?:[a-zA-Z][\w-]*|\*)/.exec(rest);
  if (tag) { compound.tag = tag[0].toLowerCase(); rest = rest.slice(tag[0].length); }
  while (rest) {
    let m;
    if ((m = /^#([\w-]+)/.exec(rest))) compound.id = m[1];
    else if ((m = /^\.([\w-]+)/.exec(rest))) compound.classes.push(m[1]);
    else if ((m = /^\[([\w-]+)(?:([\^$*]?=)(?:"([^"]*)"|'([^']*)'|([^\]]*)))?\]/.exec(rest))) {
      compound.attrs.push({ name: m[1], op: m[2] ?? null, value: m[3] ?? m[4] ?? m[5] ?? '' });
    } else if ((m = /^:not\(((?:[^()]|\([^()]*\))*)\)/.exec(rest))) compound.not.push(parseCompound(m[1]));
    else throw new Error(`mini_dom: cannot read the selector part "${rest}" of "${text}"`);
    rest = rest.slice(m[0].length);
  }
  return compound;
}

function parseComplex(text) {
  const tokens = [];
  let rest = text.trim();
  let combinator = ' ';
  while (rest) {
    const m = /^((?:[^\s>"'\[(]|\[[^\]]*\]|\((?:[^()]|\([^()]*\))*\)|"[^"]*"|'[^']*')+)\s*(>)?\s*/.exec(rest);
    if (!m) throw new Error(`mini_dom: cannot read the selector "${text}"`);
    tokens.push({ combinator, compound: parseCompound(m[1]) });
    combinator = m[2] ? '>' : ' ';
    rest = rest.slice(m[0].length);
  }
  return tokens;
}

const selectorCache = new Map();
function parseSelector(text) {
  if (!selectorCache.has(text)) selectorCache.set(text, splitTop(text, ',').map(parseComplex));
  return selectorCache.get(text);
}

function matchesCompound(el, compound) {
  if (compound.tag && compound.tag !== '*' && el.localName !== compound.tag) return false;
  if (compound.id && el.id !== compound.id) return false;
  for (const name of compound.classes) if (!el.classList.contains(name)) return false;
  for (const { name, op, value } of compound.attrs) {
    if (!el.hasAttribute(name)) return false;
    const actual = el.getAttribute(name);
    if (op === '=' && actual !== value) return false;
    if (op === '^=' && !actual.startsWith(value)) return false;
    if (op === '$=' && !actual.endsWith(value)) return false;
    if (op === '*=' && !actual.includes(value)) return false;
  }
  for (const inner of compound.not) if (matchesCompound(el, inner)) return false;
  return true;
}

function matchesFrom(el, tokens, index) {
  const { combinator, compound } = tokens[index];
  if (!matchesCompound(el, compound)) return false;
  if (index === 0) return true;
  if (combinator === '>') return el.parentElement ? matchesFrom(el.parentElement, tokens, index - 1) : false;
  for (let up = el.parentElement; up; up = up.parentElement) if (matchesFrom(up, tokens, index - 1)) return true;
  return false;
}

function matchesSelector(el, selector) {
  return parseSelector(selector).some(tokens => matchesFrom(el, tokens, tokens.length - 1));
}

// ── Elements
export class Element {
  constructor(doc, tag) {
    this.nodeType = 1;
    this.ownerDocument = doc;
    this.localName = tag.toLowerCase();
    this.tagName = tag.toUpperCase();
    this.parentNode = null;
    this.childNodes = [];
    this._attrs = new Map();
    this._listeners = new Map();
    this._value = null;
    this._checked = null;
    this.style = {};
    this.offsetLeft = 0;
    this.offsetWidth = 0;
    const owner = this;
    this.dataset = new Proxy({}, {
      get: (_, name) => (typeof name === 'string' && owner.hasAttribute(`data-${kebab(name)}`) ? owner.getAttribute(`data-${kebab(name)}`) : undefined),
      set: (_, name, value) => { owner.setAttribute(`data-${kebab(name)}`, String(value)); return true; },
      has: (_, name) => owner.hasAttribute(`data-${kebab(name)}`),
      deleteProperty: (_, name) => { owner.removeAttribute(`data-${kebab(name)}`); return true; },
    });
    this.classList = {
      contains: name => owner.className.split(/\s+/).includes(name),
      add: (...names) => { names.forEach(name => { if (!owner.classList.contains(name)) owner.className = `${owner.className} ${name}`.trim(); }); },
      remove: (...names) => { owner.className = owner.className.split(/\s+/).filter(name => name && !names.includes(name)).join(' '); },
      toggle: (name, force) => {
        const on = force === undefined ? !owner.classList.contains(name) : Boolean(force);
        if (on) owner.classList.add(name); else owner.classList.remove(name);
        return on;
      },
    };
  }

  get parentElement() { return this.parentNode && this.parentNode.nodeType === 1 ? this.parentNode : null; }
  get elementChildren() { return this.childNodes.filter(node => node.nodeType === 1); }
  get children() { return new NodeList(this.elementChildren, false); }
  get nextElementSibling() { const all = this.parentNode?.elementChildren ?? []; return all[all.indexOf(this) + 1] ?? null; }
  get previousElementSibling() { const all = this.parentNode?.elementChildren ?? []; return all[all.indexOf(this) - 1] ?? null; }
  get firstElementChild() { return this.elementChildren[0] ?? null; }
  get lastElementChild() { return this.elementChildren.at(-1) ?? null; }
  get isConnected() { let node = this; while (node.parentNode) node = node.parentNode; return node === this.ownerDocument; }
  get id() { return this.getAttribute('id') ?? ''; }
  set id(value) { this.setAttribute('id', value); }
  get className() { return this.getAttribute('class') ?? ''; }
  set className(value) { this.setAttribute('class', value); }
  get name() { return this.getAttribute('name') ?? ''; }
  set name(value) { this.setAttribute('name', value); }
  get hidden() { return this.hasAttribute('hidden'); }
  set hidden(on) { if (on) this.setAttribute('hidden', ''); else this.removeAttribute('hidden'); }
  get disabled() { return this.hasAttribute('disabled'); }
  set disabled(on) { if (on) this.setAttribute('disabled', ''); else this.removeAttribute('disabled'); }
  get type() {
    if (this.localName === 'select') return 'select-one';
    if (this.localName === 'textarea') return 'textarea';
    return (this.getAttribute('type') ?? (this.localName === 'button' ? 'submit' : 'text')).toLowerCase();
  }
  get options() { return this.collect('option'); }
  get checked() { return this._checked ?? this.hasAttribute('checked'); }
  set checked(on) { this._checked = Boolean(on); }
  get value() {
    if (this._value !== null) return this._value;
    if (this.localName === 'select') {
      const options = this.options;
      const chosen = options.find(option => option.hasAttribute('selected')) ?? options[0];
      return chosen ? (chosen.getAttribute('value') ?? chosen.textContent) : '';
    }
    if (this.localName === 'textarea') return this.textContent;
    return this.getAttribute('value') ?? (this.type === 'checkbox' || this.type === 'radio' ? 'on' : '');
  }
  set value(next) { this._value = String(next); }
  get textContent() { return this.childNodes.map(node => node.textContent).join(''); }
  set textContent(text) { this.replaceChildren(...(text === '' ? [] : [new Text(String(text))])); }
  get innerHTML() { return this.childNodes.map(node => (node.nodeType === 3 ? encode(node.data) : node.outerHTML)).join(''); }
  set innerHTML(html) { this.replaceChildren(...parseFragment(this.ownerDocument, html)); }
  get outerHTML() {
    const attrs = [...this._attrs].map(([name, value]) => (value === '' ? ` ${name}` : ` ${name}="${String(value).replace(/"/g, '&quot;')}"`)).join('');
    return VOID.has(this.localName) ? `<${this.localName}${attrs}>` : `<${this.localName}${attrs}>${this.innerHTML}</${this.localName}>`;
  }

  getAttribute(name) { return this._attrs.has(name) ? this._attrs.get(name) : null; }
  hasAttribute(name) { return this._attrs.has(name); }
  setAttribute(name, value) { this._attrs.set(name, String(value)); }
  removeAttribute(name) { this._attrs.delete(name); }

  appendChild(node) { return this.insertBefore(node, null); }
  append(...nodes) { nodes.forEach(node => this.appendChild(typeof node === 'string' ? new Text(node) : node)); }
  insertBefore(node, reference) {
    if (node.parentNode) node.parentNode.childNodes.splice(node.parentNode.childNodes.indexOf(node), 1);
    node.parentNode = this;
    const at = reference ? this.childNodes.indexOf(reference) : -1;
    if (at < 0) this.childNodes.push(node); else this.childNodes.splice(at, 0, node);
    return node;
  }
  replaceChildren(...nodes) {
    this.childNodes.forEach(node => { node.parentNode = null; });
    this.childNodes = [];
    nodes.forEach(node => this.appendChild(typeof node === 'string' ? new Text(node) : node));
  }
  remove() { if (this.parentNode) { this.parentNode.childNodes.splice(this.parentNode.childNodes.indexOf(this), 1); this.parentNode = null; } }
  contains(other) { for (let node = other; node; node = node.parentNode) if (node === this) return true; return false; }

  matches(selector) { return matchesSelector(this, selector); }
  closest(selector) { for (let el = this; el; el = el.parentElement) if (el.matches(selector)) return el; return null; }
  collect(selector) {
    const found = [];
    const walk = parent => parent.elementChildren.forEach(child => { if (child.matches(selector)) found.push(child); walk(child); });
    walk(this);
    return found;
  }
  querySelectorAll(selector) { return new NodeList(this.collect(selector)); }
  querySelector(selector) { return this.collect(selector)[0] ?? null; }

  addEventListener(type, listener) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(listener);
  }
  removeEventListener(type, listener) {
    this._listeners.set(type, (this._listeners.get(type) ?? []).filter(item => item !== listener));
  }
  dispatchEvent(event) {
    event.target = this;
    for (let node = this; node; node = node.parentNode) {
      if (node !== this && !event.bubbles) break;
      (node._listeners?.get(event.type) ?? []).slice().forEach(listener => listener.call(node, event));
    }
    return !event.defaultPrevented;
  }
  click() { this.dispatchEvent(new Event('click', { bubbles: true })); }
  focus() { this.ownerDocument.activeElement = this; }

  // A number field outside its min or max stops a submit, as the browser does.
  requestSubmit() {
    const bad = this.collect('input[type="number"]').some(el => {
      if (el.disabled || el.value === '') return false;
      const number = Number(el.value);
      return (el.hasAttribute('min') && number < Number(el.getAttribute('min')))
        || (el.hasAttribute('max') && number > Number(el.getAttribute('max')));
    });
    if (bad) return;
    this.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  }
}

export class Document extends Element {
  constructor() {
    super(null, 'html');
    this.ownerDocument = this;
    this.activeElement = null;
  }
  get isConnected() { return true; }
  getElementById(id) { return this.querySelector(`[id="${id}"]`); }
  createElement(tag) { return new Element(this, tag); }
  createTextNode(text) { return new Text(text); }
  dispatchEvent(event) {
    event.target = event.target ?? this;
    (this._listeners.get(event.type) ?? []).slice().forEach(listener => listener.call(this, event));
    return !event.defaultPrevented;
  }
}

// ── Parsing
function readAttributes(source) {
  const attrs = [];
  const pattern = /([^\s=/>"']+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>"']+)))?/g;
  let m;
  while ((m = pattern.exec(source))) attrs.push([m[1], decode(m[2] ?? m[3] ?? m[4] ?? '')]);
  return attrs;
}

function parseInto(doc, root, html) {
  const stack = [root];
  let i = 0;
  const top = () => stack.at(-1);
  while (i < html.length) {
    if (html.startsWith('<!--', i)) { const end = html.indexOf('-->', i + 4); i = end < 0 ? html.length : end + 3; continue; }
    if (html.startsWith('<!', i)) { const end = html.indexOf('>', i); i = end < 0 ? html.length : end + 1; continue; }
    if (html.startsWith('</', i)) {
      const end = html.indexOf('>', i);
      const name = html.slice(i + 2, end < 0 ? html.length : end).trim().toLowerCase();
      for (let depth = stack.length - 1; depth > 0; depth -= 1) {
        if (stack[depth].localName === name) { stack.length = depth; break; }
      }
      i = end < 0 ? html.length : end + 1;
      continue;
    }
    if (html[i] === '<' && /[a-zA-Z]/.test(html[i + 1] ?? '')) {
      let j = i + 1;
      let quote = '';
      while (j < html.length && (quote || html[j] !== '>')) {
        if (quote) { if (html[j] === quote) quote = ''; } else if (html[j] === '"' || html[j] === "'") quote = html[j];
        j += 1;
      }
      const inside = html.slice(i + 1, j);
      const name = /^[^\s/>]+/.exec(inside)[0];
      const el = doc.createElement(name);
      readAttributes(inside.slice(name.length)).forEach(([attr, value]) => el.setAttribute(attr, value));
      top().appendChild(el);
      i = j + 1;
      const selfClosed = /\/\s*$/.test(inside);
      if (RAW_TEXT.has(el.localName)) {
        const close = html.toLowerCase().indexOf(`</${el.localName}`, i);
        const stop = close < 0 ? html.length : close;
        if (stop > i) el.appendChild(new Text(html.slice(i, stop)));
        const end = html.indexOf('>', stop);
        i = end < 0 ? html.length : end + 1;
      } else if (!VOID.has(el.localName) && !selfClosed) stack.push(el);
      continue;
    }
    const next = html.indexOf('<', i + 1);
    const stop = next < 0 ? html.length : next;
    top().appendChild(new Text(decode(html.slice(i, stop))));
    i = stop;
  }
  return stack.length - 1;
}

function parseFragment(doc, html) {
  const holder = doc.createElement('div');
  parseInto(doc, holder, html);
  const nodes = holder.childNodes.slice();
  nodes.forEach(node => { node.parentNode = null; });
  return nodes;
}

// A document holding the markup in its body. `unclosed` counts elements the markup left open.
export function parseHtml(html) {
  const doc = new Document();
  const unclosed = parseInto(doc, doc, html);
  doc.unclosed = unclosed;
  return doc;
}
