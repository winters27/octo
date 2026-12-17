// Which pages speak which language (PLAN §4.14e, §4.15): the dashboard and the player pin English
// on their <html> until they are keyed, whatever `octo.language` says; for 1.18.0 the three Family
// pages pin English too, so a Russian reader, a saved choice and a hand-over `?lang=ru` all read
// English and no page offers the language control. They declare the family surface, load the words
// loader before any other script, and keep their static noscript and loading text in both
// languages. With the pin lifted (the full-Russian round), only the hand-over page (signin.html)
// reads a `lang` from its link and saves it, and an unknown value is ignored.
//
//   node --test wwwroot/admin/tests/i18n_pages.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { parseHtml } from './lib/mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const LOADER = read('../../i18n/i18n.js');
const FAMILY_PAGES = ['../../family/index.html', '../../family/join.html', '../../family/signin.html'];

function unpinned(html) {
  return html.replace(/(<html[^>]*?) data-i18n-lang="en"/, '$1');
}

async function loaderOn(html, { stored = null, search = '' } = {}) {
  const tag = /<html[^>]*>/.exec(html)[0];
  const doc = parseHtml(`${tag}<body></body></html>`);
  doc.documentElement = doc.querySelector('html');
  doc.body = doc.querySelector('body');
  doc.createElementNS = (ns, name) => doc.createElement(name);
  const fetched = [];
  const warnings = [];
  const errors = [];
  let saved = stored;
  const context = {
    document: doc,
    localStorage: { getItem: () => saved, setItem(key, value) { saved = value; }, removeItem() {} },
    navigator: { languages: ['ru-RU'] },
    location: { search },
    console: { warn: (...args) => warnings.push(args.join(' ')), error: (...args) => errors.push(args.join(' ')), log() {} },
    fetch: async url => {
      fetched.push(String(url));
      return { ok: true, status: 200, json: async () => JSON.parse(read(`../..${url}`)) };
    },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(LOADER, context, { filename: 'i18n.js' });
  await context.OctoI18n.start({});
  return { i18n: context.OctoI18n, doc, fetched, warnings, errors, saved: () => saved };
}

test('the dashboard and the player pin English on their <html>, and read English with octo.language=ru', async () => {
  for (const [file, surface] of [['../index.html', 'admin'], ['../../player/index.html', 'player']]) {
    const html = read(file);
    assert.equal(html.split('\n')[1], `<html lang="en" data-i18n-surface="${surface}" data-i18n-lang="en">`, file);
    const page = await loaderOn(html, { stored: 'ru' });
    assert.equal(page.i18n.lang, 'en', file);
    assert.equal(page.doc.documentElement.getAttribute('lang'), 'en', file);
    assert.equal(page.i18n.globe(), null, `${file} offers no language choice`);
    assert.equal(page.fetched.some(url => url.endsWith('/ru.json')), false, `${file} loads no Russian`);
    assert.deepEqual([...page.warnings, ...page.errors], [], file);
    assert.equal(await page.i18n.choose('ru'), false, `${file} stays English`);
  }
});

test('each Family page declares the family surface and loads the words loader before any other script', () => {
  for (const file of FAMILY_PAGES) {
    const html = read(file);
    const tag = /<html[^>]*>/.exec(html)[0];
    assert.match(tag, /data-i18n-surface="family"/, file);
    assert.equal(/data-i18n-handover/.test(tag), file.endsWith('signin.html'), `${file}: only the hand-over page reads a lang from its link`);
    const scripts = [...html.matchAll(/<script src="([^"]+)"/g)].map(match => match[1]);
    assert.equal(scripts[0], '/i18n/i18n.js', file);
  }
});

test('the static noscript and loading words on the Family pages are in both languages', () => {
  for (const file of FAMILY_PAGES) {
    const html = read(file);
    const noscript = /<noscript>([\s\S]*?)<\/noscript>/.exec(html)[1];
    assert.match(noscript, /JavaScript\. \/ [^<]*нужен JavaScript\./, file);
    assert.match(html, /Loading… \/ Загрузка…/, `${file} says it is loading in both`);
  }
  assert.match(read('../../family/index.html'), /aria-label="Messages \/ Сообщения"/);
});

test('1.18.0: every Family page pins English, so a Russian reader, a saved choice and a ?lang=ru link read English with no language control', async () => {
  const css = read('../../family/family.css');
  assert.match(css, /^\.fam-lang:empty \{ display: none; \}$/m, 'an empty control place takes no room');
  for (const file of FAMILY_PAGES) {
    const html = read(file);
    assert.match(/<html[^>]*>/.exec(html)[0], / data-i18n-lang="en"[ >]/, `${file} is pinned to English`);
    const page = await loaderOn(html, { stored: 'ru', search: '?lang=ru' });
    assert.equal(page.i18n.lang, 'en', file);
    assert.equal(page.i18n.pinned, true, file);
    assert.equal(page.doc.documentElement.getAttribute('lang'), 'en', file);
    assert.equal(page.i18n.globe(), null, `${file} offers no language choice`);
    assert.equal(page.fetched.some(url => url.endsWith('/ru.json')), false, `${file} loads no Russian`);
    assert.equal(page.saved(), 'ru', `${file} leaves the saved choice alone`);
    assert.deepEqual([...page.warnings, ...page.errors], [], file);
    assert.equal(await page.i18n.choose('ru'), false, `${file} stays English`);
  }
  const fresh = await loaderOn(read('../../family/signin.html'), { search: '?lang=ru' });
  assert.equal(fresh.i18n.lang, 'en', 'the hand-over link does not switch a pinned page');
  assert.equal(fresh.saved(), null, 'and saves nothing');
});

test('with the pin lifted, the hand-over page saves a lang from its link, ignores an unknown one, and the join page reads none', async () => {
  const handover = unpinned(read('../../family/signin.html'));
  const saved = await loaderOn(handover, { search: '?lang=en' });
  assert.equal(saved.i18n.lang, 'en', 'the link wins over the browser');
  assert.equal(saved.saved(), 'en');
  const unknown = await loaderOn(handover, { search: '?lang=xx' });
  assert.equal(unknown.i18n.lang, 'ru', 'an unknown lang falls back to the browser');
  assert.equal(unknown.saved(), null);
  const chosen = await loaderOn(handover, { stored: 'ru', search: '?lang=en' });
  assert.equal(chosen.i18n.lang, 'ru', 'a choice the person made stays');
  const join = await loaderOn(unpinned(read('../../family/join.html')), { search: '?lang=en' });
  assert.equal(join.i18n.lang, 'ru', 'an invite link carries no language');
  assert.equal(join.saved(), null);
});

test('with the pin lifted, a Family page with nothing saved follows the browser and offers the language control', async () => {
  const unpinnedPage = unpinned(read('../../family/index.html'));
  assert.doesNotMatch(/<html[^>]*>/.exec(unpinnedPage)[0], /data-i18n-lang/, 'lifting the pin removes it');
  const page = await loaderOn(unpinnedPage);
  assert.equal(page.i18n.lang, 'ru');
  const globe = page.i18n.globe();
  assert.ok(globe, 'the Family page offers a language choice');
  assert.deepEqual(page.warnings, []);
});
