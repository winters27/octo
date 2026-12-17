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

test('every platform has its app out, Mac too, and a tile that opens it', () => {
  for (const row of apps.data.rows) assert.ok(row.actions.length > 0 && !row.soon, row.id);
  const mac = links(apps.tiles(doc)).find(node => all(node).some(part => part.textContent === 'For Apple silicon'));
  assert.equal(mac.href, 'https://github.com/winters27/octo-player/releases/latest');
});

test('every link opens in a new tab with noopener', () => {
  for (const root of [apps.tiles(doc), apps.list(doc), apps.deviceList(doc, 'android')]) {
    const found = links(root);
    assert.ok(found.length >= 4);
    for (const link of found) { assert.equal(link.target, '_blank'); assert.equal(link.rel, 'noopener'); }
  }
});

test('the Family list puts this device first, fills only its plain main button, and folds the rest', () => {
  const filledIn = root => all(root).filter(node => node.tag === 'a' && /btn-primary/.test(node.className));
  assert.deepEqual(filledIn(apps.deviceList(doc, 'windows')).map(node => node.textContent), ['Get it on GitHub']);
  assert.deepEqual(filledIn(apps.deviceList(doc, 'android')), [], 'a get pill stays glass so its store mark keeps its color');
  const root = apps.deviceList(doc, 'iphone', { android: new Node('div') });
  assert.deepEqual(filledIn(root), []);
  assert.equal(all(root.children[0]).find(node => node.className === 'get-label').textContent, 'Get the iPhone beta');
  const first = root.children[0];
  assert.ok(all(first).some(node => node.textContent === 'This device'));
  assert.equal(root.children[1].tag, 'details');
  assert.ok(all(root.children[1]).some(node => node.className === 'app-row-group'), 'the F-Droid address sits under the Android row');
});

test('the About list fills nothing, and the two get pills are a matching pair of glass pills', () => {
  assert.deepEqual(links(apps.list(doc)).filter(node => /btn-primary/.test(node.className)), []);
  const pills = links(apps.list(doc)).filter(node => /\bbtn-get\b/.test(node.className));
  assert.deepEqual(pills.map(node => all(node).find(child => child.className === 'get-label').textContent), ['Get the iPhone beta', 'Get it for Android']);
  for (const pill of pills) assert.match(pill.className, /^btn btn-get btn-ghost\b/);
});

test('the get pills carry the site wording, and only the F-Droid one has an arrow', () => {
  const pills = links(apps.list(doc)).filter(node => /btn-get/.test(node.className));
  const subs = pills.map(node => all(node).find(child => child.className === 'get-sub').textContent);
  assert.deepEqual(subs, ['on TestFlight', 'via our F\u2011Droid repo']);
  assert.deepEqual(pills.map(node => all(node).some(child => /\bout\b/.test(child.attrs.class || ''))), [false, true]);
  const quiet = links(apps.list(doc)).filter(node => /btn-ghost/.test(node.className)).map(node => node.textContent);
  assert.ok(quiet.includes('Sideload the .ipa') && quiet.includes('APK on GitHub'));
});

test('Android has no Copy repo button anywhere: its get pill links out to our F-Droid repo', () => {
  const android = apps.data.rows.find(row => row.id === 'android');
  assert.deepEqual(android.actions.map(action => action.label), ['shared.apps.android_get', 'shared.apps.android_apk']);
  assert.equal(android.actions[0].sub, 'shared.apps.android_get_sub');
  const words = JSON.parse(readFileSync(new URL('../../i18n/shared/en.json', import.meta.url), 'utf8')).strings;
  assert.deepEqual(android.actions.map(action => words[action.label]), ['Get it for Android', 'APK on GitHub']);
  assert.equal(words[android.actions[0].sub], 'via our F‑Droid repo');
  assert.equal(android.actions[0].href, 'https://winters27.github.io/octo/fdroid/');
  for (const root of [apps.tiles(doc), apps.list(doc), apps.deviceList(doc, 'android'), apps.deviceList(doc, 'iphone')]) {
    assert.deepEqual(all(root).filter(node => node.tag === 'button'), [], 'no button in the apps table');
    assert.equal(all(root).some(node => /Copy/.test(node.textContent)), false, 'no copy wording');
  }
  const source = readFileSync(new URL('../../apps.js', import.meta.url), 'utf8');
  assert.doesNotMatch(source, /Copy repo|fingerprint=/);
});

test('the Family join list shows the F-Droid repository address under Android with no copy button', () => {
  const common = readFileSync(new URL('../../family/common.js', import.meta.url), 'utf8');
  const getOcto = common.slice(common.indexOf('F.getOcto = function'), common.indexOf('};', common.indexOf('F.getOcto = function')));
  assert.match(getOcto, /F\.table\(F\.row\(F\.t\('family\.getocto\.repository'\), F\.FDROID_REPO\)\)/);
  assert.match(getOcto, /apps\.deviceList\(document, here, \{ android: repository \}\)/);
  assert.doesNotMatch(getOcto, /F\.secret|copy|Copy/);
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

const APPLE_PATH = 'M12.152 6.896c-.948 0-2.415-1.078-3.96-1.04';
const FDROID_PATH = 'M20.472,10.081H3.528c-0.877,0-1.589,0.711-1.589,1.589';
const pathsIn = root => all(root).filter(node => node.tag === 'path');

test('iPhone and Mac show the Apple logo in ink, on the tiles, the About list and the Family list', () => {
  assert.deepEqual(apps.data.rows.find(row => row.id === 'iphone').icon, ['apple']);
  assert.deepEqual(apps.data.rows.find(row => row.id === 'mac').icon, ['apple']);
  const apple = apps.glyph(doc, 'apple');
  assert.equal(apple.attrs.viewBox, '0 0 24 24');
  assert.equal(apple.attrs.fill, 'currentColor');
  assert.ok(pathsIn(apple)[0].attrs.d.startsWith(APPLE_PATH));
  assert.equal(pathsIn(apple)[0].attrs.fill, undefined, 'the Apple logo takes the ink color');
  const tiles = apps.tiles(doc);
  for (const name of ['iPhone', 'Mac']) {
    const tile = tiles.children.find(node => node.children.some(child => child.textContent === name));
    assert.ok(pathsIn(tile).some(path => path.attrs.d.startsWith(APPLE_PATH)), `${name} tile`);
  }
  for (const root of [apps.list(doc), apps.deviceList(doc, 'mac')]) {
    const icons = all(root).filter(node => node.className === 'app-row-ico');
    assert.ok(pathsIn(icons[0]).some(path => path.attrs.d.startsWith(APPLE_PATH)));
    assert.ok(icons.filter(ico => pathsIn(ico).some(path => path.attrs.d.startsWith(APPLE_PATH))).length === 2, 'iPhone and Mac rows');
  }
});

test('the get pills carry their marks before the label: Apple\'s TestFlight icon for iPhone, the F-Droid mark in its own blue for Android', () => {
  const pillOf = (root, label) => links(root).find(node => /\bbtn-get\b/.test(node.className) && all(node).some(child => child.textContent === label));
  for (const root of [apps.list(doc), apps.deviceList(doc, 'android'), apps.deviceList(doc, 'iphone')]) {
    const iphone = pillOf(root, 'Get the iPhone beta');
    const android = pillOf(root, 'Get it for Android');
    for (const pill of [iphone, android]) {
      assert.match(pill.className, /\bhas-mark\b/);
      assert.equal(pill.children[0].attrs.class, 'get-mark');
      assert.equal(pill.children[1].className, 'get-text');
    }
    const testflight = iphone.children[0];
    assert.equal(testflight.tag, 'img');
    assert.deepEqual(
      { src: testflight.attrs.src, srcset: testflight.attrs.srcset, width: testflight.attrs.width, height: testflight.attrs.height, alt: testflight.attrs.alt },
      { src: '/brand/testflight-40.png', srcset: '/brand/testflight-40.png 2x, /brand/testflight-60.png 3x', width: '20', height: '20', alt: '' },
    );
    assert.equal(pathsIn(iphone).length, 0, 'no Apple logo in the iPhone pill: the TestFlight icon took that slot');
    assert.ok(pathsIn(android.children[0])[0].attrs.d.startsWith(FDROID_PATH));
    assert.equal(pathsIn(android.children[0])[0].attrs.fill, '#1976D2');
    assert.match(android.children[2].attrs.class, /\bout\b/);
    assert.equal(all(root).filter(node => node.attrs.class === 'get-mark').length, 2, 'one mark per get pill, nothing else');
  }
  const css = readFileSync(new URL('../admin.css', import.meta.url), 'utf8');
  assert.match(css, /\.btn\.btn-get\.has-mark \{ height: 56px; padding: 0 var\(--s-2xl\); justify-content: flex-start; gap: var\(--s-m\); \}/);
  assert.match(css, /\.btn-get\.has-mark \.out \{ width: 15px; height: 15px;/);
});

test('a pill mark stays 20 x 20: no tap-target or other size rule reaches it', () => {
  const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
  const admin = read('../admin.css');
  assert.match(admin, /\.btn-get \.get-mark \{ width: 20px; height: 20px; min-width: 0; min-height: 0; flex: 0 0 auto; align-self: center; \}/);
  const rules = css => [...css.replace(/\/\*[\s\S]*?\*\//g, '').matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(m => ({ selector: m[1].trim(), body: m[2] }));
  const sizes = /(^|;|\s)(min-|max-)?(width|height|inline-size|block-size)\s*:/;
  for (const [name, css] of [['admin.css', admin], ['family.css', read('../../family/family.css')]]) {
    const reaching = rules(css).filter(rule => sizes.test(rule.body)
      && rule.selector.split(',').map(part => part.trim()).some(part => part === 'img' || part === '*' || /get-mark/.test(part)
        || /(^|[\s>])(a|\.btn[\w-]*|\.has-mark)(:[\w-]+)?\s*>?\s*(img|\*|svg)$/.test(part)
        || /(^|\s)\.(app-row|app-row-actions|app-list|app-others|app-row-group|apps-block|fam-gap)\s+(img|\*|svg)$/.test(part)));
    const others = reaching.filter(rule => rule.selector !== '.btn-get .get-mark').map(rule => `${name}: ${rule.selector}`);
    assert.deepEqual(others, [], 'only the mark\'s own rule sizes it');
  }
  const png = file => readFileSync(new URL(`../../brand/${file}`, import.meta.url));
  for (const [file, side] of [['testflight-40.png', 40], ['testflight-60.png', 60]]) {
    const bytes = png(file);
    assert.equal(bytes.toString('latin1', 1, 4), 'PNG', file);
    assert.deepEqual([bytes.readUInt32BE(16), bytes.readUInt32BE(20)], [side, side], `${file} is ${side} x ${side}`);
  }
});
