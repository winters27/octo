// The Soulseek page's Sharing card: the line shown when Soulseek cannot be reached, the words that
// no longer name slskd, and the markup that holds the card while Use Soulseek is off. Runs the
// block of admin.js between `const shareSize` and `const SHARING_CHECK_FAILED` against a fake page.
//
//   node --test octo/wwwroot/admin/tests/share_line.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const start = source.indexOf('const shareSize');
const end = source.indexOf('const SHARING_CHECK_FAILED', start);
assert.ok(start > 0 && end > start, 'the Sharing block is in admin.js');
const block = source.slice(start, end);

function element(extra = {}) {
  const attributes = new Set();
  return {
    textContent: '',
    innerHTML: '',
    hidden: false,
    checked: false,
    children: null,
    attributes,
    closest: () => null,
    toggleAttribute(name, force) {
      if (force) attributes.add(name); else attributes.delete(name);
      return !!force;
    },
    replaceChildren(...children) { this.children = children; },
    ...extra,
  };
}

function page({ settings = { Soulseek: { Enabled: true } }, busy = false } = {}) {
  const urlField = { scrolled: 0, focused: 0, scrollIntoView() { this.scrolled += 1; }, focus() { this.focused += 1; } };
  const elements = {
    'share-line': element(),
    'share-facts': element(),
    'share-warnings': element(),
    'share-switch': element(),
    'share-rescan': element(),
    'share-test-port': element(),
    'f-slskd-url': urlField,
  };
  const context = {
    document: {
      getElementById: id => elements[id] ?? null,
      querySelector: () => null,
      createElement: () => {
        const listeners = {};
        return { type: '', className: '', textContent: '', addEventListener: (name, fn) => { listeners[name] = fn; }, click: () => listeners.click() };
      },
    },
    currentSettings: settings,
    esc: value => String(value ?? ''),
    inlineBusy: key => busy && key === 'share',
    clearTimeout() {},
    setTimeout() { return 1; },
    loadSharing() {},
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, elements, urlField };
}

const REACHABLE = {
  reachable: true,
  folders: [{ path: '/music' }],
  files: 10,
  directories: 2,
  uploads: { sending: 0, waiting: 0, files: 0, failed: 0, people: 0, bytes: 0 },
  switch: { on: true },
  port: { state: 'Off', port: 50300 },
  listenPort: 50300,
  rescanMinutes: 0,
};

test('when Soulseek cannot be reached the line says so and links to the Connection fields', () => {
  const { context, elements, urlField } = page();
  context.renderSharing({ reachable: false });
  const [text, link, dot] = elements['share-line'].children;
  assert.equal(text, "Octo can't reach Soulseek. Test the address and sign-in under ");
  assert.equal(link.textContent, 'Connection');
  assert.equal(link.className, 'link-button');
  assert.equal(dot, '.');
  link.click();
  assert.deepEqual([urlField.scrolled, urlField.focused], [1, 1], 'the link brings the address field into view and focuses it');
  assert.ok(elements['share-switch'].attributes.has('disabled'), 'the switch waits while nothing answers');
});

test('the line stays silent while Use Soulseek is saved off', () => {
  const { context, elements } = page({ settings: { Soulseek: { Enabled: false } } });
  elements['share-line'].textContent = 'old words';
  context.renderSharing({ reachable: false });
  assert.equal(elements['share-line'].textContent, '');
  assert.equal(elements['share-line'].children, null);
});

test('a control inside a held section is never switched back on by the report', () => {
  const { context, elements } = page();
  elements['share-rescan'].closest = selector => (selector === '.is-held' ? {} : null);
  elements['share-rescan'].attributes.add('disabled');
  context.renderSharing(REACHABLE);
  assert.ok(elements['share-rescan'].attributes.has('disabled'), 'the hold stays');
});

test('the share switch is left alone while its own save is running', () => {
  const idle = page();
  idle.context.renderSharing({ ...REACHABLE, switch: { on: true } });
  assert.equal(idle.elements['share-switch'].checked, true);
  const busy = page({ busy: true });
  busy.elements['share-switch'].checked = false;
  busy.context.renderSharing({ ...REACHABLE, switch: { on: true } });
  assert.equal(busy.elements['share-switch'].checked, false, 'the answer of an older read does not undo a change in flight');
});

test('the facts and the scan line use plain words', () => {
  const { context, elements } = page();
  context.renderSharing({ ...REACHABLE, scanning: true, scanProgress: 0.5, uploadSlots: null });
  assert.ok(elements['share-line'].textContent.includes(' Soulseek is reading your folders now (50%).'));
  const facts = elements['share-facts'].innerHTML;
  assert.ok(facts.includes('50300, not tested (the port check is off)'), facts);
  assert.ok(facts.includes('<dd>not known, no speed limit</dd>'), facts);
  assert.ok(facts.includes('<dd>when Soulseek starts, or when you press Rescan</dd>'), facts);
});

test('no sentence in the sharing code names slskd except the file name slskd.yml and an element id', () => {
  const literals = block.match(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`/g) ?? [];
  const offenders = literals.filter(literal => /slskd/i.test(literal.replace(/slskd\.yml|f-slskd-[a-z-]+/g, '')));
  assert.deepEqual(offenders, []);
});

test('the Sharing section is held by Use Soulseek and says so', () => {
  const open = html.indexOf('<div class="set-section" data-depends-on="f-slskd-enabled">');
  assert.ok(open > 0, 'the Sharing section depends on the Use Soulseek switch');
  const close = html.indexOf('<details class="set-section set-fold">', open);
  const section = html.slice(open, close);
  assert.ok(section.includes('<h3 class="set-title">Sharing</h3>'));
  assert.ok(/<div class="set-row[^"]*" data-held-only hidden>/.test(section), 'a line that shows only while held');
  assert.ok(section.includes('Soulseek is off. Turn on Use Soulseek above to share.'));
  assert.ok(/id="share-rescan" data-held-too>/.test(section), 'Rescan is held with the section');
  assert.ok(section.includes('id="f-port-check" name="Soulseek.CheckListenPort"'));
});
