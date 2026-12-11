// A small stand-in for page elements, enough for the dashboard code that builds rows, listens
// for clicks and typing, and reads values back. It is not a browser: it knows tags, ids,
// classes, `data-` attributes, children, events that bubble, and the few selectors the code
// under test uses (`tag`, `#id`, `.class`, `[attr]`, `[attr="value"]`, a space or `>` between them).

const camel = name => name.replace(/-([a-z])/g, (_, letter) => letter.toUpperCase());

export class Event {
  constructor(type, init = {}) {
    this.type = type;
    this.bubbles = !!init.bubbles;
    this.key = init.key;
    this.prevented = false;
  }
  preventDefault() { this.prevented = true; }
}

function parseCompound(text) {
  const parts = { tag: null, id: null, classes: [], attrs: [] };
  const pattern = /([#.]?[\w-]+)|\[([\w-]+)(?:="([^"]*)")?\]/g;
  let found;
  while ((found = pattern.exec(text))) {
    if (found[2]) parts.attrs.push([found[2], found[3]]);
    else if (found[1][0] === '#') parts.id = found[1].slice(1);
    else if (found[1][0] === '.') parts.classes.push(found[1].slice(1));
    else parts.tag = found[1].toUpperCase();
  }
  return parts;
}

function matchesCompound(el, text) {
  const want = parseCompound(text);
  if (want.tag && el.tagName !== want.tag) return false;
  if (want.id && el.id !== want.id) return false;
  const have = el.className.split(/\s+/).filter(Boolean);
  if (!want.classes.every(name => have.includes(name))) return false;
  return want.attrs.every(([name, value]) => {
    const found = el.getAttribute(name);
    return found !== null && (value === undefined || found === value);
  });
}

// `chain` is the selector split into compounds and combinators, right to left.
function matchesChain(el, tokens) {
  const last = tokens.pop();
  if (!matchesCompound(el, last)) return false;
  if (!tokens.length) return true;
  const combinator = tokens.pop();
  if (combinator === '>') return !!el.parent && matchesChain(el.parent, tokens.slice());
  for (let up = el.parent; up; up = up.parent) {
    if (matchesChain(up, tokens.slice())) return true;
  }
  return false;
}

function tokenize(selector) {
  const out = [];
  selector.trim().split(/\s+/).forEach(piece => out.push(piece === '>' ? '>' : piece));
  // Between two compounds with no `>`, a descendant combinator.
  const tokens = [];
  out.forEach((piece, i) => {
    if (i > 0 && piece !== '>' && out[i - 1] !== '>') tokens.push(' ');
    tokens.push(piece);
  });
  return tokens;
}

export class El {
  constructor(tag = 'div', id = '') {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.parent = null;
    this.children = [];
    this.dataset = {};
    this.attrs = {};
    this.listeners = {};
    this.className = '';
    this.hidden = false;
    this.disabled = false;
    this.value = '';
    this.checked = false;
    this.textContent = '';
    this.innerHTML = '';
    this.focusCount = 0;
    this.selectCount = 0;
  }

  get classList() {
    const el = this;
    const names = () => el.className.split(/\s+/).filter(Boolean);
    return {
      contains: name => names().includes(name),
      add(name) { if (!names().includes(name)) el.className = [...names(), name].join(' '); },
      remove(name) { el.className = names().filter(n => n !== name).join(' '); },
      toggle(name, force) {
        const on = force === undefined ? !names().includes(name) : !!force;
        if (on) this.add(name); else this.remove(name);
        return on;
      },
    };
  }

  get lastElementChild() { return this.children[this.children.length - 1] ?? null; }

  setAttribute(name, value) {
    if (name.startsWith('data-')) this.dataset[camel(name.slice(5))] = String(value);
    else this.attrs[name] = String(value);
  }
  getAttribute(name) {
    if (name.startsWith('data-')) {
      const value = this.dataset[camel(name.slice(5))];
      return value === undefined ? null : value;
    }
    if (name in this.attrs) return this.attrs[name];
    if ((name === 'name' || name === 'type') && this[name]) return this[name];
    return null;
  }
  removeAttribute(name) {
    if (name.startsWith('data-')) delete this.dataset[camel(name.slice(5))];
    else delete this.attrs[name];
  }
  hasAttribute(name) { return this.getAttribute(name) !== null; }

  append(...nodes) { nodes.forEach(node => this.appendChild(node)); }
  appendChild(node) {
    node.parent?.removeChild(node);
    node.parent = this;
    this.children.push(node);
    return node;
  }
  insertBefore(node, ref) {
    node.parent?.removeChild(node);
    node.parent = this;
    const at = ref ? this.children.indexOf(ref) : -1;
    if (at < 0) this.children.push(node); else this.children.splice(at, 0, node);
    return node;
  }
  removeChild(node) {
    const at = this.children.indexOf(node);
    if (at >= 0) this.children.splice(at, 1);
    node.parent = null;
  }
  remove() { this.parent?.removeChild(this); }
  replaceChildren(...nodes) {
    this.children.forEach(child => { child.parent = null; });
    this.children = [];
    nodes.forEach(node => this.appendChild(node));
  }

  addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
  dispatchEvent(event) {
    event.target ||= this;
    for (let node = this; node; node = node.parent) {
      event.currentTarget = node;
      (node.listeners[event.type] || []).slice().forEach(fn => fn(event));
      if (!event.bubbles) break;
    }
    return !event.prevented;
  }
  // Shorthand for tests: an event of `type` that bubbles.
  fire(type, init = {}) {
    const event = new Event(type, { bubbles: true, ...init });
    this.dispatchEvent(event);
    return event;
  }

  focus() { this.focusCount += 1; El.active = this; }
  select() { this.selectCount += 1; }

  matches(selector) { return matchesChain(this, tokenize(selector)); }
  closest(selector) {
    for (let node = this; node; node = node.parent) if (node.matches(selector)) return node;
    return null;
  }
  querySelectorAll(selector) {
    const found = [];
    const walk = node => node.children.forEach(child => {
      if (child.matches(selector)) found.push(child);
      walk(child);
    });
    walk(this);
    return found;
  }
  querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; }
}
El.active = null;

// A document over a root element. `add(el)` puts an element under the root, so
// `getElementById` and `querySelector` find it.
export function makeDocument() {
  const root = new El('body');
  const doc = {
    root,
    add(el) { root.appendChild(el); return el; },
    getElementById: id => (id ? root.querySelectorAll(`#${id}`)[0] ?? null : null),
    querySelector: selector => root.querySelector(selector),
    querySelectorAll: selector => root.querySelectorAll(selector),
    createElement: tag => new El(tag),
    addEventListener() {},
    get activeElement() { return El.active; },
  };
  return doc;
}

// An element with an id, optionally holding children, in one call.
export function el(tag, id, ...children) {
  const made = new El(tag, id);
  made.append(...children);
  return made;
}
