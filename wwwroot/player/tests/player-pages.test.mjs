// The pages the player draws from their own files (player-pages.js): how a page is opened, the
// plain words for a failed call, dates in a zone west of UTC, address checks, the shell wiring in
// app.js and index.html, and the house rules on every page file.
//   node --test wwwroot/player/tests/player-pages.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

process.env.TZ = 'America/Los_Angeles';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const PAGE_FILES = ['player-pages.js', 'account.js', 'shares.js', 'radio-stations.js'];
const STYLE_FILES = ['player-pages.css', 'account.css', 'shares.css', 'radio-stations.css'];

function load(files = ['player-pages.js']) {
  const sandbox = { window: {}, URL, TextEncoder, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  for (const file of files) vm.runInContext(read(`../${file}`), sandbox, { filename: file });
  return sandbox.window;
}

test('a page opens in a fresh view, sets the address and the nav, and draws with the shell', async () => {
  const win = load();
  const Pages = win.OctoPlayerPages;
  const drawn = [];
  Pages.define('demo', { nav: 'explore', render: ctx => { drawn.push(ctx); return 'drawn'; } });
  assert.equal(Pages.has('demo'), true);
  assert.equal(Pages.has('nope'), false);
  assert.equal(Pages.has(''), false);

  const calls = [];
  const shell = {
    client: { name: 'client' },
    beginView: name => { calls.push(['view', name]); return { signal: 'sig', live: () => true }; },
    pushHash: hash => calls.push(['hash', hash]),
    setNavActive: nav => calls.push(['nav', nav]),
  };
  const host = Pages.host(shell);
  assert.equal(host.show({ name: 'demo' }), 'drawn');
  assert.deepEqual(calls, [['view', 'demo'], ['hash', '#/demo'], ['nav', 'explore']]);
  assert.equal(drawn[0].client.name, 'client');
  assert.equal(drawn[0].signal, 'sig');
  assert.equal(drawn[0].route.name, 'demo');
  assert.equal(drawn[0].live(), true);

  calls.length = 0;
  host.show({ name: 'demo' }, { updateHash: false });
  assert.deepEqual(calls.map(c => c[0]), ['view', 'nav'], 'going back never pushes the address again');
  assert.equal(host.show({ name: 'nope' }), false);
});

test('a failed call reads as plain words, and leaving the page says nothing', () => {
  const { OctoPlayerPages: P } = load();
  assert.equal(P.errorWords({ aborted: true }), '');
  assert.equal(P.errorWords({ name: 'AbortError' }), '');
  assert.equal(P.errorWords({ timedOut: true }), P.WORDS.tooSlow);
  assert.equal(P.errorWords({ code: 50, message: 'User is not authorized for the given operation' }), P.WORDS.notAllowed);
  assert.equal(P.errorWords({ code: 70, message: 'Not found' }), P.WORDS.gone);
  assert.equal(P.errorWords(new Error('Server returned HTTP 502 for getShares.')), P.WORDS.noAnswer);
  assert.equal(P.errorWords(new TypeError('Failed to fetch')), P.WORDS.noAnswer);
  assert.equal(P.errorWords(new Error('Unexpected response from server.')), P.WORDS.noAnswer);
  assert.equal(P.errorWords({ code: 0, message: 'Station name and streamUrl are required.' }), 'Station name and streamUrl are required.');
  assert.equal(P.httpStatus(new Error('Server returned HTTP 501 for changePassword.')), 501);
  assert.equal(P.httpStatus({ status: 403, message: 'x' }), 403);
  assert.equal(P.httpStatus(new Error('nothing here')), 0);
});

test('dates show in the person\'s own zone, and only http and https addresses pass', () => {
  const { OctoPlayerPages: P } = load();
  assert.ok(new Date(2026, 11, 8).getTimezoneOffset() > 0);
  assert.equal(P.formatDate('2026-12-19T03:00:00Z'), 'Dec 18, 2026');
  assert.equal(P.formatDate(Date.UTC(2027, 0, 1, 12)), 'Jan 1, 2027');
  assert.equal(P.formatDate('not a date'), '');
  assert.equal(P.webAddress(' http://radio.test/live.mp3 '), 'http://radio.test/live.mp3');
  assert.equal(P.webAddress('https://radio.test'), 'https://radio.test');
  for (const bad of ['', 'radio.test/live', 'javascript:alert(1)', 'ftp://radio.test/a', 'data:audio/mp3;base64,AA', 'http://']) {
    assert.equal(P.webAddress(bad), '', bad);
  }
  assert.equal(P.hostOf('https://www.radio.test/live'), 'radio.test');
  assert.equal(P.plural(1, 'link', 'links'), '1 link');
  assert.equal(P.plural(3, 'link', 'links'), '3 links');
});

test('each page file defines its page once its script loads after player-pages.js', () => {
  const win = load(PAGE_FILES);
  for (const name of ['account', 'shares', 'radio-stations']) {
    assert.equal(win.OctoPlayerPages.has(name), true, name);
  }
});

test('the shell loads the pages, opens them by address, and the menus reach them', () => {
  const indexHtml = read('../index.html');
  const appSrc = read('../app.js');
  const swSrc = read('../sw.js');
  const scripts = [...indexHtml.matchAll(/<script src="\/player\/([^"]+)"/g)].map(m => m[1]);
  const at = name => scripts.indexOf(name);
  for (const file of PAGE_FILES) {
    assert.ok(at(file) >= 0, `index.html loads ${file}`);
    assert.ok(at(file) < at('app.js'), `${file} loads before app.js`);
    assert.ok(swSrc.includes(`'/player/${file}'`), `sw.js caches ${file}`);
  }
  assert.ok(at('player-pages.js') < at('account.js'));
  for (const file of STYLE_FILES) {
    assert.match(indexHtml, new RegExp(`href="/player/${file.replace('.', '\\.')}"`), `index.html links ${file}`);
    assert.ok(swSrc.includes(`'/player/${file}'`), `sw.js caches ${file}`);
  }
  for (const icon of ['pi-copy', 'pi-open', 'pi-key', 'pi-share', 'pi-pencil', 'pi-trash', 'pi-radio', 'pi-plus', 'pi-play', 'pi-back']) {
    assert.match(indexHtml, new RegExp(`<symbol id="${icon}"`), `the sprite has ${icon}`);
  }
  assert.match(indexHtml, /href="#\/account"[^>]*role="menuitem"/);
  assert.match(indexHtml, /href="#\/shares"[^>]*role="menuitem"/);
  assert.match(appSrc, /root\.OctoPlayerPages\?\.has\(head\)/);
  assert.match(appSrc, /playerPagesHost\(\)\?\.has\(r\.name\)\) return playerPagesHost\(\)\.show\(r, opts\)/);
  assert.match(appSrc, /href="#\/radio-stations"/);

  const sandbox = { window: {}, URL, TextEncoder, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  for (const file of PAGE_FILES) vm.runInContext(read(`../${file}`), sandbox, { filename: file });
  vm.runInContext(appSrc, sandbox, { filename: 'app.js' });
  const App = sandbox.window.OctoWebPlayer;
  const plain = v => JSON.parse(JSON.stringify(v));
  assert.deepEqual(plain(App.parseRouteHash('#/account')), { name: 'account' });
  assert.deepEqual(plain(App.parseRouteHash('#/shares')), { name: 'shares' });
  assert.deepEqual(plain(App.parseRouteHash('#/radio-stations')), { name: 'radio-stations' });
  assert.deepEqual(plain(App.parseRouteHash('#/nothing-here')), { name: 'home' });
});

test('page files keep the house rules: no dash, no outside address, US spelling, 44 px touch targets', () => {
  for (const file of [...PAGE_FILES, ...STYLE_FILES]) {
    const src = read(`../${file}`);
    assert.equal(src.includes('—'), false, `${file} has an em dash`);
    assert.doesNotMatch(src, /https?:\/\//, `${file} names an outside address`);
    assert.doesNotMatch(src, /favourite|colour|cancelled|licence/i, `${file} uses UK spelling`);
    assert.doesNotMatch(src, /\blossless\b|\bpreview\b/i, `${file} uses a banned word`);
  }
  for (const file of STYLE_FILES) {
    const css = read(`../${file}`);
    assert.doesNotMatch(css, /text-overflow:\s*ellipsis/, `${file} clips a title`);
    assert.doesNotMatch(css, /(?<![-\w])color:\s*#[0-9a-f]{3,8}\b/i, `${file} paints text with a raw hex`);
  }
  const shared = read('../player-pages.css');
  const coarse = shared.slice(shared.indexOf('@media (pointer: coarse)'));
  assert.match(coarse, /\.pp-page \.btn[\s\S]*min-height:\s*44px/);
  assert.match(coarse, /\.pp-actions \.icon-btn[\s\S]*min-width:\s*44px/);
  assert.match(read('../account.css'), /\.acct-show\s*\{[^}]*min-height:\s*44px/);
});

function pageWithClipboard({ clipboard, command }) {
  const win = load();
  const seen = [];
  const opener = { focus: () => seen.push('focus back') };
  win.navigator = clipboard ? { clipboard } : {};
  win.document = {
    activeElement: opener,
    body: { appendChild: box => seen.push(['box', box.value]) },
    createElement: () => ({ value: '', setAttribute() {}, select() {}, setSelectionRange() {}, remove: () => seen.push('box gone') }),
    execCommand: name => { seen.push(name); return command; },
  };
  return { copy: win.OctoPlayerPages.copyText, seen };
}

test('copying works at a plain http address, where the browser has no clipboard to write to', async () => {
  const home = pageWithClipboard({ command: true });
  assert.equal(await home.copy('http://octo.lan/share/abc'), true);
  assert.deepEqual(home.seen, [['box', 'http://octo.lan/share/abc'], 'copy', 'box gone', 'focus back']);

  const written = [];
  const secure = pageWithClipboard({ clipboard: { writeText: async text => written.push(text) } });
  assert.equal(await secure.copy('x'), true);
  assert.deepEqual(written, ['x']);
  assert.deepEqual(secure.seen, []);

  const refused = pageWithClipboard({ clipboard: { writeText: async () => { throw new Error('not allowed'); } }, command: false });
  assert.equal(await refused.copy('x'), false, 'only then does the page ask for a copy by hand');
});

test('copyText is the one way the player copies', () => {
  for (const file of ['app.js', 'shares.js', 'radio-stations.js', 'account.js', 'manage.js', 'manage-inspector.js', 'manage-smart.js', 'scrobble-links.js']) {
    assert.doesNotMatch(read(`../${file}`), /clipboard\.writeText|execCommand/, file);
  }
  assert.match(read('../app.js'), /await root\.OctoPlayerPages\.copyText\(fullUrl\)/);
  assert.match(read('../shares.js'), /await pagesKit\(\)\.copyText\(url\)/);
});

test('the new pages\' notices carry no song cover, and Settings on a phone is one dropdown naming the open section', () => {
  const app = read('../app.js');
  assert.match(app, /toast: \(message, kind, opts\) => toast\(message, kind, \{ showArt: false, \.\.\.opts \}\)/);
  assert.match(app, /toast: \(message, kind\) => toast\(message, kind, \{ showArt: false \}\)/);
  assert.match(app, /data-settings-select>\$\{tabs\.map\(t => `<option value="\$\{t\.key\}"\$\{t\.key === activeTab \? ' selected' : ''\}/);
  assert.match(app, /el\.matches\('\[data-settings-select\]'\)\) \{\s*selectTab\(el\.value\);/);
  const css = read('../player.css');
  const narrow = css.slice(css.indexOf('@media (max-width: 900px) {\n  .settings-page-shell') >= 0 ? css.indexOf('@media (max-width: 900px) {\n  .settings-page-shell') : css.indexOf('@media (max-width: 900px)'));
  assert.match(narrow, /\.settings-page-nav \{ display: none; \}\s*\.settings-page-select \{ display: inline-flex;/);
});

test('on a phone the station cards fit the screen, two-button rows wrap under their words, and no notice covers a dialog', () => {
  const css = read('../player.css');
  assert.match(css, /\.radio-grid \{ grid-template-columns: minmax\(0, 1fr\); \}/);
  assert.match(css, /\.settings-row:has\(> \.btn ~ \.btn\) > \.settings-label-wrap,\s*\.settings-row:has\(> \.sl-actions\) > \.settings-label-wrap \{ flex: 1 0 100%; \}/);
  assert.match(css, /body:has\(> \.modal-backdrop:not\(\[hidden\]\)\) \.toast-host \{ top: [^;]+; bottom: auto; \}/);
  const manage = read('../manage.css');
  assert.match(manage, /\.m-rule:not\(\.is-fixed\) > \.m-rule-x \{ position: absolute; right: 0;/);
});

test('touch reaches 44px on every page, and the widened links never lose their separator dot', () => {
  const css = read('../player.css');
  const touch = css.slice(css.lastIndexOf('@media (pointer: coarse) {'));
  for (const name of ['.btn:not(.btn-sm)', '.sort-select', '.menu-item', '.radio-mode-pill']) assert.ok(touch.slice(0, touch.indexOf('min-height: 44px')).includes(name), name);
  const reach = touch.slice(touch.indexOf('.btn-sm::before'), touch.indexOf('translate(-50%, -50%)'));
  for (const name of ['.feature-play', '.album-card-add', '.search-clear', '.detail-artist-link', '.switch']) assert.ok(reach.includes(`${name}::before`), name);
  assert.match(reach, /width: max\(100%, 44px\);\s*height: max\(100%, 44px\);/);
  assert.match(touch, /\.range-bar \{ height: 44px;/);
  assert.match(read('../manage.css'), /\.m-ctl,\s*\.m-sort \.sort-select \{ height: 44px; \}/);
  assert.match(read('../radio-stations.css'), /\.rs-home::after/);
  assert.match(read('../radio-stations.css'), /\.rs-row \.pp-meta \{ clip-path: inset\(-26px 0 -26px 15px\); \}/);
  assert.match(css, /\.kbd-chip \{\s*flex-shrink: 0;[^}]*white-space: nowrap;/);
  assert.match(css, /\.home-head-row h1 \{ min-width: 0; max-width: 100%; \}/);
});

test('opening Add to playlist twice never adds the first song as well', () => {
  const app = read('../app.js');
  assert.doesNotMatch(app, /\$\('modal-body'\)\??\.addEventListener|(?<![\w.$])body\.addEventListener\('click'/);
});

test('the player bar fades a name only where it runs out of room, dropdowns draw the player\'s caret, and section headings start at the card edge', () => {
  const css = read('../player.css');
  const rule = name => css.slice(css.indexOf(`\n${name} {`), css.indexOf('}', css.indexOf(`\n${name} {`)));
  assert.match(rule('.dock-meta'), /padding-right: 14px;[\s\S]*overflow: hidden;[\s\S]*#000 calc\(100% - 14px\)/);
  assert.doesNotMatch(rule('.dock-title') + rule('.dock-sub'), /overflow/);
  for (const name of ['.sort-select', '.settings-select']) assert.match(rule(name), /background-image: var\(--select-caret\)/);
  assert.match(read('../manage-wanted.css'), /\.w-give-to \{[^}]*var\(--select-caret\)/);
  const caret = /id="pi-chev-down"[^>]*><path d="([^"]+)"/.exec(read('../index.html'))[1];
  assert.equal(css.split(caret).length - 1, 2, 'the same Phosphor path in the dark and the daylight color');
  assert.doesNotMatch(rule('.settings-group-title'), /padding/);
});
