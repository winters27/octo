// Horizon, the look every sign-in shares (wwwroot/brand): the eye, the checking state and where
// an error goes; the stylesheet's grain, sizes and contrast; and that each page draws the whole
// scene and loads the files.
//
//   node --test wwwroot/admin/tests/signin_look.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const url = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(url(rel), 'utf8').replace(/\r\n/g, '\n');
const css = read('../../brand/signin.css').replace(/\/\*[\s\S]*?\*\//g, '');
const light = read('../../brand/signin-light.css').replace(/\/\*[\s\S]*?\*\//g, '');
const script = read('../../brand/signin.js');

// ── a small page ────────────────────────────────────────────────────────────────────────

class Node {
  constructor(tag, attrs = {}, kids = []) {
    Object.assign(this, { tag, attrs: { ...attrs }, kids, parent: null, value: attrs.value || '', type: attrs.type || '', heard: {}, hidden: false, disabled: false, parts: [], scrollWidth: 100, clientWidth: 200, selectionStart: 0 });
    for (const kid of kids) kid.parent = this;
    const names = () => (this.attrs.class || '').split(' ').filter(Boolean);
    this.classList = {
      add: name => { this.attrs.class = [...new Set([...names(), name])].join(' '); },
      remove: name => { this.attrs.class = names().filter(n => n !== name).join(' '); },
      contains: name => names().includes(name),
    };
  }
  get textContent() { return this.parts.map(part => part.textContent ?? part).join(''); }
  set textContent(text) { this.parts = text ? [text] : []; }
  append(...parts) { this.parts.push(...parts); }
  getAttribute(name) { return this.attrs[name] ?? null; }
  setAttribute(name, value) { this.attrs[name] = String(value); }
  hasAttribute(name) { return name in this.attrs; }
  removeAttribute(name) { delete this.attrs[name]; }
  addEventListener(name, fn) { this.heard[name] = fn; }
  fire(name) { const fn = this.heard[name]; delete this.heard[name]; fn?.(); }
  setSelectionRange(from) { this.selectionStart = from; }
  matches(selector) {
    const last = selector.match(/^(.*?):last-child$/);
    if (last) return this.matches(last[1]) && this.parent.kids.at(-1) === this;
    const attributes = [...selector.matchAll(/\[([\w-]+)(?:="([^"]*)")?\]/g)];
    const [, tag] = selector.match(/^([a-z]+)/) || [];
    const classes = [...selector.replace(/\[[^\]]*\]/g, '').matchAll(/\.([\w-]+)/g)].map(m => m[1]);
    return (!tag || this.tag === tag) && classes.every(name => this.classList.contains(name))
      && attributes.every(([, name, value]) => this.hasAttribute(name) && (value === undefined || this.attrs[name] === value));
  }
  closest(selector) { let node = this; while (node && !node.matches(selector)) node = node.parent; return node; }
  querySelectorAll(selector) { return this.kids.flatMap(kid => [...(kid.matches(selector) ? [kid] : []), ...kid.querySelectorAll(selector)]); }
  querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; }
}

function page() {
  const user = new Node('input', { type: 'text' });
  const pass = new Node('input', { type: 'password' });
  const eye = new Node('button', { 'data-hz-eye': 'password', 'aria-pressed': 'false', 'aria-label': 'Show password' });
  const error = new Node('p', { class: 'hz-error' });
  const button = new Node('button', { class: 'hz-go' });
  button.textContent = 'Sign in';
  const form = new Node('form', { class: 'hz-form' }, [
    new Node('div', { class: 'hz-group' }, [
      new Node('div', { class: 'hz-row' }, [user]),
      new Node('div', { class: 'hz-row' }, [pass, eye]),
    ]), error, button]);
  const styles = {};
  const media = [];
  const window = { devicePixelRatio: 1, matchMedia: query => { const m = { query, addEventListener: (_, fn) => { m.changed = fn; } }; media.push(m); return m; } };
  const document = { activeElement: null, heard: {}, createElement: tag => new Node(tag), addEventListener(name, fn) { this.heard[name] = fn; }, documentElement: { style: { setProperty: (k, v) => { styles[k] = v; } } } };
  vm.runInNewContext(script, { window, document });
  return { sign: window.OctoSignIn, user, pass, eye, error, button, form, styles, media, window, document, press: node => document.heard.click({ target: node }) };
}

// ── what the pages share ────────────────────────────────────────────────────────────────

test('the eye shows the password, says what it will do next, and hides it again', () => {
  const p = page();
  p.pass.value = 'hunter22';
  p.pass.selectionStart = 3;
  p.document.activeElement = p.pass;
  p.press(p.eye);
  assert.equal(p.pass.type, 'text');
  assert.deepEqual([p.eye.attrs['aria-pressed'], p.eye.attrs['aria-label']], ['true', 'Hide password']);
  assert.equal(p.pass.selectionStart, 3, 'the caret stays where it was');
  p.press(p.eye);
  assert.equal(p.pass.type, 'password');
  assert.deepEqual([p.eye.attrs['aria-pressed'], p.eye.attrs['aria-label']], ['false', 'Show password']);
  p.press(p.user);
  assert.equal(p.user.type, 'text');
});

test('checking hides a shown password, marks the form and stops a second press', () => {
  const p = page();
  p.press(p.eye);
  p.sign.busy(p.form, p.button, 'Checking');
  assert.equal(p.pass.type, 'password');
  assert.equal(p.form.attrs['aria-busy'], 'true');
  assert.deepEqual([p.button.disabled, p.button.textContent], [true, 'Checking']);
  p.sign.busy(p.form, p.button, '');
  assert.equal(p.form.hasAttribute('aria-busy'), false);
  assert.deepEqual([p.button.disabled, p.button.textContent], [false, 'Sign in']);
});

test('a wrong password is said in its own emptied row, until the next letter', () => {
  const p = page();
  p.sign.say(p.error, 'Wrong username or password.', p.pass);
  assert.equal(p.error.textContent, 'Wrong username or password.');
  assert.ok(p.error.classList.contains('in-row'));
  assert.equal(p.pass.attrs['aria-invalid'], 'true');
  p.pass.fire('input');
  assert.deepEqual([p.error.textContent, p.error.hidden, p.error.classList.contains('in-row')], ['', true, false]);
  assert.equal(p.pass.hasAttribute('aria-invalid'), false);
});

test('words about the server, or too long for the row, go under the button', () => {
  const p = page();
  p.pass.value = 'hunter22';
  p.sign.say(p.error, 'Octo did not answer. Check your connection and try again.');
  assert.deepEqual([p.error.hidden, p.error.classList.contains('in-row'), p.pass.hasAttribute('aria-invalid')], [false, false, false]);
  p.pass.value = '';
  p.error.scrollWidth = 400;
  p.sign.say(p.error, 'Your password needs choosing again. Ask whoever runs this server for a new sign-in link.', p.pass);
  assert.equal(p.error.classList.contains('in-row'), false, 'nothing is cut off');
  p.error.scrollWidth = 100;
  p.sign.say(p.error, 'Type a username.', p.user);
  assert.equal(p.error.classList.contains('in-row'), false, 'the line sits over the last row only');
});

test('every sign-in says a thing the same way: a full stop, and a line breaks between sentences first', () => {
  const p = page();
  const said = words => { p.sign.say(p.error, words); return p.error.parts.filter(part => part.tag === 'span').map(part => part.textContent); };
  assert.deepEqual(said('Wrong username or password'), ['Wrong username or password.']);
  assert.deepEqual(said('Too many wrong sign-ins. Try again in 15 minutes.'), ['Too many wrong sign‑ins.', 'Try again in 15 minutes.']);
  assert.equal(p.error.textContent, 'Too many wrong sign‑ins. Try again in 15 minutes.');
  assert.deepEqual(said('Octo at 192.168.1.5:5274 did not answer'), ['Octo at 192.168.1.5:5274 did not answer.']);
  assert.deepEqual(said(''), []);
  assert.equal(p.error.hidden, true);
});

test('one speck stays one device pixel when the browser zoom changes', () => {
  const p = page();
  assert.equal(p.styles['--hz-dpr'], '1');
  p.window.devicePixelRatio = 1.1;
  p.media[0].changed();
  assert.equal(p.styles['--hz-dpr'], '1.1');
  assert.equal(p.media[1].query, '(resolution: 1.1dppx)');
});

// ── the stylesheet ──────────────────────────────────────────────────────────────────────

const png = readFileSync(url('../../brand/grain.png'));
const block = (text, from) => { const start = text.indexOf('{', text.indexOf(from)); return text.slice(start + 1, text.indexOf('\n}', start)); };
const tokens = text => Object.fromEntries([...text.matchAll(/(--[\w-]+):\s*([^;]+);/g)].map(m => [m[1], m[2].trim()]));
const dark = tokens(block(css, ':root {'));
const pale = { ...dark, ...tokens(block(light, ":root[data-hz='system']")) };

test('the grain is one small tile, drawn at one speck a device pixel, only as a mask of a light', () => {
  assert.ok(png.length < 60 * 1024, `${png.length} bytes`);
  assert.deepEqual([png.readUInt32BE(16), png.readUInt32BE(20)], [320, 320]);
  assert.equal(dark['--hz-tile'], '320px');
  for (const line of css.split('\n').filter(l => l.includes('grain.png'))) {
    assert.match(line, /^\s*(-webkit-)?mask: url\('\/brand\/grain\.png'\)/);
    assert.match(line, /\/ calc\(var\(--hz-tile\) \/ var\(--hz-dpr\)\);$/);
  }
  const grained = [...css.matchAll(/([^{}]+)\{[^{}]*grain\.png/g)].map(m => m[1].trim());
  assert.deepEqual(grained, ['.hz-sky::before, .hz-planet::before', '.hz-sky::after, .hz-planet::after', '.hz-bloom']);
});

function rgba(value) {
  const hex = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(value);
  if (hex) {
    const six = hex[1].length === 3 ? [...hex[1]].map(c => c + c).join('') : hex[1];
    return [0, 2, 4].map(i => parseInt(six.slice(i, i + 2), 16)).concat(1);
  }
  const [r, g, b, a = 1] = value.match(/[\d.]+/g).map(Number);
  return [r, g, b, a];
}
const over = (top, under) => { const [r, g, b, a] = top; return [r, g, b].map((c, i) => c * a + under[i] * (1 - a)); };
const shade = c => { const s = c / 255; return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; };
const luminance = ([r, g, b]) => 0.2126 * shade(r) + 0.7152 * shade(g) + 0.0722 * shade(b);
function contrast(ink, ground) {
  const [hi, lo] = [luminance(over(rgba(ink), ground)), luminance(ground)].sort((a, b) => b - a);
  return (hi + 0.05) / (lo + 0.05);
}

test('every word reads at 4.5:1 on the ground, the glass, a lit row and an error row, dark and pale', () => {
  for (const [name, t] of [['dark', dark], ['pale', pale]]) {
    const ground = over(rgba(t['--hz-ground']), [0, 0, 0]);
    const glass = over(rgba(t['--hz-glass']), ground);
    const on = over(rgba(t['--hz-row-on']), glass);
    const bad = over(rgba(t['--hz-bad-fill']), on);
    const busy = over(rgba(t['--hz-go-busy']), ground);
    for (const [ink, ground_] of [['--hz-ink', ground], ['--hz-ink-2', ground], ['--hz-ink-3', ground], ['--hz-ink-3', glass],
      ['--hz-ink-3', on], ['--hz-ink-3', bad], ['--hz-ink', on], ['--hz-bad', ground], ['--hz-bad', bad], ['--hz-good', ground], ['--hz-go-busy-ink', busy]]) {
      const ratio = contrast(t[ink], ground_);
      assert.ok(ratio >= 4.5, `${name} ${ink} is ${ratio.toFixed(2)}:1`);
    }
    for (const face of t['--hz-go'].match(/#[0-9a-f]+/gi)) assert.ok(contrast(t['--hz-go-ink'], rgba(face)) >= 4.5, `${name} button ${face}`);
  }
});

test('nothing moves at rest, and reduced motion only fades', () => {
  const still = css.slice(css.indexOf('@media (prefers-reduced-motion: reduce)'), css.indexOf('@media (prefers-reduced-transparency'));
  assert.match(still, /\.hz-stack > \* \{ animation-name: hz-fade; \}/);
  assert.doesNotMatch(still, /translate|rotate/);
  for (const [, selector] of css.matchAll(/([^{}]+)\{[^{}]*\binfinite\b/g)) assert.match(selector, /\[aria-busy='true'\]\.hz-form/);
  for (const [, ms] of css.matchAll(/animation: hz-(?:fade|rise) (\d+)ms/g)) assert.ok(Number(ms) < 350, ms);
});

test('phones never zoom in on a field, and the eye is a full touch target', () => {
  assert.match(block(css, '\n.hz-row > input {'), /font-size: 16px;/);
  assert.match(block(css, '\n.hz-eye {'), /width: 44px;\n\s*height: 44px;/);
  for (const [, px] of css.matchAll(/--hz-(?:row|go)-h: (\d+)px/g)) assert.ok(Number(px) >= 44, px);
});

test("an error in a row starts on the same edge as the row's label and words, with the caret clear of it", () => {
  assert.match(block(css, '\n.hz-row > input {'), /padding: [^;]+ 52px;/);
  assert.match(block(css, '\n.hz-row > label {'), /left: 52px;/);
  assert.match(block(css, '\n.hz-error.in-row {'), /margin: [^;]+ 52px;/);
  assert.match(css, /in-row:not\(:empty\)\) \.hz-row > input\[aria-invalid='true'\] \{ padding-left: 48px; \}/);
});

// ── the pages ───────────────────────────────────────────────────────────────────────────

const PARTS = ['sky', 'bloom', 'planet', 'rim', 'sweep', 'mark'];
const SCENE = `<div class="hz-scene" aria-hidden="true">${PARTS.map(part => `<div class="hz-${part}"></div>`).join('')}</div>`;
const LIGHT = '<link rel="stylesheet" href="/brand/signin-light.css" media="(prefers-color-scheme: light)"';

test('the Family pages load the look after their own styles, and the invite and device pages start in the scene', () => {
  for (const name of ['index', 'join', 'signin']) {
    const html = read(`../../family/${name}.html`);
    assert.ok(html.indexOf('/brand/signin.css') > html.indexOf('/family/family.css'), name);
    assert.ok(html.includes(LIGHT), name);
    assert.ok(html.indexOf('/brand/signin.js') < html.indexOf('/family/common.js'), name);
    if (name !== 'index') assert.ok(html.includes(SCENE), name);
  }
  assert.ok(read('../../family/common.js').includes(`[${PARTS.map(part => `'${part}'`).join(', ')}]`));
});

test("the page about the dashboard's own port draws the same scene with no styles of its own", () => {
  const rust = read('../../../crates/octo/src/middleware/admin_port_split.rs');
  const html = rust.slice(rust.indexOf('r#"<!doctype html>'), rust.indexOf('"#;'));
  assert.ok(html.includes(SCENE));
  assert.ok(html.includes(LIGHT));
  assert.doesNotMatch(html, /<style|style="|<script|\/admin\/|\/family\//);
});

test("the dashboard's gate draws the same scene, labels every field and gives each password an eye", () => {
  const html = read('../index.html');
  const gate = html.slice(html.indexOf('<div class="signin-gate hz"'), html.indexOf('<!-- Sign-in modal'));
  assert.ok(gate.includes(SCENE));
  assert.ok(html.indexOf('/brand/signin.css') > html.indexOf('/admin/libscan.css'));
  assert.ok(html.indexOf('/brand/signin.js') > 0 && html.indexOf('/brand/signin.js') < html.indexOf('/admin/admin.js"'));
  const inputs = [...gate.matchAll(/<input id="([\w-]+)"[^>]*type="(\w+)"[^>]*autocomplete="([\w-]+)"[^>]*placeholder=" "/g)];
  assert.deepEqual(inputs.map(m => [m[1], m[3]]), [
    ['gate-boot-user', 'username'], ['gate-boot-name', 'name'], ['gate-boot-pass', 'new-password'], ['gate-boot-confirm', 'new-password'],
    ['gate-user', 'username'], ['gate-pass', 'current-password'], ['gate-code', 'one-time-code']]);
  for (const [, id, type] of inputs) {
    assert.ok(gate.includes(`<label for="${id}">`), id);
    assert.equal(gate.includes(`aria-controls="${id}"`), type === 'password', id);
  }
  const styles = read('../admin.css');
  assert.doesNotMatch(styles, /\.signin-(light|stack|card|brand|logo|kicker|title|fields|desc|submit|alt|foot)\b/, 'the old look is gone');
  assert.match(styles, /\.signin-gate\.hz \{ position: fixed; inset: 0; z-index: var\(--z-gate\); overflow-y: auto; \}/);
});
