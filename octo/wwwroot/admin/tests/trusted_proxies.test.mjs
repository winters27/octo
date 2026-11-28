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

function element(extra = {}) {
  return { hidden: false, textContent: '', value: '', disabled: false, ...extra };
}

function page(trustedProxies) {
  const elements = {
    'f-trusted-proxies': element(),
    'trusted-proxies-environment': element({ hidden: true }),
    'trusted-proxies-rejected': element({ hidden: true }),
    'trusted-proxies-fix': element({ hidden: true }),
  };
  const context = {
    currentSettings: trustedProxies === undefined ? {} : { _meta: { TrustedProxies: trustedProxies } },
    document: { getElementById: id => elements[id] ?? null },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, elements };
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
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.ok(html.includes('id="trusted-proxies-form"'));
});

test('a value the environment sets is read-only and says so', () => {
  const { context, elements } = page({ Value: '10.0.0.0/8', Rejected: [], FromEnvironment: true, Fix: null });
  context.renderTrustedProxies();
  assert.equal(elements['f-trusted-proxies'].disabled, true);
  assert.equal(elements['trusted-proxies-environment'].hidden, false);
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
