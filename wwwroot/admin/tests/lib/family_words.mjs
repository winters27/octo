// The real words loader (wwwroot/i18n/i18n.js) started in a fake page of the family surface,
// with the catalogs read from disk, so a test can hand its OctoI18n to the Family code it runs:
// `const { i18n } = await words('ru')`. Calls that are not for a catalog go to `fetch` (a test's
// own fake), and every console warning the loader gives is kept in `warnings`.

import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { parseHtml } from './mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const LOADER = read('../../../i18n/i18n.js');

export async function words(lang = 'en', { fetch = () => new Promise(() => {}), surface = 'family' } = {}) {
  const doc = parseHtml(`<html data-i18n-surface="${surface}"><body></body></html>`);
  doc.documentElement = doc.querySelector('html');
  doc.body = doc.querySelector('body');
  doc.createElementNS = (ns, tag) => doc.createElement(tag);
  const warnings = [];
  const context = {
    document: doc,
    localStorage: { getItem: () => lang, setItem() {}, removeItem() {} },
    navigator: { languages: [lang] },
    location: { search: '' },
    console: { warn: (...args) => warnings.push(args.join(' ')), log() {}, error() {} },
    fetch: async (url, init) => {
      if (!String(url).startsWith('/i18n/')) return fetch(url, init);
      return { ok: true, status: 200, json: async () => JSON.parse(read(`../../..${url}`)) };
    },
  };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(LOADER, context, { filename: 'i18n.js' });
  await context.OctoI18n.start({});
  return { i18n: context.OctoI18n, warnings, document: doc };
}
