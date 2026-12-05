// The Fetched songs list: the filter (300 ms of waiting, Enter at once, only the newest answer
// draws, Refresh keeps it), the words for no match, the empty list and its setup line, the
// failure words, the row's details, and the Library health lookup being gone.
//
//   node --test octo/wwwroot/admin/tests/fetched_filter.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function slice(from, to) {
  const start = admin.indexOf(from);
  const end = admin.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is in admin.js`);
  return admin.slice(start, end);
}

const errorsBlock = slice('// ── Errors', '// ── end Errors');
const listBlock = slice('async function loadFetched(', '// ── Afterglow');
const rowBlock = slice('function fetchedRow(d)', 'async function loadFetched(');

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function load(status = null) {
  const list = { innerHTML: '', dataset: {} };
  const input = { value: '', listeners: {}, addEventListener(kind, fn) { this.listeners[kind] = fn; } };
  const asked = [];
  const timers = [];
  const context = {
    console: { warn() {} },
    document: { getElementById: id => ({ 'fetched-list': list, 'fetched-q': input, 'fetched-refresh': { addEventListener() {} } }[id] ?? null) },
    stateBlock: (kind, text) => `[${kind}] ${text}`,
    fetchedRow: d => `<row ${d.title}>`,
    icon: name => `<i class="${name}"></i>`,
    escapeHtml,
    loadAcquisitions() {},
    encodeURIComponent,
    lastStatus: status,
    setTimeout: (fn, delay) => { timers.push({ fn, delay, live: true }); return timers.length; },
    clearTimeout: id => { if (timers[id - 1]) timers[id - 1].live = false; },
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  context.api = url => new Promise(resolve => asked.push({ url, answer: resolve }));
  vm.runInContext(listBlock, context);
  return { context, list, input, asked, timers };
}

const found = (...titles) => ({ ok: true, status: 200, json: async () => ({ downloads: titles.map(title => ({ title })) }) });
const failed = body => ({ ok: false, status: 500, json: async () => body, text: async () => JSON.stringify(body) });

test('the list asks for the newest with no filter, and each song is a row', async () => {
  const page = load();
  const done = page.context.loadFetched({ withAcquisitions: false });
  assert.equal(page.asked[0].url, '/api/admin/downloads');
  page.asked[0].answer(found('One More Time', 'Aerodynamic'));
  await done;
  assert.equal(page.list.innerHTML, '<row One More Time><row Aerodynamic>');
  assert.equal(page.list.dataset.empty, undefined);
});

test('typing waits 300 ms, then asks with the typed words; Refresh keeps them', async () => {
  const page = load();
  page.input.value = '  daft punk ';
  page.input.listeners.input();
  assert.equal(page.asked.length, 0, 'nothing is asked while typing');
  assert.equal(page.timers[0].delay, 300);
  page.input.listeners.input();
  assert.equal(page.timers[0].live, false, 'a new key cancels the wait');
  page.timers[1].fn();
  assert.equal(page.asked[0].url, '/api/admin/downloads?q=daft%20punk');
  page.asked[0].answer(found('One More Time'));
  await new Promise(resolve => setImmediate(resolve));
  const refreshed = page.context.loadFetched({});
  assert.equal(page.asked[1].url, '/api/admin/downloads?q=daft%20punk', 'Refresh reads the current filter');
  page.asked[1].answer(found('One More Time'));
  await refreshed;
});

test('Enter searches at once and drops the wait', () => {
  const page = load();
  page.input.value = 'halo';
  page.input.listeners.input();
  let prevented = false;
  page.input.listeners.keydown({ key: 'Enter', preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(page.timers[0].live, false);
  assert.equal(page.asked[0].url, '/api/admin/downloads?q=halo');
  page.input.listeners.keydown({ key: 'a', preventDefault() {} });
  assert.equal(page.asked.length, 1, 'other keys do nothing');
});

test('no match says what is listed; a failed call says why; an engine text never shows', async () => {
  const page = load();
  page.input.value = 'nothing like it';
  const none = page.context.loadFetched({ withAcquisitions: false });
  page.asked[0].answer(found());
  await none;
  assert.equal(page.list.innerHTML, '[empty] No fetched song matches. Only songs Octo downloaded are listed, and only the newest 500 are kept.');

  const engine = page.context.loadFetched({ withAcquisitions: false });
  page.asked[1].answer(failed({ error: 'HTTP 500 Internal Server Error' }));
  await engine;
  assert.equal(page.list.innerHTML, "[error] Couldn't search the fetched songs. Try again in a moment.");

  const said = page.context.loadFetched({ withAcquisitions: false });
  page.asked[2].answer(failed({ error: 'The library is busy.' }));
  await said;
  assert.equal(page.list.innerHTML, '[error] The library is busy.');

  page.input.value = '';
  const plain = page.context.loadFetched({ withAcquisitions: false });
  page.asked[3].answer(failed({}));
  await plain;
  assert.equal(page.list.innerHTML, "[error] Couldn't load the fetched songs. Try Refresh.");
});

test('a call that never answers shows the no-answer words', async () => {
  const page = load();
  page.context.api = () => Promise.reject(Object.assign(new TypeError('Failed to fetch'), { noAnswer: true }));
  await page.context.loadFetched({ withAcquisitions: false });
  assert.equal(page.list.innerHTML, `[error] ${vm.runInContext('NO_ANSWER', page.context)}`);
});

test('a slow earlier answer never replaces a later one, and a late failure is dropped too', async () => {
  const page = load();
  page.input.value = 'halo';
  const first = page.context.loadFetched({ withAcquisitions: false });
  page.input.value = 'daft';
  const second = page.context.loadFetched({ withAcquisitions: false });
  page.asked[1].answer(found('Harder, Better, Faster, Stronger'));
  await second;
  page.asked[0].answer(found('Halo'));
  await first;
  assert.equal(page.list.innerHTML, '<row Harder, Better, Faster, Stronger>');
  const late = page.context.loadFetched({ withAcquisitions: false });
  page.input.value = 'newer';
  const newer = page.context.loadFetched({ withAcquisitions: false });
  page.asked[3].answer(found('Newer'));
  await newer;
  page.asked[2].answer(failed({}));
  await late;
  assert.equal(page.list.innerHTML, '<row Newer>');
});

test('an empty list says what to do, and adds the setup line only while setup is unfinished', async () => {
  const words = 'Nothing fetched yet. Heart a song Octo found for you in your music app, and it shows up here once it is in your library.';
  const open = load({ setup: { summary: { missing: 2 } } });
  const one = open.context.loadFetched({ withAcquisitions: false });
  open.asked[0].answer(found());
  await one;
  assert.ok(open.list.innerHTML.includes(words));
  assert.ok(open.list.innerHTML.includes(`Setup isn't finished yet. <button type="button" class="link-button" data-open-tab="status">See Status</button>`), open.list.innerHTML);
  assert.equal(open.list.dataset.empty, 'true');

  for (const status of [null, {}, { setup: { summary: { missing: 0 } } }]) {
    const page = load(status);
    const draw = page.context.loadFetched({ withAcquisitions: false });
    page.asked[0].answer(found());
    await draw;
    assert.ok(page.list.innerHTML.includes(words));
    assert.ok(!page.list.innerHTML.includes('Setup'), JSON.stringify(status));
  }
});

test('the empty list is drawn again when the missing count changes, and a list of songs is left alone', async () => {
  const page = load(null);
  const draw = page.context.loadFetched({ withAcquisitions: false });
  page.asked[0].answer(found());
  await draw;
  assert.ok(!page.list.innerHTML.includes('Setup'));
  vm.runInContext('lastStatus = { setup: { summary: { missing: 1 } } }', page.context);
  page.context.syncFetchedEmpty(1);
  assert.ok(page.list.innerHTML.includes('See Status'));
  vm.runInContext('lastStatus = { setup: { summary: { missing: 0 } } }', page.context);
  page.context.syncFetchedEmpty(0);
  assert.ok(!page.list.innerHTML.includes('See Status'));

  const songs = load(null);
  const again = songs.context.loadFetched({ withAcquisitions: false });
  songs.asked[0].answer(found('One More Time'));
  await again;
  songs.context.syncFetchedEmpty(3);
  assert.equal(songs.list.innerHTML, '<row One More Time>');
});

test('a row\'s details always exist: where it was saved, with the tagging report when there is one', () => {
  const context = {
    escapeHtml, findArt: () => '', fmtSize: () => '', relTime: () => 'now', fetchedFindButton: () => '',
    renderTagReport: report => `<report ${report.release}>`, fetchedLog: () => '',
  };
  vm.createContext(context);
  vm.runInContext(rowBlock, context);
  const plain = context.fetchedRow({ title: 'Teardrop', format: 'flac', source: 'Soulseek', path: '/music/Massive Attack/Teardrop.flac' });
  assert.ok(plain.includes('<details class="dl-tagging"><summary>Where it was saved</summary><div class="dl-saved">Saved at <bdi>/music/Massive Attack/Teardrop.flac</bdi></div></details>'), plain);
  assert.ok(!plain.includes('dl-path'));
  const tagged = context.fetchedRow({ title: 'Teardrop', format: 'flac', source: 'Soulseek', path: '/music/a.flac', tagging: { release: 'Mezzanine' } });
  assert.ok(tagged.includes('<summary>How it was tagged</summary><div class="dl-saved">Saved at <bdi>/music/a.flac</bdi></div><report Mezzanine></details>'), tagged);
});

test('the Library health lookup is gone and points at the filter', () => {
  assert.ok(!admin.includes('healthFetchedToken'));
  assert.ok(!admin.includes('health-fetched'));
  assert.ok(!html.includes('health-fetched'));
  assert.ok(html.includes('To see how a song was fetched, filter <button type="button" class="link-button" data-open-tab="fetched">Fetched songs</button>.'));
  assert.ok(!readFileSync(new URL('../admin.css', import.meta.url), 'utf8').includes('.health-fetched'));
});

test('the page words of the Fetched songs page', () => {
  assert.ok(html.includes('<h3 class="set-title">Find and fetch a song yourself</h3>'));
  assert.ok(html.includes('Search your download sources and pick the copy to fetch.'));
  assert.ok(html.includes('Try another version picks which YouTube video a song not in your library plays from, for everyone.'));
  assert.ok(html.includes('aria-label="Song to find on your download sources"'));
  assert.ok(html.includes('Failed hearts show under In progress for three hours. To get a message when one fails, turn on <em>Download failed</em> in <button type="button" class="link-button" data-open-tab="notifications">Notifications</button>.'));
  assert.ok(html.includes('id="fetched-q" type="search" placeholder="Filter by title or artist" aria-label="Filter fetched songs"'));
});
