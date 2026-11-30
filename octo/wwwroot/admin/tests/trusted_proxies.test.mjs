// Runs the Trusted proxies card's block of admin.js (`renderTrustedProxies`, between the
// layout-caps function and `loadLayoutPreview`) against scripted fakes of the page: the value in
// use, the parts Octo cannot read, a value the environment sets, and the line for a proxy Octo
// does not trust.
//
//   node --test octo/wwwroot/admin/tests/trusted_proxies.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const block = slice('function renderTrustedProxies()', 'async function loadLayoutPreview(');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

// An element whose words are its own text or the parts put into it.
function element(extra = {}) {
  let text = '';
  let parts = [];
  const attributes = {};
  return {
    hidden: false,
    value: '',
    disabled: false,
    attributes,
    get textContent() { return parts.length ? parts.map(part => part.textContent ?? part).join(' ') : text; },
    set textContent(words) { text = words; parts = []; },
    get parts() { return parts; },
    replaceChildren(...next) { parts = next; },
    setAttribute(name, value) { attributes[name] = value; },
    removeAttribute(name) { delete attributes[name]; },
    closest: () => null,
    ...extra,
  };
}

function page(trustedProxies) {
  const bar = element();
  const form = { querySelector: selector => (selector === '.form-actions' ? bar : null) };
  const elements = {
    'f-trusted-proxies': element({ closest: selector => (selector === 'form' ? form : null) }),
    'trusted-proxies-environment': element({ hidden: true }),
    'trusted-proxies-rejected': element({ hidden: true }),
    'trusted-proxies-fix': element({ hidden: true }),
  };
  const context = {
    currentSettings: trustedProxies === undefined ? {} : { _meta: { TrustedProxies: trustedProxies } },
    document: {
      getElementById: id => elements[id] ?? null,
      createElement: tag => element({ tag }),
    },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, elements, bar };
}

test('the field shows the value in use and nothing else when all is well', () => {
  const { context, elements } = page({ Value: '127.0.0.0/8, ::1/128', Rejected: [], FromEnvironment: false, Fix: null });
  context.renderTrustedProxies();
  assert.equal(elements['f-trusted-proxies'].value, '127.0.0.0/8, ::1/128');
  assert.equal(elements['f-trusted-proxies'].disabled, false);
  assert.equal(elements['trusted-proxies-environment'].hidden, true);
  assert.equal(elements['trusted-proxies-rejected'].hidden, true);
  assert.equal(elements['trusted-proxies-fix'].hidden, true);
});

test('the parts Octo cannot read are named, and said to be ignored', () => {
  const { context, elements } = page({ Value: '10.0.0.0/8, nonsense', Rejected: ['nonsense'], FromEnvironment: false, Fix: null });
  context.renderTrustedProxies();
  assert.equal(elements['trusted-proxies-rejected'].hidden, false);
  assert.ok(elements['trusted-proxies-rejected'].textContent.includes('"nonsense"'));
  assert.ok(elements['trusted-proxies-rejected'].textContent.includes('ignores it'));
  const two = page({ Value: 'a b', Rejected: ['a', 'b'], FromEnvironment: false, Fix: null });
  two.context.renderTrustedProxies();
  assert.ok(two.elements['trusted-proxies-rejected'].textContent.includes('"a", "b"'));
  assert.ok(two.elements['trusted-proxies-rejected'].textContent.includes('ignores them'));
});

test('the settings save draws the card again from the new answer', () => {
  assert.match(
    source,
    /renderSetupChecklist\(\);\s*if \(form\.id === 'trusted-proxies-form'\) renderTrustedProxies\(\);/,
    'the submit handler calls renderTrustedProxies for the card'
  );
  assert.ok(source.includes('id="trusted-proxies-form"') === false, 'the id lives in index.html, not admin.js');
  assert.ok(html.includes('id="trusted-proxies-form"'));
});

test('the parts Octo cannot read mark the field, until there are none', () => {
  const { context, elements } = page({ Value: '10.0.0.0/8, nonsense', Rejected: ['nonsense'], FromEnvironment: false, Fix: null });
  context.renderTrustedProxies();
  assert.equal(elements['f-trusted-proxies'].attributes['aria-invalid'], 'true');
  context.currentSettings = { _meta: { TrustedProxies: { Value: '10.0.0.0/8', Rejected: [], FromEnvironment: false, Fix: null } } };
  context.renderTrustedProxies();
  assert.equal('aria-invalid' in elements['f-trusted-proxies'].attributes, false);
  assert.match(html, /id="f-trusted-proxies"[^>]*aria-describedby="trusted-proxies-rejected"/, 'the field is described by the line');
});

test('Undo draws the line again for a saved value Octo cannot read all of', () => {
  assert.match(
    source,
    /forEach\(el => \{ el\.hidden = true; \}\);\s*if \(form\.id === 'trusted-proxies-form'\) renderTrustedProxies\(\);/,
  );
});

test('More hangs on the line every state shows, not on the environment\'s', () => {
  const card = html.slice(html.indexOf('id="trusted-proxies-form"'));
  const row = card.slice(0, card.indexOf('</form>'));
  assert.match(row, /<div class="set-info-d">Addresses or networks[^<]*<\/div>\s*<div class="set-info-more">/);
  assert.ok(row.indexOf('class="set-info-more"') < row.indexOf('id="trusted-proxies-environment"'));
});

test('a value the environment sets is read-only and says so', () => {
  const { context, elements } = page({ Value: '10.0.0.0/8', Rejected: [], FromEnvironment: true, Fix: null });
  context.renderTrustedProxies();
  assert.equal(elements['f-trusted-proxies'].disabled, true);
  assert.equal(elements['trusted-proxies-environment'].hidden, false);
});

test('a value the environment sets offers no Save, and one the page sets does', () => {
  const { context, bar } = page({ Value: '10.0.0.0/8', Rejected: [], FromEnvironment: true, Fix: null });
  context.renderTrustedProxies();
  assert.equal(bar.hidden, true);
  context.currentSettings = { _meta: { TrustedProxies: { Value: '10.0.0.0/8', Rejected: [], FromEnvironment: false, Fix: null } } };
  context.renderTrustedProxies();
  assert.equal(bar.hidden, false);
  assert.ok(
    source.includes("if (form && submit && !submit.disabled && !submit.closest('[hidden]')) form.requestSubmit(submit);"),
    'the save key does not press a Save that is not shown',
  );
});

test('the value to copy sits whole in its own piece of the line', () => {
  const here = page({
    Value: '127.0.0.0/8',
    Rejected: [],
    FromEnvironment: false,
    Fix: 'Octo does not trust a proxy at 172.18.0.5. Set Trusted proxies below to "127.0.0.0/8, 172.18.0.5".',
  });
  here.context.renderTrustedProxies();
  const [before, value, ...none] = here.elements['trusted-proxies-fix'].parts;
  assert.equal(before, 'Octo does not trust a proxy at 172.18.0.5. Set Trusted proxies below to:');
  assert.equal(value.tag, 'code');
  assert.equal(value.textContent, '127.0.0.0/8, 172.18.0.5');
  assert.deepEqual(none, [], 'no full stop left on a line of its own');

  const environment = page({
    Value: '10.0.0.0/8',
    Rejected: [],
    FromEnvironment: true,
    Fix: 'Set FAMILY__TRUSTEDPROXIES to "10.0.0.0/8, 172.18.0.5" and restart Octo.',
  });
  environment.context.renderTrustedProxies();
  const [set, code, rest] = environment.elements['trusted-proxies-fix'].parts;
  assert.equal(set, 'Set FAMILY__TRUSTEDPROXIES to');
  assert.equal(code.textContent, '10.0.0.0/8, 172.18.0.5');
  assert.equal(rest, 'and restart Octo.');
});

test("the line for a proxy Octo does not trust shows while there is one, and hides after", () => {
  const line = 'Octo is reached through a proxy at 172.18.0.5 that it does not trust.';
  const { context, elements } = page({ Value: '127.0.0.0/8', Rejected: [], FromEnvironment: false, Fix: line });
  context.renderTrustedProxies();
  assert.equal(elements['trusted-proxies-fix'].hidden, false);
  assert.equal(elements['trusted-proxies-fix'].textContent, line);
  context.currentSettings = { _meta: { TrustedProxies: { Value: '127.0.0.0/8', Rejected: [], FromEnvironment: false, Fix: null } } };
  context.renderTrustedProxies();
  assert.equal(elements['trusted-proxies-fix'].hidden, true);
  assert.equal(elements['trusted-proxies-fix'].textContent, '');
});

test('an older server with no TrustedProxies leaves the card as it is', () => {
  const { context, elements } = page(undefined);
  elements['f-trusted-proxies'].value = 'typed';
  context.renderTrustedProxies();
  assert.equal(elements['f-trusted-proxies'].value, 'typed');
});
