// A small fake page for the dashboard's Page views tests: elements with attributes, classes,
// `hidden`, focus and a tree, found by the selectors admin.js uses there (tag, #id, .class,
// [attr], [attr="value"], :not(...), a comma list, and a space for "inside"), plus a loader that
// runs admin.js's Page views block against it.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

export const adminSource = readFileSync(new URL('../../admin.js', import.meta.url), 'utf8');

// The source from the start text up to, not including, the end text.
export function sliceBetween(source, startText, endText) {
  const start = source.indexOf(startText);
  const end = source.indexOf(endText, start + 1);
  assert.ok(start > 0 && end > start, `${startText} ... ${endText} is in the source`);
  return source.slice(start, end);
}

const PART = String.raw`:not\(([^()]*)\)|\[([\w-]+)(?:="([^"]*)")?\]|#([\w-]+)|\.([\w-]+)|([a-zA-Z][\w-]*)|\*`;

function compound(text) {
  const part = new RegExp(PART, 'y');
  const checks = [];
  while (part.lastIndex < text.length) {
    const found = part.exec(text);
    assert.ok(found, `the fake page reads the selector ${text}`);
    const [, not, attr, value, id, cls, tag] = found;
    if (not !== undefined) {
      const inner = compound(not);
      checks.push(el => !inner(el));
    } else if (attr !== undefined) {
      checks.push(el => el.hasAttribute(attr) && (value === undefined || el.getAttribute(attr) === value));
    } else if (id !== undefined) {
      checks.push(el => el.id === id);
    } else if (cls !== undefined) {
      checks.push(el => el.classList.contains(cls));
    } else if (tag !== undefined) {
      checks.push(el => el.tagName === tag.toUpperCase());
    }
  }
  return el => checks.every(check => check(el));
}

function selector(text) {
  const groups = text.split(',').map(group => group.trim().split(/\s+/).map(compound));
  return el => groups.some(chain => {
    if (!chain[chain.length - 1](el)) return false;
    let at = chain.length - 2;
    for (let up = el.parent; up && at >= 0; up = up.parent) if (chain[at](up)) at -= 1;
    return at < 0;
  });
}

export class El {
  constructor(tag, attrs = {}, children = []) {
    this.tagName = tag.toUpperCase();
    this.parent = null;
    this.children = [];
    this.attrs = new Map();
    this.classes = new Set();
    this.hidden = false;
    this.tabIndex = -1;
    this.textContent = '';
    this.focusCalls = [];
    this.scrollCalls = [];
    this.classList = {
      add: name => { this.classes.add(name); },
      remove: name => { this.classes.delete(name); },
      contains: name => this.classes.has(name),
      toggle: (name, force = !this.classes.has(name)) => {
        if (force) this.classes.add(name);
        else this.classes.delete(name);
        return force;
      },
    };
    for (const [name, value] of Object.entries(attrs)) this.setAttribute(name, value);
    for (const child of children) this.appendChild(child);
  }

  get id() { return this.attrs.get('id') ?? ''; }

  get className() { return [...this.classes].join(' '); }

  set className(value) { this.classes = new Set(String(value).split(/\s+/).filter(Boolean)); }

  get dataset() {
    const out = {};
    for (const [name, value] of this.attrs) {
      if (name.startsWith('data-')) out[name.slice(5).replace(/-([a-z])/g, (_, letter) => letter.toUpperCase())] = value;
    }
    return out;
  }

  setAttribute(name, value) {
    if (name === 'class') this.className = value;
    else if (name === 'hidden') this.hidden = true;
    else if (name === 'tabindex') this.tabIndex = Number(value);
    else this.attrs.set(name, String(value));
  }

  getAttribute(name) {
    if (name === 'class') return this.className;
    if (name === 'hidden') return this.hidden ? '' : null;
    if (name === 'tabindex') return String(this.tabIndex);
    return this.attrs.has(name) ? this.attrs.get(name) : null;
  }

  hasAttribute(name) { return this.getAttribute(name) !== null; }

  appendChild(child) {
    child.parent = this;
    this.children.push(child);
    return child;
  }

  remove() {
    if (!this.parent) return;
    this.parent.children = this.parent.children.filter(child => child !== this);
    this.parent = null;
  }

  * walk() {
    for (const child of this.children) {
      yield child;
      yield* child.walk();
    }
  }

  closest(text) {
    const matches = selector(text);
    for (let el = this; el; el = el.parent) if (matches(el)) return el;
    return null;
  }

  querySelectorAll(text) { return [...this.walk()].filter(selector(text)); }

  querySelector(text) { return this.querySelectorAll(text)[0] ?? null; }

  focus(options) { this.focusCalls.push(options ?? null); }

  scrollIntoView(options) { this.scrollCalls.push(options ?? null); }
}

// The page: a body holding the given elements, and listeners that a test fires by hand.
export function makeDocument(...children) {
  const body = new El('body', {}, children);
  const listeners = new Map();
  return {
    body,
    activeElement: null,
    querySelectorAll: text => body.querySelectorAll(text),
    querySelector: text => body.querySelector(text),
    getElementById: id => [...body.walk()].find(el => el.id === id) ?? null,
    createElement: tag => new El(tag),
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type, event) {
      for (const fn of listeners.get(type) ?? []) fn(event);
    },
  };
}

export function event(target, fields = {}) {
  return { target, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, ...fields };
}

// One pane drawn as the area 3 view markup (EXACT-3 section 3.2): its view row, then one panel
// per view with the first shown. `inside` puts elements into a view's panel.
export function viewsPane(pane, views, { active = true, inside = {} } = {}) {
  const tabs = views.map((view, i) => new El('button', {
    type: 'button',
    class: i === 0 ? 'btn on' : 'btn',
    role: 'tab',
    id: `view-tab-${pane}-${view}`,
    'aria-controls': `view-${pane}-${view}`,
    'aria-selected': i === 0 ? 'true' : 'false',
    tabindex: i === 0 ? '0' : '-1',
    'data-view-tab': view,
  }, [new El('svg', { class: 'icon' }), new El('span')]));
  const bar = new El('div', { class: 'page-views', role: 'tablist', 'data-views': pane }, tabs);
  const panels = views.map((view, i) => new El('div', {
    class: 'page-view',
    role: 'tabpanel',
    id: `view-${pane}-${view}`,
    'data-view': view,
    ...(i ? { hidden: '' } : {}),
  }, inside[view] ?? []));
  return new El('section', { 'data-pane': pane, ...(active ? { class: 'active' } : {}) }, [bar, ...panels]);
}

// Runs the Page views block (and `extra`, more admin.js source that uses it) on the given page.
// What the block calls outside itself is recorded in `calls`.
export function loadViews({ document, hash = '', extra = '' }) {
  const calls = { replace: [], segments: [], ticks: 0, spots: [], toasts: [], notes: [], warns: [] };
  const location = { hash };
  const context = {
    document,
    location,
    history: { replaceState(state, title, url) { calls.replace.push(url); location.hash = url; } },
    window: { matchMedia: () => ({ matches: false }) },
    console: { warn: (...args) => { calls.warns.push(args); } },
    syncSegments: animate => { calls.segments.push(animate); },
    activityTick: () => { calls.ticks += 1; },
    activityCards: {},
    showSpot: spot => { calls.spots.push(spot); },
    toast: (text, kind) => { calls.toasts.push([text, kind]); },
    note: (anchor, text, kind) => { calls.notes.push([anchor, text, kind]); },
  };
  vm.createContext(context);
  const block = sliceBetween(adminSource, '// ── Page views', '// ── end Page views');
  vm.runInContext(`${block}\n${extra}\nthis.pageViews = pageViews;\nthis.ACTIVITY_PAGE_VIEW = ACTIVITY_PAGE_VIEW;`, context);
  return { context, calls, location };
}
