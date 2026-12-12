// The apps address on Status: which of the five "On this network" cases the page is in, where
// each draws, the hint, "Away from home" with and without an address, and the Lidarr webhook
// line. The block is the part of admin.js from `function normalizeAddress` to the page headers.
//
//   node --test wwwroot/admin/tests/app_address.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const start = admin.indexOf('function normalizeAddress(raw)');
const end = admin.indexOf('// Page headers, the folded sidebar, and hints');
assert.ok(start > 0 && end > start, 'the address block is in admin.js');
const block = admin.slice(start, end);

const IDS = ['octo-address', 'octo-address-words', 'copy-octo-address', 'octo-address-hint', 'lidarr-webhook-address',
  'copy-lidarr-webhook-address', 'octo-public-address-row', 'octo-public-address', 'octo-public-address-words',
  'octo-public-address-set', 'copy-octo-public-address'];

function page({ url, status = null, settings = null, secure = true, fieldCopy = true }) {
  const here = new URL(url);
  const elements = Object.fromEntries(IDS.map(id => [id, { hidden: false, textContent: '', listeners: {},
    addEventListener(kind, fn) { this.listeners[kind] = fn; }, querySelector: () => null,
    closest: () => null }]));
  const copied = [];
  const field = { style: {}, setAttribute() {}, focus() {}, select() {}, setSelectionRange() {}, remove() {} };
  const context = {
    location: { protocol: here.protocol, hostname: here.hostname, port: here.port, origin: here.origin },
    window: { isSecureContext: secure },
    document: {
      getElementById: id => elements[id] ?? null,
      createElement: () => field,
      body: { appendChild(el) { Object.defineProperty(el, 'copiedFromField', { value: el.value, configurable: true }); } },
      activeElement: null,
      execCommand: () => {
        if (fieldCopy) copied.push(field.value);
        return fieldCopy;
      },
    },
    navigator: secure ? { clipboard: { writeText: async text => { copied.push(text); } } } : {},
    setTimeout: () => 0,
    lastStatus: status,
    currentSettings: settings,
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, elements, copied };
}

const split = (extra = {}) => ({ appAddress: { split: true, adminPort: 5274, appPort: 4533, appPortGuessed: false, publicUrl: null, ...extra } });

test('before the first status read the address is being found, with no Copy', () => {
  const { elements } = page({ url: 'http://192.168.1.5:5274/admin/' });
  assert.equal(elements['octo-address-words'].textContent, 'Finding the address…');
  assert.equal(elements['octo-address-words'].hidden, false);
  assert.equal(elements['octo-address'].hidden, true);
  assert.equal(elements['copy-octo-address'].hidden, true);
});

test('opened on this machine, any install: the sentence with the port, never a loopback address', () => {
  for (const url of ['http://localhost:5274/admin/', 'http://127.0.0.1:5274/admin/', 'http://127.1.2.3:5274/', 'http://[::1]:5274/']) {
    const one = page({ url, status: { appAddress: null } });
    one.context.renderOctoAddresses();
    assert.equal(one.elements['octo-address-words'].textContent, "Use this server's network address with port 5274.", url);
    assert.equal(one.elements['copy-octo-address'].hidden, true);
    assert.equal(one.elements['octo-address'].hidden, true);
  }
  const two = page({ url: 'http://localhost:5274/admin/', status: split() });
  two.context.renderOctoAddresses();
  assert.equal(two.elements['octo-address-words'].textContent, "Use this server's network address with port 4533.");
});

test('no appAddress, or one port: the address the page was opened on, with Copy', async () => {
  for (const status of [{}, { appAddress: { split: false, adminPort: 5274, appPort: 5274, appPortGuessed: false, publicUrl: null } }]) {
    const one = page({ url: 'http://192.168.1.5:5274/admin/', status });
    one.context.renderOctoAddresses();
    assert.equal(one.elements['octo-address'].textContent, 'http://192.168.1.5:5274');
    assert.equal(one.elements['octo-address'].hidden, false);
    assert.equal(one.elements['octo-address-words'].hidden, true);
    assert.equal(one.elements['copy-octo-address'].hidden, false);
    await one.elements['copy-octo-address'].listeners.click();
    assert.deepEqual(one.copied, ['http://192.168.1.5:5274']);
  }
});

test('a guessed port gives the sentence and a hint that follows the outside address', () => {
  const unset = page({ url: 'http://192.168.1.5:5274/admin/', status: split({ appPortGuessed: true }) });
  unset.context.renderOctoAddresses();
  assert.equal(unset.elements['octo-address-words'].textContent, "Use this server's network address with port 4533.");
  assert.equal(unset.elements['octo-address-hint'].textContent,
    'This is the port Octo listens on. If Docker maps it to a different port, use that one, or set the outside address on Music server.');
  assert.equal(unset.elements['octo-address-hint'].hidden, false);
  assert.equal(unset.elements['copy-octo-address'].hidden, true);
  const set = page({ url: 'http://192.168.1.5:5274/admin/', status: split({ appPortGuessed: true, publicUrl: 'https://music.example.com' }) });
  set.context.renderOctoAddresses();
  assert.equal(set.elements['octo-address-hint'].textContent,
    'This is the port Octo listens on. If Docker maps it to a different port, use that one.');
});

test('split: opened on another port gives the sentence; opened on the admin port gives the app address with Copy', () => {
  const other = page({ url: 'http://192.168.1.5:8080/admin/', status: split() });
  other.context.renderOctoAddresses();
  assert.equal(other.elements['octo-address-words'].textContent, "Use this server's network address with port 4533.");
  assert.equal(other.elements['octo-address-hint'].hidden, true);
  assert.equal(other.elements['copy-octo-address'].hidden, true);
  const same = page({ url: 'http://192.168.1.5:5274/admin/', status: split() });
  same.context.renderOctoAddresses();
  assert.equal(same.elements['octo-address'].textContent, 'http://192.168.1.5:4533');
  assert.equal(same.elements['copy-octo-address'].hidden, false);
  assert.equal(same.elements['octo-address-words'].hidden, true);
  const v6 = page({ url: 'http://[fd00::5]:5274/admin/', status: split() });
  v6.context.renderOctoAddresses();
  assert.equal(v6.elements['octo-address'].textContent, 'http://[fd00::5]:4533', 'the host as the browser gives it, no added brackets');
});

test('Away from home shows the outside address with Copy, or Not set. with the way to set one', async () => {
  const set = page({ url: 'http://192.168.1.5:5274/', status: split({ publicUrl: 'music.example.com' }) });
  set.context.renderOctoAddresses();
  assert.equal(set.elements['octo-public-address'].textContent, 'https://music.example.com');
  assert.equal(set.elements['octo-public-address'].hidden, false);
  assert.equal(set.elements['octo-public-address-words'].hidden, true);
  assert.equal(set.elements['octo-public-address-set'].hidden, true);
  await set.elements['copy-octo-public-address'].listeners.click();
  assert.deepEqual(set.copied, ['https://music.example.com']);

  const none = page({ url: 'http://192.168.1.5:5274/', status: split() });
  none.context.renderOctoAddresses();
  assert.equal(none.elements['octo-public-address-row'].hidden, false, 'the row stays');
  assert.ok(readFileSync(new URL('../index.html', import.meta.url), 'utf8').includes('id="octo-public-address-words" hidden>Not set.</span>'), 'the words are in the page');
  assert.equal(none.elements['octo-public-address-words'].hidden, false);
  assert.equal(none.elements['octo-public-address-set'].hidden, false);
  assert.equal(none.elements['octo-public-address'].hidden, true);
  assert.equal(none.elements['copy-octo-public-address'].hidden, true);

  const older = page({ url: 'http://192.168.1.5:5274/', status: {}, settings: { Server: { PublicUrl: 'https://old.example.com/' } } });
  older.context.renderOctoAddresses();
  assert.equal(older.elements['octo-public-address'].textContent, 'https://old.example.com');
});

test('the Lidarr webhook line follows the apps address and never uses the outside address', () => {
  const url = page({ url: 'http://192.168.1.5:5274/admin/', status: split({ publicUrl: 'https://music.example.com' }) });
  assert.equal(url.context.lidarrWebhookAddress(), 'http://192.168.1.5:4533/api/lidarr/webhook');
  const words = page({ url: 'http://192.168.1.5:8080/admin/', status: split({ publicUrl: 'https://music.example.com' }) });
  assert.equal(words.context.lidarrWebhookAddress(), "Use this server's network address with port 4533, followed by /api/lidarr/webhook.");
  const finding = page({ url: 'http://192.168.1.5:5274/admin/' });
  assert.equal(finding.context.lidarrWebhookAddress(), 'Finding the address…');
  words.context.renderOctoAddresses();
  assert.equal(words.elements['copy-lidarr-webhook-address'].hidden, true);
});

test('the outside-address form is on Music server, not Status', () => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const status = html.slice(html.indexOf('data-pane="status"'), html.indexOf('data-pane="fetched"'));
  const music = html.slice(html.indexOf('data-pane="subsonic"'), html.indexOf('data-pane="lastfm"'));
  assert.ok(!status.includes('id="f-public-url"'));
  assert.ok(music.includes('id="f-public-url"') && music.includes('data-spot="public-address"'));
  assert.ok(status.includes('data-open-tab="subsonic/public-address"'));
});

test('on a plain http home address Copy still copies, through the page field', async () => {
  const one = page({ url: 'http://192.168.1.5:5274/admin/', status: {}, secure: false });
  one.context.renderOctoAddresses();
  const label = { textContent: 'Copy' };
  one.elements['copy-octo-address'].querySelector = () => label;
  await one.elements['copy-octo-address'].listeners.click();
  assert.deepEqual(one.copied, ['http://192.168.1.5:5274']);
  assert.equal(label.textContent, 'Copied');
});

test('when nothing can copy, the button says to press Ctrl+C instead of saying nothing', async () => {
  const one = page({ url: 'http://192.168.1.5:5274/admin/', status: {}, secure: false, fieldCopy: false });
  one.context.renderOctoAddresses();
  const label = { textContent: 'Copy' };
  one.elements['copy-octo-address'].querySelector = () => label;
  await one.elements['copy-octo-address'].listeners.click();
  assert.deepEqual(one.copied, []);
  assert.equal(label.textContent, 'Press Ctrl+C');
});
