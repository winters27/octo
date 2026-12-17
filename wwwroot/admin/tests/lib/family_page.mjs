// The whole Family page in the node test DOM (lib/mini_dom.mjs): wwwroot/family/index.html with its
// scripts run in order in one page, the words loader first, its catalogs read from disk, and a
// fake server that answers `answers['METHOD /path']` (a value, `{ status, data }`, or a function
// of the body). `go(hash)` moves to a route, `settle()` lets every pending answer land, and
// `shown()` lists what a person can read: every text node and every title, aria-label,
// placeholder and alt, with where it sits, plus the document title and the toasts so far.
// index.html ships pinned to English for 1.18.0 (`data-i18n-lang="en"`, PLAN §4.15); the page
// runs with that pin lifted, as the full-Russian round will ship it, unless `pinned: true` asks
// for the page exactly as shipped. `catalogs` lists every catalog the loader fetched.

import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { Element, Event, parseHtml } from './mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const SCRIPTS = ['i18n/i18n.js', 'family/qr.js', 'brand/signin.js', 'apps.js', 'family/common.js', 'admin/listening.js', 'family/family.js']
  .map(rel => [rel, read(`../../../${rel}`)]);
const PAGE = read('../../../family/index.html');
const TEXT_ATTRIBUTES = ['title', 'aria-label', 'placeholder', 'alt'];
const UNREAD = new Set(['script', 'style', 'svg', 'title', 'noscript', 'template']);

if (!Object.getOwnPropertyDescriptor(Element.prototype, 'firstChild')) {
  Object.defineProperty(Element.prototype, 'firstChild', { get() { return this.childNodes[0] ?? null; } });
}
Element.prototype.removeChild ??= function (node) {
  this.childNodes.splice(this.childNodes.indexOf(node), 1);
  node.parentNode = null;
  return node;
};
Element.prototype.insertAdjacentHTML ??= function (where, html) {
  const holder = this.ownerDocument.createElement('div');
  holder.innerHTML = html;
  const nodes = holder.childNodes.slice();
  if (where === 'beforeend') this.append(...nodes);
  else if (where === 'afterbegin') nodes.reverse().forEach(node => this.insertBefore(node, this.childNodes[0] ?? null));
  else if (where === 'beforebegin') nodes.forEach(node => this.parentNode.insertBefore(node, this));
  else nodes.reverse().forEach(node => this.parentNode.insertBefore(node, this.nextElementSibling));
};
if (!Object.getOwnPropertyDescriptor(Element.prototype, 'style')) {
  Object.defineProperty(Element.prototype, 'style', {
    get() { return this._style; },
    set(value) {
      const style = { setProperty(name, next) { this[name] = String(next); }, removeProperty(name) { delete this[name]; }, getPropertyValue(name) { return this[name] ?? ''; } };
      Object.defineProperty(this, '_style', { value: Object.assign(style, value), writable: true, configurable: true });
    },
  });
}
Element.prototype.scrollIntoView ??= function () {};
Element.prototype.scrollBy ??= function () {};
Element.prototype.select ??= function () {};
Element.prototype.getBoundingClientRect ??= function () { return { top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 }; };

function answerOf(answers, method, path, body) {
  const found = answers[`${method} ${path}`] ?? answers[`${method} ${path.split('?')[0]}`];
  const value = typeof found === 'function' ? found(body) : found;
  if (value === undefined) return { status: 404, data: { error: `${method} ${path}` } };
  return value && Object.hasOwn(value, 'status') && Object.hasOwn(value, 'data') ? value : { status: 200, data: value };
}

export async function familyPage({ lang = 'ru', answers = {}, hash = '', pinned = false } = {}) {
  const calls = [];
  const catalogs = [];
  const errors = [];
  const warnings = [];
  const toasts = [];
  const fetch = async (url, init = {}) => {
    if (String(url).startsWith('/i18n/')) {
      catalogs.push(String(url));
      return { ok: true, status: 200, json: async () => JSON.parse(read(`../../..${url}`)) };
    }
    if (!String(url).startsWith('/api/family/')) return { ok: false, status: 404, text: async () => '', json: async () => null };
    const path = String(url).replace(/^\/api\/family/, '');
    const body = typeof init.body === 'string' ? JSON.parse(init.body) : init.body;
    const method = init.method || 'GET';
    calls.push({ method, path, body, headers: init.headers || {} });
    const { status, data } = answerOf(answers, method, path, body);
    const text = data === null ? '' : JSON.stringify(data);
    return { ok: status >= 200 && status < 300, status, text: async () => text, json: async () => data };
  };
  const doc = parseHtml(PAGE);
  doc.documentElement = doc.querySelector('html');
  if (!pinned) doc.documentElement.removeAttribute('data-i18n-lang');
  doc.body = doc.querySelector('body');
  doc.head = doc.querySelector('head');
  doc.title = '';
  doc.createElementNS = (ns, tag) => doc.createElement(tag);
  const sheet = doc.getElementById('sheet');
  sheet.showModal = function () { this.setAttribute('open', ''); };
  sheet.close = function () { this.removeAttribute('open'); this.dispatchEvent(new Event('close')); };
  const location = {
    hash, host: 'music.example.com', hostname: 'music.example.com', origin: 'https://music.example.com',
    pathname: '/family/', search: '', href: `https://music.example.com/family/${hash}`,
    replace(to) { calls.push({ method: 'NAVIGATE', path: to, headers: {} }); },
    assign(to) { calls.push({ method: 'NAVIGATE', path: to, headers: {} }); },
  };
  const listeners = {};
  let stored = lang;
  const context = {
    document: doc,
    location,
    navigator: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)', maxTouchPoints: 0, languages: [lang], clipboard: { writeText: async () => {} } },
    history: { replaceState() {} },
    localStorage: { getItem: key => (key === 'octo.language' ? stored : null), setItem(key, value) { if (key === 'octo.language') stored = value; }, removeItem() {} },
    sessionStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
    requestAnimationFrame: run => { run(1e12); return 0; },
    cancelAnimationFrame() {},
    setTimeout: () => 0,
    clearTimeout() {},
    setInterval: () => 0,
    clearInterval() {},
    MutationObserver: class { observe() {} disconnect() {} },
    ResizeObserver: class { observe() {} disconnect() {} },
    IntersectionObserver: class { observe() {} disconnect() {} unobserve() {} },
    addEventListener: (type, fn) => { (listeners[type] ||= []).push(fn); },
    removeEventListener() {},
    getComputedStyle: () => ({ getPropertyValue: () => '' }),
    confirm: () => true,
    open() {},
    scrollTo() {},
    devicePixelRatio: 1,
    innerWidth: 1280,
    innerHeight: 800,
    fetch,
    console: { log() {}, info() {}, debug() {}, warn: (...args) => warnings.push(args.join(' ')), error: (...args) => errors.push(args.join(' ')) },
    performance: { now: () => 0 },
    URL, URLSearchParams, Intl, Promise, Date, Math, JSON,
  };
  context.window = context;
  context.self = context;
  vm.createContext(context);
  for (const [name, source] of SCRIPTS) vm.runInContext(source, context, { filename: name });
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(resolve => setImmediate(resolve)); };
  await settle();
  const toast = doc.getElementById('toast');
  const keepToasts = () => {
    const text = toast.textContent.replace(/\s+/g, ' ').trim();
    if (text && !toasts.includes(text)) toasts.push(text);
  };
  return {
    doc, warnings, errors, calls, catalogs, toasts, settle,
    get i18n() { return context.OctoI18n; },
    async go(next) {
      location.hash = next;
      location.href = `https://music.example.com/family/${next}`;
      (listeners.hashchange || []).forEach(fn => fn(new Event('hashchange')));
      await settle();
      keepToasts();
    },
    async click(node) {
      node.click();
      await settle();
      keepToasts();
    },
    shown() {
      keepToasts();
      const out = [];
      const walk = node => {
        if (node.nodeType === 3) {
          const text = node.data.replace(/\s+/g, ' ').trim();
          if (text) out.push({ text, where: node.parentNode?.localName ?? '' });
          return;
        }
        if (node.nodeType !== 1 || UNREAD.has(node.localName)) return;
        for (const name of TEXT_ATTRIBUTES) {
          const value = node.getAttribute(name);
          if (value && value.trim()) out.push({ text: value.trim(), where: `${node.localName}[${name}]` });
        }
        node.childNodes.forEach(walk);
      };
      walk(doc.body);
      out.push({ text: doc.title, where: 'document.title' });
      toasts.forEach(text => out.push({ text, where: 'toast' }));
      return out;
    },
  };
}
