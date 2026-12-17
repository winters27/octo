// The words the dashboard shows. The page's visible text (index.html), the string literals of
// admin.js, crashes.js and listening.js, and every value of the words catalogs in wwwroot/i18n
// (with its own reasoned list) are scanned for the 15 needles of lib/vocab_scan.mjs:
// words that name Octo's inner parts instead of what a person does ("Subsonic client", "heart
// source", "slskd", "lossless", "quarantine", "dry run", "track", ...), British spellings, and the
// em dash. What is stripped first (code values, not words people read), the allowed contexts and
// the exact-literal list are in lib/vocab_scan.mjs.
//
// Measured over the base (d0eed269) with `node tests/lib/vocab_scan.mjs <folder>`:
//   index.html   1660 visible text items; 104 needle hits on 85 lines before the allowed
//                contexts; 84 hits on 69 lines left after them (server layout fields in
//                braces, such as {Track:00}, are not words and are skipped first).
//   admin.js     7062 string literals; 65 hits on 54 lines before stripping; 44 hits on 38 lines
//                left after it (36 lines once the stream-source value is renamed Soulseek).
//   crashes.js   388 literals, no hit.   listening.js   410 literals, no hit.
// Every hit left at the base is a real word that an area's page rewrite rewords.
//
//   node --test wwwroot/admin/tests/vocabulary.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast, visibleText } from './lib/source_text.mjs';
import { JS_ALLOWED_LITERALS, NEEDLES, NEVER_ALLOWED, needleHits, scanHtml, scanScript } from './lib/vocab_scan.mjs';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const indexHtml = read('../index.html');
const SCRIPTS = ['admin.js', 'crashes.js', 'listening.js'];
const sources = Object.fromEntries(SCRIPTS.map(name => [name, read(`../${name}`)]));

// Half the counts at the base: visible text items in index.html, and string literals per script.
const FLOORS = { items: 830, 'admin.js': 3531, 'crashes.js': 194, 'listening.js': 205 };
const MIN_RESTART_LABELS = 4;

const show = hit => `${hit.file}:${hit.line} [${hit.needle}] ${JSON.stringify(hit.text.slice(0, 90))}`;

const CATALOGS = ['shared', 'family', 'player', 'admin'].flatMap(surface => ['en', 'ru'].map(lang => [surface, lang]));
const SUBSONIC_APPS = 'the Family pages name the apps a person installs by the protocol they speak';
const CATALOG_ALLOWED = [
  { file: 'family/en.json', key: 'family.account.login_desc', needle: 'client', reason: SUBSONIC_APPS },
  { file: 'family/en.json', key: 'family.handover.other_app_line', needle: 'client', reason: SUBSONIC_APPS },
  { file: 'family/en.json', key: 'family.join.login_use', needle: 'client', reason: SUBSONIC_APPS },
  { file: 'family/en.json', key: 'family.overview.first_app_desc', needle: 'client', reason: SUBSONIC_APPS },
];

function catalogValues(surface, lang) {
  const catalog = JSON.parse(read(`../../i18n/${surface}/${lang}.json`));
  return [
    ...Object.entries(catalog.strings),
    ...Object.entries(catalog.plurals).flatMap(([key, forms]) => Object.entries(forms).map(([form, value]) => [`${key}.${form}`, value])),
  ];
}

test('the page and the scripts hold none of the needles outside an allowed context', () => {
  const left = [
    ...scanHtml(indexHtml).filter(hit => !hit.allowed),
    ...SCRIPTS.flatMap(name => scanScript(sources[name], name).hits.filter(hit => !hit.allowed)),
  ];
  assert.deepEqual(left.map(show), []);
});

test('the words catalogs hold none of the needles outside the reasoned list, and never lossless or an em dash', () => {
  const left = [];
  const seen = new Set();
  for (const [surface, lang] of CATALOGS) {
    const file = `${surface}/${lang}.json`;
    for (const [key, value] of catalogValues(surface, lang)) {
      for (const { needle } of needleHits(value)) {
        const entry = CATALOG_ALLOWED.find(item => item.file === file && item.key === key && item.needle === needle);
        if (entry && !NEVER_ALLOWED.has(needle)) seen.add(entry);
        else left.push(`${file} ${key} [${needle}] ${JSON.stringify(value.slice(0, 90))}`);
      }
    }
  }
  assert.deepEqual(left, []);
  assert.deepEqual(CATALOG_ALLOWED.filter(entry => !seen.has(entry)).map(entry => entry.key), [], 'every allowed entry still matches');
  assert.ok(CATALOG_ALLOWED.every(entry => entry.reason.length > 20 && !NEVER_ALLOWED.has(entry.needle)));
  atLeast('family catalog values', catalogValues('family', 'en'), 700);
});

test('the scan reads enough text to mean something', () => {
  atLeast('visible text items in index.html', visibleText(indexHtml), FLOORS.items);
  for (const name of SCRIPTS) assert.ok(scanScript(sources[name], name).literals >= FLOORS[name], `${name}: fewer string literals than ${FLOORS[name]}`);
  const labels = [...indexHtml.matchAll(/\bdata-restart-label="([^"]*)"/g)].map(match => match[1]);
  atLeast('data-restart-label values', labels, MIN_RESTART_LABELS);
  const shown = new Set(visibleText(indexHtml).map(item => item.text));
  for (const label of labels) assert.ok(shown.has(label.replace(/&amp;/g, '&')), `the scan reads the restart label ${JSON.stringify(label)}`);
});

// ---- the carriers of data-vocab-allow -----------------------------------------------------------

// The markup of the element that opens at `start`, to its closing tag.
function elementMarkup(html, start, tag) {
  const pattern = new RegExp(`<(/?)${tag}\\b[^>]*>`, 'g');
  pattern.lastIndex = start;
  let depth = 0;
  for (let found = pattern.exec(html); found; found = pattern.exec(html)) {
    depth += found[1] ? -1 : 1;
    if (depth === 0) return html.slice(start, found.index + found[0].length);
  }
  return html.slice(start);
}

const plainText = markup => markup.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ').trim();

// Every element that carries data-vocab-allow, as "needle:pane:what it is".
function carrierLabels(html) {
  const sections = [...html.matchAll(/<section\b[^>]*\bdata-pane="([^"]+)"/g)].map(match => ({ id: match[1], at: match.index }));
  return [...html.matchAll(/<([a-z][\w-]*)\b([^>]*\bdata-vocab-allow="([^"]*)"[^>]*)>/g)].map(match => {
    const [, tag, attributes, needle] = match;
    const pane = sections.filter(section => section.at < match.index).at(-1)?.id ?? 'no pane';
    const id = /\bid="([^"]*)"/.exec(attributes)?.[1] ?? '';
    const classes = (/\bclass="([^"]*)"/.exec(attributes)?.[1] ?? '').split(/\s+/);
    const markup = elementMarkup(html, match.index, tag);
    if (tag === 'header' && classes.includes('page-header')) return `${needle}:${pane}:page header`;
    if (tag === 'details' && /<summary\b[^>]*>[\s\S]*?Use your own AcoustID application/.test(markup)) return `${needle}:${pane}:fold "Use your own AcoustID application"`;
    if (id === 'soulseek-connection-form' || markup.includes('id="soulseek-connection-form"')) return `${needle}:${pane}:Connection section`;
    return `${needle}:${pane}:${tag}${id ? `#${id}` : ''}, not on the list`;
  }).sort();
}

const CARRIERS = [
  'acoustid-key:checks:fold "Use your own AcoustID application"',
  'client:lidarr:page header',
  'slskd:soulseek:Connection section',
  'slskd:soulseek:page header',
];

test('exactly the four carriers of data-vocab-allow are in the page', () => {
  assert.deepEqual(carrierLabels(indexHtml), CARRIERS);
});

test('the carrier reader labels the four shapes and flags any other', () => {
  const page = [
    '<section data-pane="soulseek"><header class="page-header" data-vocab-allow="slskd"><h1>Soulseek</h1></header>',
    '<div class="set-section" data-vocab-allow="slskd"><form id="soulseek-connection-form"><p>x</p></form></div></section>',
    '<section data-pane="lidarr"><header class="page-header" data-vocab-allow="client"></header></section>',
    '<section data-pane="checks"><details data-vocab-allow="acoustid-key"><summary>Use your own AcoustID application</summary></details>',
    '<p data-vocab-allow="soft">x</p></section>',
  ].join('\n');
  assert.deepEqual(carrierLabels(page), [...CARRIERS, 'soft:checks:p, not on the list'].sort());
});

test('the exact-literal list holds only reasoned entries, and never lossless or an em dash', () => {
  for (const entry of JS_ALLOWED_LITERALS) {
    assert.ok(entry.text && entry.reason, `an entry names its literal and its reason: ${JSON.stringify(entry)}`);
    assert.ok(!/lossless|\u{2014}/iu.test(entry.text), `${JSON.stringify(entry.text)} holds a word that is never allowed`);
  }
  assert.deepEqual([...NEVER_ALLOWED].sort(), ['em-dash', 'lossless']);
});

// ---- what the scan strips and allows ------------------------------------------------------------

const names = hits => hits.map(hit => hit.needle);
const left = hits => hits.filter(hit => !hit.allowed);

test('the seeded bad page reports one hit for each of its six words', () => {
  const page = `${read('./fixtures/lint/vocab-bad.html')}\n<p>a ${String.fromCharCode(0x2014)} dash</p>\n`;
  assert.deepEqual(names(left(scanHtml(page, 'vocab-bad.html'))).sort(), ['client', 'em-dash', 'heart-source', 'lossless', 'slskd', 'uk-spelling']);
});

test('a Status card foot and a More text may name the inner parts, a carrier only its own word, and lossless never', () => {
  const page = [
    '<div class="status-card-foot">yt-dlp shim, songs from YouTube</div>',
    '<div class="set-info-more">Set a speed limit on slskd\'s own page.</div>',
    '<div class="status-card-foot">Lossless</div>',
    '<header class="page-header" data-vocab-allow="slskd"><p>Open slskd</p></header>',
    '<header class="page-header" data-vocab-allow="slskd"><p>Subsonic client</p></header>',
    '<div data-note="slskd" class="slskd-row"><span title="Open slskd">text</span></div>',
  ].join('\n');
  const found = left(scanHtml(page));
  assert.deepEqual(found.map(hit => [hit.line, hit.needle]), [[3, 'lossless'], [5, 'client'], [6, 'slskd']]);
});

test('the scripts\' stripping removes code values and keeps words people read', () => {
  const stripped = [
    "const id = 'f-wait-for-lossless-on-play';",
    "if (mode === 'soft') run();",
    "document.getElementById('slskd-open');",
    'const html = `<div class="sw-track imp-tracks">${name}</div>`;',
    "const link = '/admin/#soulseek/slskd';",
    "const file = 'slskd.yml';",
    "const env = 'SLSKD_API_KEY';",
    "const word = 'track number';",
  ].join('\n');
  assert.deepEqual(left(scanScript(stripped, 'x.js').hits), []);
  const kept = [
    "const a = 'Lossless FLAC from slskd peers';",
    'const b = `<span title="a track">${plural(n, \'album has a soft cover\', \'x\')}</span>`;',
    "const c = 'the catalogue number';",
  ].join('\n');
  assert.deepEqual(left(scanScript(kept, 'x.js').hits).map(hit => [hit.line, hit.needle]).sort(), [[1, 'lossless'], [1, 'slskd'], [2, 'soft'], [2, 'track'], [3, 'uk-spelling']].sort());
});

test('a layout field in braces is not a hit, the same words outside braces are', () => {
  const page = [
    '<input placeholder="{Artist}/{Album}/{Track:00} - {Title}">',
    '<button>{Track Artist}</button>',
    '<button>{Track:00}</button>',
    '<p>Track Artist</p>',
    '<p>{track artist}</p>',
  ].join('\n');
  assert.deepEqual(left(scanHtml(page)).map(hit => [hit.line, hit.needle]), [[4, 'track'], [5, 'track']]);
  assert.deepEqual(left(scanScript("const hint = '{Track Artist} - {Track:00}'; const word = 'a track';", 'x.js').hits).map(hit => hit.needle), ['track']);
});

test('there are 15 needles', () => {
  assert.equal(NEEDLES.length, 15);
});

// ---- the stream-source value --------------------------------------------------------------------

test('the page-only stream-source value is Soulseek, in the page and in the script', () => {
  assert.ok(!/value="Lossless"|data-stream-source="Lossless"/.test(indexHtml), 'index.html still names the value Lossless');
  assert.ok(!/'Lossless'/.test(sources['admin.js']), 'admin.js still names the value Lossless');
  assert.match(indexHtml, /<option value="Soulseek">/);
  assert.equal([...indexHtml.matchAll(/data-stream-source="Soulseek"/g)].length === 1, true);
  assert.match(sources['admin.js'], /waitForLossless \? 'Soulseek' : 'YouTube'/);
  assert.match(sources['admin.js'], /wait\.checked \? 'Soulseek' : 'YouTube'/);
  assert.match(sources['admin.js'], /event\.target\.value === 'Soulseek'/);
});

// ---- the other lints' pending lists -------------------------------------------------------------

test('no lint still has a pending line', () => {
  for (const file of ['disclosures.test.mjs', 'people_errors.test.mjs', 'one_confirm.test.mjs']) {
    const match = /\bconst PENDING = \[([\s\S]*?)\n\];/.exec(read(`./${file}`));
    assert.ok(match, `${file} has a PENDING list`);
    const entries = match[1].split('\n').filter(line => /^\s*\{ file: /.test(line));
    assert.deepEqual(entries, [], `${file} still lists pending lines`);
  }
});

// ---- store marks, never store badges ------------------------------------------------------------
// The same guard as the octoplayer.app build: the Apple logo and the F-Droid mark show where the
// apps come from, beside Octo's own words. Octo is a TestFlight beta and sits in its own F-Droid
// repo, not F-Droid's catalog, so no official badge wording may reach a dashboard or Family page.

test('no page or script uses store badge wording, and Get the apps keeps its Apple and F-Droid marks', () => {
  const files = [
    '../index.html', '../admin.js', '../crashes.js', '../listening.js', '../icons.svg',
    '../../apps.js', '../../family/common.js', '../../family/family.js', '../../family/join.js',
    '../../family/join.html', '../../family/signin.html',
  ];
  const found = [];
  for (const file of [...files, ...CATALOGS.map(([surface, lang]) => `../../i18n/${surface}/${lang}.json`)]) {
    const text = read(file);
    if (/Get it on F-Droid|Download on the App Store|Add to F-Droid/i.test(text)) found.push(`${file}: badge wording`);
  }
  assert.deepEqual(found, []);
  const apps = read('../../apps.js');
  assert.match(apps, /\{ id: 'iphone', [^\n]*icon: \['apple'\]/);
  assert.match(apps, /\{ id: 'mac', [^\n]*icon: \['apple'\]/);
  assert.match(apps, /\{ kind: 'get', label: 'shared\.apps\.iphone_get', [^\n]*mark: 'testflight' \}/);
  assert.match(apps, /testflight: \{ src: '\/brand\/testflight-40\.png', srcset: '\/brand\/testflight-40\.png 2x, \/brand\/testflight-60\.png 3x' \}/);
  assert.match(apps, /\{ kind: 'get', label: 'shared\.apps\.android_get', [^\n]*mark: 'fdroid' \}/);
  assert.match(apps, /\n {4}apple: \{ box: "0 0 24 24", d: "M12\.152 6\.896/);
  assert.match(apps, /\n {4}fdroid: \{ box: "0 0 24 24", d: "M20\.472,10\.081[^\n]*fill: "#1976D2" \}/);
});
