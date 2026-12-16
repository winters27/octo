// Runs wwwroot/i18n/i18n.js in a fake page (lib/mini_dom.mjs) with a fake fetch, localStorage,
// navigator, address and console: the language pick order, the surface pin, the catalogs it
// loads, the English fallback, plurals, numbers, dates and relative times in Russian, the
// X-Octo-Language header, the Globe switch re-rendering in place, and the bilingual line when
// even English cannot load.
//   node --test wwwroot/admin/tests/i18n_loader.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const LOADER = read('../../i18n/i18n.js');
const NBSP = ' ';
const FAILED_LINE = 'Could not load this page. / Не удалось загрузить страницу.';
const plain = value => JSON.parse(JSON.stringify(value));
const settle = () => new Promise(resolve => setImmediate(resolve));

const SAMPLE = {
  '/i18n/shared/en.json': {
    strings: { 'shared.language.browser': 'Browser language', 'shared.language.label': 'Language', 'shared.hello': 'Hello {name}.', 'shared.only_en': 'Only English' },
    plurals: { 'shared.songs': { one: '{count} song', other: '{count} songs' } },
  },
  '/i18n/shared/ru.json': {
    strings: { 'shared.language.browser': 'Язык браузера', 'shared.language.label': 'Язык', 'shared.hello': 'Здравствуйте, {name}.' },
    plurals: { 'shared.songs': { one: '{count} трек', few: '{count} трека', many: '{count} треков', other: '{count} трека' } },
  },
  '/i18n/family/en.json': { strings: { 'family.title': 'Family' }, plurals: {} },
  '/i18n/family/ru.json': { strings: { 'family.title': 'Семья' }, plurals: {} },
  '/i18n/admin/en.json': { strings: {}, plurals: {} },
  '/i18n/admin/ru.json': { strings: {}, plurals: {} },
};

const REAL = Object.fromEntries(['en', 'ru'].map(lang => [`/i18n/shared/${lang}.json`, JSON.parse(read(`../../i18n/shared/${lang}.json`))]));

function page({ html = '<html><body></body></html>', stored, languages = ['en-US'], search = '', catalogs = SAMPLE, failing = [], storageThrows = false } = {}) {
  const doc = parseHtml(html);
  doc.documentElement = doc.querySelector('html');
  doc.body = doc.querySelector('body');
  doc.createElementNS = (ns, tag) => doc.createElement(tag);
  const saved = new Map(stored === undefined ? [] : [['octo.language', stored]]);
  const warnings = [];
  const fetched = [];
  const renders = [];
  const context = {
    document: doc,
    localStorage: {
      getItem: key => (saved.has(key) ? saved.get(key) : null),
      setItem: (key, value) => { if (storageThrows) throw new Error('quota'); saved.set(key, String(value)); },
      removeItem: key => saved.delete(key),
    },
    navigator: { languages },
    location: { search },
    console: { warn: (...args) => warnings.push(args.join(' ')), log() {}, error() {} },
    fetch: async (url, init) => {
      fetched.push({ url, init });
      if (failing.some(part => url.includes(part)) || !Object.hasOwn(catalogs, url)) return { ok: false, status: 503, json: async () => ({}) };
      return { ok: true, status: 200, json: async () => structuredClone(catalogs[url]) };
    },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(LOADER, context, { filename: 'i18n.js' });
  const i18n = context.OctoI18n;
  const start = () => i18n.start({ render: lang => renders.push(lang) });
  return { doc, saved, warnings, fetched, renders, failing, i18n, start };
}

test('the language comes from the pin, the saved choice, a hand-over link, the browser, then English', () => {
  const { i18n } = page();
  const cases = [
    [{ pin: 'en', stored: 'ru', languages: ['ru'] }, { lang: 'en', choice: 'system', pinned: true, save: null }],
    [{ pin: 'xx', languages: ['ru'] }, { lang: 'en', choice: 'system', pinned: true, save: null }],
    [{ pin: 'ru' }, { lang: 'ru', choice: 'system', pinned: true, save: null }],
    [{ pin: null, stored: 'ru', languages: ['en'] }, { lang: 'ru', choice: 'ru', pinned: false, save: null }],
    [{ pin: null, stored: 'en', languages: ['ru'], handover: true, link: 'ru' }, { lang: 'en', choice: 'en', pinned: false, save: null }],
    [{ pin: null, stored: 'system', languages: ['ru-RU'], handover: true, link: 'en' }, { lang: 'ru', choice: 'system', pinned: false, save: null }],
    [{ pin: null, stored: null, languages: ['en'], handover: true, link: 'RU' }, { lang: 'ru', choice: 'ru', pinned: false, save: 'ru' }],
    [{ pin: null, stored: null, languages: ['en'], handover: false, link: 'ru' }, { lang: 'en', choice: 'system', pinned: false, save: null }],
    [{ pin: null, stored: null, languages: ['ru'], handover: true, link: 'de' }, { lang: 'ru', choice: 'system', pinned: false, save: null }],
    [{ pin: null, stored: null, languages: ['de-DE', 'ru-RU', 'en'] }, { lang: 'ru', choice: 'system', pinned: false, save: null }],
    [{ pin: null, stored: null, languages: ['de'] }, { lang: 'en', choice: 'system', pinned: false, save: null }],
    [{ pin: null, stored: null, languages: [] }, { lang: 'en', choice: 'system', pinned: false, save: null }],
  ];
  for (const [input, picked] of cases) {
    assert.deepEqual(plain(i18n.pickLanguage(input)), picked, JSON.stringify(input));
  }
});

test('start loads the shared and surface catalogs in the language and in English, sets <html lang> and renders', async () => {
  const p = page({ html: '<html data-i18n-surface="family"><body></body></html>', stored: 'ru' });
  assert.equal(await p.start(), true);
  assert.deepEqual(p.fetched.map(call => call.url).sort(), ['/i18n/family/en.json', '/i18n/family/ru.json', '/i18n/shared/en.json', '/i18n/shared/ru.json']);
  assert.equal(p.i18n.lang, 'ru');
  assert.equal(p.doc.documentElement.getAttribute('lang'), 'ru');
  assert.deepEqual(p.renders, ['ru']);
  assert.equal(p.i18n.t('family.title'), 'Семья');
  assert.equal(p.i18n.t('shared.hello', { name: 'Anna' }), 'Здравствуйте, Anna.');
  assert.deepEqual(p.warnings, []);
});

test('a page with no surface loads only the shared catalog', async () => {
  const p = page();
  await p.start();
  assert.deepEqual(p.fetched.map(call => call.url), ['/i18n/shared/en.json']);
  assert.equal(p.i18n.t('shared.hello', { name: 'Anna' }), 'Hello Anna.');
});

test('a key missing in Russian shows the English value and warns; one missing everywhere shows the key', async () => {
  const p = page({ stored: 'ru' });
  await p.start();
  assert.equal(p.i18n.t('shared.only_en'), 'Only English');
  assert.deepEqual(p.warnings, ['octo-i18n:missing-key ru shared.only_en']);
  assert.equal(p.i18n.t('shared.nope'), 'shared.nope');
  assert.ok(p.warnings.includes('octo-i18n:missing-key en shared.nope'), p.warnings.join('\n'));
});

test('plurals, numbers, dates and relative times speak Russian with no-break spaces', async () => {
  const p = page({ stored: 'ru' });
  await p.start();
  const { i18n } = p;
  const forms = [[1, '1 трек'], [3, '3 трека'], [5, '5 треков'], [21, '21 трек'], [12, '12 треков'], [5661, `5${NBSP}661 трек`]];
  for (const [n, said] of forms) assert.equal(i18n.plural('shared.songs', n), said, String(n));
  assert.equal(i18n.num(1234567), `1${NBSP}234${NBSP}567`);
  assert.equal(i18n.date('2026-12-16T12:00:00Z', { dateStyle: 'long', timeZone: 'UTC' }), '16 декабря 2026 г.');
  const now = Date.parse('2026-12-16T12:00:00Z');
  const before = ms => new Date(now - ms).toISOString();
  assert.equal(i18n.ago(before(30 * 1000), now), 'сейчас');
  assert.equal(i18n.ago(before(5 * 60 * 1000), now), '5 минут назад');
  assert.equal(i18n.ago(before(3 * 3600 * 1000), now), '3 часа назад');
  assert.equal(i18n.ago(before(24 * 3600 * 1000), now), 'вчера');
  assert.equal(i18n.ago(before(3 * 24 * 3600 * 1000), now), '3 дня назад');
  assert.equal(i18n.ago(before(40 * 24 * 3600 * 1000), now), new Intl.DateTimeFormat('ru', { dateStyle: 'medium' }).format(new Date(now - 40 * 24 * 3600 * 1000)));
  assert.equal(i18n.ago(null, now), '');
  assert.equal(i18n.ago('not a date', now), '');
  assert.equal(i18n.date(undefined), '');
  assert.deepEqual(p.warnings, []);

  const en = page();
  await en.start();
  assert.equal(en.i18n.plural('shared.songs', 1), '1 song');
  assert.equal(en.i18n.plural('shared.songs', 5661), '5,661 songs');
  assert.equal(en.i18n.ago(before(24 * 3600 * 1000), now), 'yesterday');
});

test('a missing or unused value warns, and a value holding braces is not filled again', async () => {
  const p = page();
  await p.start();
  assert.equal(p.i18n.t('shared.hello'), 'Hello {name}.');
  assert.deepEqual(p.warnings, ['octo-i18n:missing-value shared.hello name']);
  assert.equal(p.i18n.t('shared.hello', { name: 'A', extra: 1 }), 'Hello A.');
  assert.ok(p.warnings.includes('octo-i18n:unused-value shared.hello extra'), p.warnings.join('\n'));
  assert.equal(p.i18n.t('shared.hello', { name: '{name}' }), 'Hello {name}.');
  assert.equal(p.warnings.length, 2);
});

test('a pinned page stays English whatever was saved, loads only English and has no Globe', async () => {
  const p = page({ html: '<html data-i18n-surface="admin" data-i18n-lang="en"><body></body></html>', stored: 'ru', languages: ['ru'] });
  await p.start();
  assert.equal(p.i18n.lang, 'en');
  assert.equal(p.i18n.pinned, true);
  assert.deepEqual(p.fetched.map(call => call.url).sort(), ['/i18n/admin/en.json', '/i18n/shared/en.json']);
  assert.equal(p.i18n.globe(), null);
  assert.equal(await p.i18n.choose('ru'), false);
  assert.equal(p.i18n.lang, 'en');
  assert.equal(p.saved.get('octo.language'), 'ru');
  assert.deepEqual(plain(p.i18n.headers()), { 'X-Octo-Language': 'en' });
  assert.deepEqual(p.warnings, []);
});

test('the hand-over page saves the lang= of its link; another page ignores it', async () => {
  const handover = page({ html: '<html data-i18n-handover><body></body></html>', search: '?code=abc&lang=ru', languages: ['en'] });
  await handover.start();
  assert.equal(handover.i18n.lang, 'ru');
  assert.equal(handover.saved.get('octo.language'), 'ru');

  const invite = page({ search: '?code=abc&lang=ru', languages: ['en'] });
  await invite.start();
  assert.equal(invite.i18n.lang, 'en');
  assert.equal(invite.saved.has('octo.language'), false);

  const unknown = page({ html: '<html data-i18n-handover><body></body></html>', search: '?lang=de', languages: ['en'] });
  await unknown.start();
  assert.equal(unknown.i18n.lang, 'en');
  assert.equal(unknown.saved.has('octo.language'), false);
});

test('the fetch helper and headers carry the page language and replace one already set', async () => {
  const p = page({ stored: 'ru' });
  await p.start();
  await p.i18n.fetch('/api/family/me', { method: 'POST', headers: { 'Content-Type': 'application/json', 'x-octo-language': 'en' } });
  const call = p.fetched.at(-1);
  assert.equal(call.url, '/api/family/me');
  assert.equal(call.init.method, 'POST');
  assert.deepEqual(plain(call.init.headers), { 'Content-Type': 'application/json', 'X-Octo-Language': 'ru' });
  assert.deepEqual(plain(p.i18n.headers()), { 'X-Octo-Language': 'ru' });
  assert.deepEqual(plain(p.i18n.headers([['A', '1']])), { A: '1', 'X-Octo-Language': 'ru' });
  assert.deepEqual(plain(p.i18n.headers(new Map([['b', '2']]))), { b: '2', 'X-Octo-Language': 'ru' });
});

test('the Globe offers Browser language, English and Русский, and a switch re-renders in place', async () => {
  const p = page({ catalogs: { ...SAMPLE, ...REAL } });
  await p.start();
  const globe = p.i18n.globe();
  p.doc.body.appendChild(globe);
  const loose = p.i18n.globe().querySelector('select');
  const select = globe.querySelector('select');
  const options = select.options;
  assert.deepEqual(options.map(option => option.getAttribute('value')), ['system', 'en', 'ru']);
  assert.deepEqual(options.map(option => option.textContent), ['Browser language', 'English', 'Русский']);
  assert.deepEqual(options.map(option => option.getAttribute('lang')), [null, 'en', 'ru']);
  assert.equal(select.getAttribute('aria-label'), 'Language');
  assert.equal(select.value, 'system');
  assert.equal(globe.querySelector('svg').getAttribute('aria-hidden'), 'true');
  assert.ok(globe.querySelector('path').getAttribute('d').startsWith('M128,24'));
  const heard = [];
  const stop = p.i18n.onChange(lang => heard.push(lang));

  select.value = 'ru';
  select.dispatchEvent(new Event('change'));
  await settle();
  await settle();
  assert.equal(p.i18n.lang, 'ru');
  assert.equal(p.i18n.choice, 'ru');
  assert.equal(p.saved.get('octo.language'), 'ru');
  assert.equal(p.doc.documentElement.getAttribute('lang'), 'ru');
  assert.deepEqual(p.renders, ['en', 'ru']);
  assert.deepEqual(heard, ['ru']);
  assert.equal(options[0].textContent, 'Язык браузера');
  assert.equal(select.getAttribute('aria-label'), 'Язык');
  assert.equal(select.value, 'ru');
  assert.equal(loose.getAttribute('aria-label'), 'Language');

  stop();
  assert.equal(await p.i18n.choose('system'), true);
  assert.equal(p.i18n.lang, 'en');
  assert.equal(p.saved.get('octo.language'), 'system');
  assert.deepEqual(p.renders, ['en', 'ru', 'en']);
  assert.deepEqual(heard, ['ru']);
  assert.equal(options[0].textContent, 'Browser language');
  assert.equal(select.value, 'system');
  assert.equal(await p.i18n.choose('de'), false);
  assert.deepEqual(p.warnings, []);
});

test('a Russian catalog that cannot load falls back to English quietly', async () => {
  const p = page({ stored: 'ru', failing: ['/ru.json'] });
  assert.equal(await p.start(), true);
  assert.equal(p.i18n.lang, 'en');
  assert.equal(p.doc.documentElement.getAttribute('lang'), 'en');
  assert.deepEqual(p.renders, ['en']);
  assert.deepEqual(p.warnings, ['octo-i18n:catalog-failed ru']);
  assert.equal(p.doc.querySelector('.octo-i18n-failed'), null);
  assert.deepEqual(plain(p.i18n.headers()), { 'X-Octo-Language': 'en' });
});

test('when even English cannot load, a bilingual line tries again on a press', async () => {
  const p = page({ stored: 'ru', failing: ['/en.json'] });
  assert.equal(await p.start(), false);
  assert.deepEqual(p.renders, []);
  assert.ok(p.warnings.includes('octo-i18n:catalog-failed en'), p.warnings.join('\n'));
  const box = p.doc.querySelector('.octo-i18n-failed');
  assert.equal(box.getAttribute('role'), 'alert');
  const button = box.querySelector('button');
  assert.equal(button.getAttribute('type'), 'button');
  assert.equal(button.textContent, `↻ ${FAILED_LINE}`);
  assert.equal(button.querySelector('span').getAttribute('aria-hidden'), 'true');

  button.click();
  assert.equal(button.disabled, true);
  await settle();
  await settle();
  assert.equal(button.disabled, false);
  assert.equal(p.doc.querySelectorAll('.octo-i18n-failed').length, 1);

  p.failing.length = 0;
  button.click();
  await settle();
  await settle();
  assert.equal(p.doc.querySelector('.octo-i18n-failed'), null);
  assert.deepEqual(p.renders, ['ru']);
  assert.equal(p.i18n.t('shared.hello', { name: 'Anna' }), 'Здравствуйте, Anna.');
});

test('a choice that cannot be saved still switches and says why in the console', async () => {
  const p = page({ storageThrows: true });
  await p.start();
  assert.equal(await p.i18n.choose('ru'), true);
  assert.equal(p.i18n.lang, 'ru');
  assert.deepEqual(p.warnings, ['octo-i18n:not-saved ru']);
});

test('every key the loader asks for is in both shared catalogs on disk', () => {
  const keys = [...LOADER.matchAll(/\bt\('([a-z][a-z0-9_.]*)'\)/g)].map(match => match[1]);
  assert.deepEqual(keys.sort(), ['shared.language.browser', 'shared.language.label']);
  for (const url of Object.keys(REAL)) {
    for (const key of keys) assert.equal(typeof REAL[url].strings[key], 'string', `${url} ${key}`);
  }
});
