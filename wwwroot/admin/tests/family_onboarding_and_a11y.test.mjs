// Guardrails for Family multi-platform onboarding (Android, iOS, Desktop), handover reload
// resilience, Top-Layer toast promotion, skeleton loading states, and modal accessibility labels.
//
//   node --test wwwroot/admin/tests/family_onboarding_and_a11y.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import { words } from './lib/family_words.mjs';
import { parseHtml } from './lib/html_tree.mjs';

const adminDir = fileURLToPath(new URL('..', import.meta.url));
const familyDir = fileURLToPath(new URL('../../family', import.meta.url));
const commonSrc = readFileSync(join(familyDir, 'common.js'), 'utf8');
const appsSrc = readFileSync(join(familyDir, '..', 'apps.js'), 'utf8');
const signinSrc = readFileSync(join(familyDir, 'signin.js'), 'utf8');
const familyWords = readFileSync(join(familyDir, '..', 'i18n', 'family', 'en.json'), 'utf8');
const { i18n: EN } = await words('en');
const settle = () => new Promise(resolve => setImmediate(resolve));

function makeNode(tag, ns = null) {
  const attrs = Object.create(null);
  const listeners = Object.create(null);
  const node = {
    tagName: tag.toUpperCase(),
    namespaceURI: ns,
    attrs,
    children: [],
    parentNode: null,
    className: '',
    _text: '',
    onclick: null,
    popoverCalls: [],
    setAttribute(k, v) {
      attrs[k] = String(v);
      if (k === 'class') this.className = String(v);
    },
    getAttribute(k) { return k in attrs ? attrs[k] : null; },
    hasAttribute(k) { return k in attrs; },
    removeAttribute(k) { delete attrs[k]; },
    appendChild(child) {
      if (!child) return child;
      if (child.parentNode && typeof child.parentNode.removeChild === 'function') {
        child.parentNode.removeChild(child);
      }
      child.parentNode = this;
      this.children.push(child);
      return child;
    },
    removeChild(child) {
      const idx = this.children.indexOf(child);
      if (idx >= 0) this.children.splice(idx, 1);
      if (child && child.parentNode === this) child.parentNode = null;
      return child;
    },
    get firstChild() {
      return this.children[0] || null;
    },
    replaceChildren(...items) {
      for (const c of this.children) c.parentNode = null;
      this.children = [];
      for (const item of items) if (item) this.appendChild(item);
    },
    classList: {
      toggle() {},
    },
    addEventListener(type, fn) { (listeners[type] ||= []).push(fn); },
    dispatch(type, event = {}) {
      for (const fn of listeners[type] || []) fn(event);
    },
    focus() {},
    showPopover() { this.popoverCalls.push('show'); },
    hidePopover() { this.popoverCalls.push('hide'); },
    querySelector(sel) {
      const target = sel.toUpperCase();
      for (const c of this.children) {
        if (c.tagName === target) return c;
        if (c.querySelector) {
          const hit = c.querySelector(sel);
          if (hit) return hit;
        }
      }
      return null;
    },
    get textContent() {
      if (this.children.length === 0) return this._text;
      return this.children.map(c => c.textContent || '').join('');
    },
    set textContent(v) {
      this.children = [];
      this._text = String(v);
    },
  };
  return node;
}

function walkNodes(root, fn) {
  if (!root || typeof root !== 'object') return;
  fn(root);
  for (const c of root.children || []) walkNodes(c, fn);
}

function runFamilyEnv({ userAgent, hash = '', storage = new Map() }) {
  const byId = {
    signin: makeNode('main'),
    host: makeNode('div'),
    toast: makeNode('div'),
  };
  const location = {
    origin: 'https://music.example.com',
    host: 'music.example.com',
    pathname: '/family/signin',
    hash,
    href: `https://music.example.com/family/signin${hash}`,
  };
  const replaced = [];
  const context = {
    OctoI18n: EN,
    URL,
    URLSearchParams,
    JSON,
    Math,
    Date,
    RegExp,
    Array,
    Object,
    String,
    Number,
    Boolean,
    Promise,
    fetch: () => Promise.resolve({ ok: false, text: async () => '' }),
    setTimeout: (fn) => { context._lastTimeout = fn; return 1; },
    clearTimeout: () => {},
    navigator: { userAgent },
    location,
    history: {
      replaceState(_s, _t, url) {
        replaced.push(url);
        location.hash = '';
      },
    },
    sessionStorage: {
      getItem: k => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
      removeItem: k => storage.delete(k),
    },
    document: {
      getElementById: id => byId[id] || null,
      querySelector: () => null,
      createElement: tag => makeNode(tag),
      createElementNS: (ns, tag) => makeNode(tag, ns),
      createTextNode: text => ({ tagName: '#TEXT', textContent: String(text), children: [] }),
    },
  };
  context.window = context;
  vm.runInNewContext(appsSrc, context, { filename: 'apps.js' });
  vm.runInNewContext(commonSrc, context, { filename: 'family/common.js' });
  return { context, byId, location, replaced, storage };
}

test('signin.js offers Open in Octo on Android, iPhone (iOS), and Desktop with zero "no app" dead-end', async () => {
  const platforms = [
    {
      name: 'android',
      ua: 'Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/131.0 Mobile Safari/537.36',
      expectPrefix: 'intent://handover?',
    },
    {
      name: 'ios',
      ua: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 Safari/604.1',
      expectPrefix: 'octo://handover?',
    },
    {
      name: 'desktop',
      ua: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36',
      expectPrefix: 'octo://handover?',
    },
  ];

  const hash = '#t=tok123&k=key456&s=https%3A%2F%2Fmusic.example.com&h=http%3A%2F%2F192.168.1.5%3A4533&u=alex';
  for (const p of platforms) {
    const storage = new Map();
    const env = runFamilyEnv({ userAgent: p.ua, hash, storage });
    vm.runInNewContext(signinSrc, env.context, { filename: 'family/signin.js' });
    await settle();
    await settle();

    const text = env.byId.signin.textContent;
    assert.ok(!/no app for this device yet/i.test(text), `${p.name} must not claim Octo has no app`);
    assert.ok(!/no iPhone download yet/i.test(text), `${p.name} must not claim Octo has no iPhone app`);

    const links = [];
    walkNodes(env.byId.signin, n => {
      if (n.tagName === 'A' && n.textContent.trim() === 'Open in Octo') links.push(n.getAttribute('href'));
    });
    assert.equal(links.length, 1, `${p.name} must render an Open in Octo button`);
    assert.ok(links[0].startsWith(p.expectPrefix), `${p.name} href=${links[0]} should start with ${p.expectPrefix}`);
    assert.ok(links[0].includes('t=tok123') && links[0].includes('k=key456'), `${p.name} href carries t and k`);
    assert.deepEqual(env.replaced, ['/family/signin'], `${p.name} must scrub fragment via history.replaceState`);
    assert.equal(storage.size, 0, `${p.name} must never persist handover secret key to browser storage`);
  }
});

test('common.js F.appList offers Open in Octo on Android, iPhone (iOS), and Desktop', () => {
  const uas = [
    ['android', 'Mozilla/5.0 (Linux; Android 15; Pixel 9)'],
    ['ios', 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X)'],
    ['desktop', 'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_5)'],
  ];
  const login = {
    username: 'alex',
    awayAllowed: true,
    anywhereAvailable: true,
    servers: { anywhere: 'https://music.example.com', home: 'http://192.168.1.5:4533' },
  };
  for (const [name, ua] of uas) {
    const env = runFamilyEnv({ userAgent: ua });
    const tree = env.context.OctoFamily.appList(login);
    const openLinks = [];
    walkNodes(tree, n => {
      if (n.tagName === 'A' && n.textContent.trim() === 'Open in Octo') openLinks.push(n.getAttribute('href'));
    });
    assert.equal(openLinks.length, 1, `${name} appList must offer Open in Octo`);
    assert.ok(openLinks[0].startsWith('octo://signin?'), `${name} signin link=${openLinks[0]}`);
  }
});

test('common.js F.toast promotes #toast into the Top Layer, avoids modal inertness, and hides cleanly', () => {
  const env = runFamilyEnv({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X)' });
  const body = makeNode('body');
  const openSheet = makeNode('dialog');
  openSheet.className = 'fam-sheet fam-pop';
  openSheet.setAttribute('open', '');
  body.appendChild(env.byId.toast);
  body.appendChild(openSheet);
  env.context.document.querySelector = sel => (sel === 'dialog.fam-sheet[open]' ? openSheet : null);

  env.context.OctoFamily.toast('Copied');
  assert.equal(env.byId.toast.parentNode, openSheet, 'toast reparents inside open modal sheet so it is not inert');
  assert.match(env.byId.toast.className, /\bover-sheet\b/);
  assert.deepEqual(env.byId.toast.popoverCalls, ['hide', 'show']);
  assert.equal(env.byId.toast.textContent, 'Copied');
  env.byId.toast.onclick();
  assert.equal(env.byId.toast.parentNode, body, 'toast returns to its home container when dismissed');
  assert.deepEqual(env.byId.toast.popoverCalls, ['hide', 'show', 'hide']);
});

test('common.js keeps #toast live inside the modal across sheet-to-sheet swaps and restores it only on close', () => {
  const env = runFamilyEnv({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X)' });
  const body = makeNode('body');
  const sheet = makeNode('dialog');
  sheet.open = false;
  sheet.showModal = function () { this.open = true; this.setAttribute('open', ''); };
  sheet.close = function () {
    this.open = false;
    this.removeAttribute('open');
    this.dispatch('close');
  };
  env.byId.sheet = sheet;
  body.appendChild(env.byId.toast);
  body.appendChild(sheet);
  env.context.MutationObserver = class { observe() {} disconnect() {} };
  env.context.requestAnimationFrame = () => {};
  env.context.addEventListener = () => {};
  env.context.removeEventListener = () => {};
  env.context.matchMedia = () => ({ matches: false });
  env.context.document.querySelector = sel => (sel === 'dialog.fam-sheet[open]' && sheet.open ? sheet : null);

  env.context.OctoFamily.openSheet('First sheet', env.context.OctoFamily.el('p', { text: 'One' }));
  assert.equal(sheet.open, true);
  env.context.OctoFamily.toast('Saved');
  assert.equal(env.byId.toast.parentNode, sheet, 'toast moves inside open sheet');
  assert.match(env.byId.toast.className, /\bover-sheet\b/);

  // Replacing the first sheet with another while modal stays open must keep #toast inside #sheet.
  env.context.OctoFamily.openDialog({ wide: false });
  assert.equal(sheet.open, true);
  assert.equal(
    env.byId.toast.parentNode,
    sheet,
    'toast must remain inside the open modal sheet after a sheet-to-sheet swap so taps stay live',
  );
  assert.match(env.byId.toast.className, /\bover-sheet\b/);
  assert.equal(env.byId.toast.popoverCalls.at(-1), 'show', 'toast re-promotes to Top Layer after swap');

  // Closing the modal returns #toast home and clears over-sheet.
  env.context.OctoFamily.closeSheet();
  assert.equal(sheet.open, false);
  assert.equal(env.byId.toast.parentNode, body, 'toast returns to body only when sheet closes');
  assert.ok(!/\bover-sheet\b/.test(env.byId.toast.className), 'over-sheet class cleared on close');
});

test('family.js ListenBrainz off-state copy is honest and never promises plays will wait', () => {
  const familySrc = readFileSync(join(familyDir, 'family.js'), 'utf8');
  assert.ok(
    !/plays will wait/i.test(familySrc + familyWords),
    'family.js must never tell members that plays will wait when ListenBrainz sending is off',
  );
  assert.ok(
    /plays are not being sent/i.test(familyWords),
    'family.js must honestly explain that plays are not being sent when off',
  );
  assert.ok(
    /libraryPlays\s*===\s*false/.test(familySrc),
    'family.js must note when library plays are left to Navidrome',
  );
});

test('Admin modal/gate inputs have accessible labels and Family pages use skeleton loading states', () => {
  const adminHtml = readFileSync(join(adminDir, 'index.html'), 'utf8');
  const { all } = parseHtml(adminHtml);
  const labelFor = new Set(all.filter(n => n.tag === 'label' && n.attrs.for).map(n => n.attrs.for));

  const missingModalLabels = [];
  for (const node of all) {
    if (!['input', 'select', 'textarea'].includes(node.tag)) continue;
    if (node.attrs.type === 'hidden') continue;
    let inDialog = false;
    let inLabel = false;
    for (let p = node.parent; p; p = p.parent) {
      if (p.tag === 'label') inLabel = true;
      const cls = (p.attrs.class || '').split(/\s+/);
      if (p.tag === 'dialog' || cls.includes('modal-backdrop') || cls.includes('signin-gate')) {
        inDialog = true;
      }
    }
    if (!inDialog) continue;
    const labeled = inLabel || (node.attrs.id && labelFor.has(node.attrs.id)) || node.attrs['aria-label'] || node.attrs['aria-labelledby'];
    if (!labeled) {
      missingModalLabels.push(`${node.tag}#${node.attrs.id || '(no-id)'}`);
    }
  }
  assert.deepEqual(missingModalLabels, [], `Unlabeled modal/gate inputs: ${missingModalLabels.join(', ')}`);

  for (const page of ['index.html', 'join.html', 'signin.html']) {
    const html = readFileSync(join(familyDir, page), 'utf8');
    assert.ok(!/<p\s+class="state">\s*Loading\s*<\/p>/i.test(html), `${page} must not use bare "Loading" text`);
    assert.ok(html.includes('fam-page-skel'), `${page} must render a glass skeleton placeholder on first paint`);
  }
});
