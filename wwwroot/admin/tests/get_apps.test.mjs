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

test('five platforms, each once, and every link goes to octoplayer.app or the F-Droid address', () => {
  assert.deepEqual(apps.data.rows.map(row => row.id), ['iphone', 'android', 'windows', 'mac', 'linux']);
  const allowed = /^(https:\/\/octoplayer\.app\/|https:\/\/winters27\.github\.io\/octo\/fdroid\/$)/;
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
  assert.equal(filled[0].textContent, 'How to join');
  const first = root.children[0];
  assert.ok(all(first).some(node => node.textContent === 'This device'));
  assert.equal(root.children[1].tag, 'details');
  assert.ok(all(root.children[1]).some(node => node.className === 'app-row-group'), 'the F-Droid address sits under the Android row');
});

test('the About list fills no row', () => {
  assert.equal(links(apps.list(doc)).filter(node => /btn-primary/.test(node.className)).length, 0);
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

test("the apps are drawn with plain glyphs: no brand artwork and no brand colors", () => {
  const source = readFileSync(new URL("../../apps.js", import.meta.url), "utf8");
  assert.doesNotMatch(source, /fill: "#|fill="#|\b(apple|windows|ubuntu|fedora|arch|testflight|fdroid): \{/);
  for (const row of apps.data.rows) assert.match(row.icon, /^(phone|android|desktop|laptop|terminal)$/);
});
