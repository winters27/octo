// Get the apps: the one table that draws the Status tiles, the About list and the Family list.
//
//   node --test wwwroot/admin/tests/get_apps.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { test } from 'node:test';

const apps = createRequire(import.meta.url)('../../apps.js');

class Node {
  constructor(tag) { this.tag = tag; this.children = []; this.attrs = {}; this.className = ''; this.textContent = ''; this.href = ''; this.target = ''; this.rel = ''; }
  setAttribute(name, value) { this.attrs[name] = value; }
  appendChild(child) { this.children.push(child); return child; }
  walk(visit) { visit(this); this.children.forEach(child => child.walk(visit)); }
}
const doc = { createElement: tag => new Node(tag), createElementNS: (_, tag) => new Node(tag) };
const all = root => { const out = []; root.walk(node => out.push(node)); return out; };
const links = root => all(root).filter(node => node.tag === 'a');

test('five platforms, each once, and every link goes to octoplayer.app, the F-Droid address or the apps releases', () => {
  assert.deepEqual(apps.data.rows.map(row => row.id), ['iphone', 'android', 'windows', 'mac', 'linux']);
  const allowed = /^(https:\/\/octoplayer\.app\/|https:\/\/winters27\.github\.io\/octo\/fdroid\/$|https:\/\/github\.com\/winters27\/octo-player\/releases\/latest$)/;
  for (const row of apps.data.rows) for (const action of row.actions) assert.match(action.href, allowed, row.id);
});

test('Mac has no link until its app is out', () => {
  assert.deepEqual(apps.data.rows.find(row => row.id === 'mac').actions, []);
  const mac = all(apps.tiles(doc)).find(node => node.className === 'app-tile soon');
  assert.ok(mac && mac.tag === 'div');
});

test('every link opens in a new tab with noopener', () => {
  for (const root of [apps.tiles(doc), apps.list(doc), apps.deviceList(doc, 'android')]) {
    const found = links(root);
    assert.ok(found.length >= 4);
    for (const link of found) { assert.equal(link.target, '_blank'); assert.equal(link.rel, 'noopener'); }
  }
});

test('the Family list puts this device first with the only filled button, and folds the rest', () => {
  const root = apps.deviceList(doc, 'iphone', { android: new Node('div') });
  const nodes = all(root);
  const filled = nodes.filter(node => node.tag === 'a' && /btn-primary/.test(node.className));
  assert.equal(filled.length, 1);
  assert.equal(all(filled[0]).find(node => node.className === 'get-label').textContent, 'Get the iPhone beta');
  const first = root.children[0];
  assert.ok(all(first).some(node => node.textContent === 'This device'));
  assert.equal(root.children[1].tag, 'details');
  assert.ok(all(root.children[1]).some(node => node.className === 'app-row-group'), 'the F-Droid address sits under the Android row');
});

test('the About list fills only the two get pills, as a matching pair', () => {
  const filled = links(apps.list(doc)).filter(node => /btn-primary/.test(node.className));
  assert.deepEqual(filled.map(node => all(node).find(child => child.className === 'get-label').textContent), ['Get the iPhone beta', 'Get it for Android']);
});

test('the get pills carry the site wording, and only the F-Droid one has an arrow', () => {
  const pills = links(apps.list(doc)).filter(node => /btn-get/.test(node.className));
  const subs = pills.map(node => all(node).find(child => child.className === 'get-sub').textContent);
  assert.deepEqual(subs, ['on TestFlight, opening soon', 'via our F\u2011Droid repo']);
  assert.deepEqual(pills.map(node => all(node).some(child => /\bout\b/.test(child.attrs.class || ''))), [false, true]);
  const quiet = links(apps.list(doc)).filter(node => /btn-ghost/.test(node.className)).map(node => node.textContent);
  assert.ok(quiet.includes('Sideload the .ipa') && quiet.includes('APK on GitHub'));
});

test('this device is read from the browser', () => {
  assert.equal(apps.thisDevice('Mozilla/5.0 (Linux; Android 14; Pixel)', 5), 'android');
  assert.equal(apps.thisDevice('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)', 5), 'iphone');
  assert.equal(apps.thisDevice('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', 5), 'iphone');
  assert.equal(apps.thisDevice('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', 0), 'mac');
  assert.equal(apps.thisDevice('Mozilla/5.0 (Windows NT 10.0; Win64; x64)', 0), 'windows');
  assert.equal(apps.thisDevice('Mozilla/5.0 (X11; Linux x86_64)', 0), 'linux');
});

test('the dashboard and both Family pages load the table, and the About row follows the address', () => {
  const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
  assert.match(read('../index.html'), /<script src="\/apps\.js"><\/script>/);
  for (const page of ['join', 'signin']) assert.match(read(`../../family/${page}.html`), /<script src="\/apps\.js" defer><\/script>/);
  const admin = read('../admin.js');
  assert.match(admin, /apps-signin-address/);
  assert.match(admin, /bindCopy\('copy-apps-signin-address'/);
  assert.doesNotMatch(read('../../family/common.js'), /ask whoever runs this server for the TestFlight/);
});

test('iPhone and Mac use plain phone and laptop icons, never an Apple, TestFlight or F-Droid mark', () => {
  const source = readFileSync(new URL('../../apps.js', import.meta.url), 'utf8');
  assert.deepEqual(apps.data.rows.find(row => row.id === 'iphone').icon, ['phone']);
  assert.deepEqual(apps.data.rows.find(row => row.id === 'mac').icon, ['laptop']);
  assert.doesNotMatch(source, /\b(apple|testflight|fdroid|f-droid): \{/i);
});
