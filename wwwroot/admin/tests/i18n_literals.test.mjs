// The web literal scanner (lib/i18n_scan.mjs) over its explicit file list: each surface adds its
// files as it is keyed (the family pages and the shared files they show came first). A shared
// file may keep the English of the shared catalog, its fallback when no loader is on the page;
// the server's wire values and a few code-only lists are named here. The scanner itself is proven
// on samples here, and on the loader: wwwroot/i18n/i18n.js says nothing but its bilingual
// failure line and the language names.
//   node --test wwwroot/admin/tests/i18n_literals.test.mjs

import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { catalogKeys, isCode, scanFiles, scanPage, scanScript } from './lib/i18n_scan.mjs';

const here = rel => fileURLToPath(new URL(rel, import.meta.url));
const readJson = rel => JSON.parse(readFileSync(here(rel), 'utf8'));
const SURFACES = ['shared', 'family', 'player', 'admin'];
const KEYS = catalogKeys(...SURFACES.map(surface => readJson(`../../i18n/${surface}/en.json`)));
const BRANDS = readJson('../../../crates/octo-core/i18n/brands.json');
const FAILED_LINE = 'Could not load this page. / Не удалось загрузить страницу.';

const FILES = [
  'family/family.js', 'family/common.js', 'family/join.js', 'family/signin.js', 'family/qr.js',
  'family/index.html', 'family/join.html', 'family/signin.html',
  'apps.js', 'admin/listening.js', 'brand/signin.js',
];
const SHARED_FILES = ['apps.js', 'admin/listening.js', 'brand/signin.js'];
const WIRE = [
  'Owner', 'CoAdmin', 'Member', 'Listener', 'Kid', 'Unmanaged', 'Direct', 'Request', 'SaveOnly', 'Own', 'Shared',
  'Best', 'Flac', 'Mp3', 'Original', 'High', 'Standard', 'DataSaver', 'Pending', 'Approved', 'Declined', 'Cancelled',
  'Done', 'Failed', 'All', 'Away', 'StreamOnly', 'Off', 'Account', 'App', 'Fix', 'Copy', 'Internet radio',
];
const CODE = ['noopener noreferrer', 'icon out', '.csv,.txt,.json,.zip,text/csv,text/plain,application/json,application/zip'];
const SHARED_ENGLISH = (() => {
  const shared = readJson('../../i18n/shared/en.json');
  return [...Object.values(shared.strings), ...Object.values(shared.plurals).flatMap(forms => Object.values(forms))];
})();

test('every listed file exists, yields text and says nothing outside the catalogs', () => {
  const hits = FILES.flatMap(rel => {
    const allow = [...BRANDS, ...WIRE, ...CODE, ...(SHARED_FILES.includes(rel) ? SHARED_ENGLISH : [])];
    return scanFiles([{ name: rel, path: here(`../../${rel}`) }], { keys: KEYS, allow });
  });
  assert.deepEqual(hits, []);
});

test('a shared file keeps no English but the shared catalog\'s, and a family file none at all', () => {
  const family = FILES.filter(rel => !SHARED_FILES.includes(rel)).map(rel => ({ name: rel, path: here(`../../${rel}`) }));
  assert.deepEqual(scanFiles(family, { keys: KEYS, allow: [...BRANDS, ...WIRE, ...CODE, ...SHARED_ENGLISH] }), []);
  const shared = SHARED_FILES.map(rel => ({ name: rel, path: here(`../../${rel}`) }));
  const left = new Set(scanFiles(shared, { keys: KEYS, allow: [...BRANDS, ...WIRE, ...CODE] }).map(hit => hit.text));
  assert.ok(left.size > 100, `${left.size}`);
  assert.deepEqual([...left].filter(text => !SHARED_ENGLISH.includes(text)), []);
});

test('a script literal with a word must be a key, code or an allowed name', () => {
  const js = [
    "el('div', { class: 'fam-row is-open' }, t('shared.language.label'));",
    "fetch('/api/family/me', { headers: { 'X-Octo-Family': '1' }, method: 'POST' });",
    "toast('Save'); toast('Saved your list'); badge('Octo'); el('i', { class: 'icon brand' });",
    'note(`Hello ${name}`); draw(\'M12,24H8A4,4,0,1,0,8,16Z\'); go(\'.fam-row > a\');',
  ].join('\n');
  const { count, hits } = scanScript('sample.js', js, { keys: KEYS, allow: BRANDS });
  assert.ok(count >= 14, `${count}`);
  assert.deepEqual(hits.map(hit => [hit.line, hit.text]), [
    [3, 'Save'],
    [3, 'Saved your list'],
    [3, 'icon brand'],
    [4, 'Hello {}'],
  ]);
});

test('page text must be a key, bilingual, the static title, or an allowed name', () => {
  const html = [
    '<title>Octo Family</title>',
    '<p>Loading… / Загрузка…</p>',
    '<p data-i18n="shared.language.label">Language</p>',
    '<p data-i18n="shared.nope">Nope</p>',
    '<button aria-label="Close">×</button>',
    '<select data-i18n-aria-label="shared.language.label" aria-label="Language"></select>',
    '<span>Octo</span><span>12</span>',
  ].join('\n');
  const { hits } = scanPage('sample.html', html, { keys: KEYS, allow: BRANDS });
  assert.deepEqual(hits.map(hit => [hit.line, hit.text]), [
    [4, 'Nope'],
    [5, 'Close'],
  ]);
});

test('code shapes are code and words are not', () => {
  for (const code of ['octo-i18n:missing-key', 'viewBox', 'X-Octo-Language', 'MAX_SIZE', '/i18n/', 'https://example.org/x', '.json', '.fam-row > a', 'application/json', 'GET', 'M1,2L3,4Z', 'a-b c_d']) {
    assert.equal(isCode(code), true, code);
  }
  for (const code of ['btn btn-ghost btn-block', 'hz-', '#/import', '#/account?get', '300px', 'margin:3px 0 19px', '--amb-1', 'hsl({} {}% {}%)', '(prefers-reduced-motion: reduce)', '&amp;', '{}px', 'ls{}', '&home=', ';end', 'Escape', '_blank', '2-digit', 'UTC']) {
    assert.equal(isCode(code), true, code);
  }
  for (const word of ['Save', 'Has', 'Cats', 'OK', 'Saved your list', 'icon brand', 'Hello world', 'not here yet', 'Home', '{} days', 'Hello {}', 'sign in now']) {
    assert.equal(isCode(word), false, word);
  }
});

test('markup in a literal is code when every text a person reads in it is', () => {
  const js = [
    "const a = `<p class=\"ls-note\">${note}</p>`;",
    "const b = `<span class=\"ls-pill\">Outside</span>`;",
    "const c = `<button type=\"button\" aria-label=\"Open ${name}\">${x}</button>`;",
    "const d = `<b aria-hidden=\"true\">${say('shared.language.label')}</b>`;",
    "const e = ' class=\"x\"';",
  ].join('\n');
  const { hits } = scanScript('markup.js', js, { keys: KEYS, allow: BRANDS });
  assert.deepEqual(hits.map(hit => [hit.line, hit.text]), [
    [2, '<span class="ls-pill">Outside</span>'],
    [3, '<button type="button" aria-label="Open {}">{}</button>'],
  ]);
});

test('a listed file that is missing or yields nothing is a hit', () => {
  const dir = mkdtempSync(join(tmpdir(), 'i18n-scan-'));
  try {
    writeFileSync(join(dir, 'empty.js'), '');
    const hits = scanFiles([
      { name: 'gone.js', path: join(dir, 'gone.js') },
      { name: 'empty.js', path: join(dir, 'empty.js') },
    ], { keys: KEYS, allow: BRANDS });
    assert.deepEqual(hits.map(hit => [hit.file, hit.text]), [
      ['gone.js', 'missing file'],
      ['empty.js', 'nothing scanned'],
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('the loader says nothing but its failure line and the language names', () => {
  const loader = [{ name: 'i18n/i18n.js', path: here('../../i18n/i18n.js') }];
  assert.deepEqual(scanFiles(loader, { keys: KEYS, allow: [FAILED_LINE, 'English'] }), []);
  assert.deepEqual(
    scanFiles(loader, { keys: KEYS, allow: [] }).map(hit => hit.text).sort(),
    ['English', FAILED_LINE].sort(),
  );
});
