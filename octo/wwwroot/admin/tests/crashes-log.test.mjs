// The Server log tab of the Crashes page: it joins the views row, draws the log as text, offers
// the scrubbed text for an issue, downloads exactly what is shown, and drops late answers.
//
//   node --test octo/wwwroot/admin/tests/crashes-log.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const crashesSource = read('../crashes.js');
const crashesCss = read('../crashes.css');
const indexHtml = read('../index.html');

const sandbox = { window: {}, Blob };
vm.createContext(sandbox);
vm.runInContext(crashesSource, sandbox);
const C = sandbox.window.OctoCrashes;

const NOW = Date.parse('2026-12-03T12:00:00Z');
const LIST_BODY = {
  groups: [], new: 0, serverTime: NOW,
  limits: { maxGroups: 100, textsPerGroup: 5, maxTextBytes: 67108864, maxAgeDays: 90 },
};

function reply(status, body) {
  return { ok: status >= 200 && status < 300, status, headers: { get: () => null }, json: async () => body };
}

function makeEl() {
  return { hidden: true, innerHTML: '', handlers: {}, addEventListener(type, fn) { this.handlers[type] = fn; } };
}

function pick(action) {
  return { target: { closest: () => ({ getAttribute: () => action }) } };
}

async function turns(count = 30) {
  for (let i = 0; i < count; i += 1) await new Promise(resolve => setImmediate(resolve));
}

async function until(condition, words) {
  for (let i = 0; i < 500; i += 1) {
    if (condition()) return;
    await new Promise(resolve => setImmediate(resolve));
  }
  assert.fail(`${words} never happened`);
}

function world(options = {}) {
  const bar = options.noBar ? null : makeEl();
  const calls = [];
  const saved = [];
  const env = {
    header: { hidden: false },
    viewsBar: makeEl(),
    barEnd: null,
    api: async url => {
      calls.push(url);
      return options.api ? options.api(url) : reply(200, LIST_BODY);
    },
    github: async () => reply(200, { items: [] }),
    open: () => null,
    navigator: {},
    document: options.noBar ? {} : { getElementById: id => (id === 'crashes-log-bar' ? bar : null) },
    isSecure: true,
    askDialog: async () => false,
    askConfirm: async () => true,
    note: () => {},
    toast: () => {},
    setBadge: () => {},
    setTimeout: () => 0,
    clearTimeout: () => {},
    history: { state: null, pushState() {}, replaceState() {}, back() {} },
    saveBlob: (blob, name) => { saved.push({ blob, name }); },
    now: () => NOW,
  };
  const container = {
    innerHTML: '',
    handlers: {},
    addEventListener(type, fn) { this.handlers[type] = fn; },
    querySelector() { return null; },
  };
  const page = C.mount(container, env);
  return { env, bar, container, page, calls, saved };
}

test('the Server log tab joins the views row only when the page has its bar', () => {
  const without = world({ noBar: true });
  assert.equal(without.env.viewsBar.hidden, true, 'one view needs no row');
  const withBar = world();
  assert.equal(withBar.env.viewsBar.hidden, false);
  assert.ok(withBar.env.viewsBar.innerHTML.includes('Crashes') && withBar.env.viewsBar.innerHTML.includes('Server log'));
});

test('Everything draws the last lines as text, never as markup', async () => {
  const w = world({ api: url => (url === '/api/admin/logs?lines=500' ? reply(200, { lines: ['<img src=x onerror=1>', 'plain'], available: true, paused: false }) : reply(200, LIST_BODY)) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'the log being drawn');
  assert.ok(w.container.innerHTML.includes('&lt;img src=x onerror=1&gt;'));
  assert.ok(!w.container.innerHTML.includes('<img'));
  assert.equal(w.bar.hidden, false);
  assert.ok(w.bar.innerHTML.includes('Everything') && w.bar.innerHTML.includes('For an issue'));
  assert.ok(!w.bar.innerHTML.includes('data-cr-log="download"'), 'Download belongs to For an issue');
});

test('an empty or paused log says so', async () => {
  const empty = world({ api: () => reply(200, { lines: [], available: true, paused: false }) });
  empty.page.selectView('server');
  await until(() => empty.container.innerHTML.includes('The log has no lines yet.'), 'the empty words');
  const paused = world({ api: () => reply(200, { lines: [], available: false, paused: true }) });
  paused.page.selectView('server');
  await until(() => paused.container.innerHTML.includes('Octo is not writing a log file right now.'), 'the paused words');
});

test('For an issue shows the scrubbed text and Download saves exactly it under a dated name', async () => {
  const text = 'Song, artist, album or playlist names in these lines can stay.\n\nWARN a <b>';
  const w = world({ api: url => (url === '/api/admin/logs/for-issue' ? reply(200, { text, hasLines: true }) : reply(200, { lines: ['x'], available: true, paused: false })) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'Everything');
  w.bar.handlers.click(pick('issue'));
  await until(() => w.container.innerHTML.includes('WARN a &lt;b&gt;'), 'the issue text');
  assert.ok(w.bar.innerHTML.includes('data-cr-log="download"') && !/data-cr-log="download"[^>]* hidden/.test(w.bar.innerHTML));
  w.bar.handlers.click(pick('download'));
  assert.equal(w.saved.length, 1);
  assert.equal(w.saved[0].name, 'octo-server-log-2026-12-03.txt');
  assert.equal(await w.saved[0].blob.text(), text);
});

test('Download is hidden and does nothing when the log has no warnings', async () => {
  const w = world({ api: url => (url === '/api/admin/logs/for-issue' ? reply(200, { text: 'No warnings or errors are in the log yet.', hasLines: false }) : reply(200, { lines: ['x'], available: true, paused: false })) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'Everything');
  w.bar.handlers.click(pick('issue'));
  await until(() => w.container.innerHTML.includes('No warnings or errors'), 'the issue text');
  assert.ok(/data-cr-log="download"[^>]* hidden/.test(w.bar.innerHTML), 'the button is hidden');
  w.bar.handlers.click(pick('download'));
  assert.equal(w.saved.length, 0);
});

test('an answer that arrives after the mode changed is dropped', async () => {
  const waiting = [];
  const w = world({ api: url => (url.startsWith('/api/admin/logs') ? new Promise(resolve => waiting.push({ url, resolve })) : reply(200, LIST_BODY)) });
  w.page.selectView('server');
  await until(() => waiting.length === 1, 'the first request');
  w.bar.handlers.click(pick('issue'));
  await until(() => waiting.length === 2, 'the second request');
  waiting[0].resolve(reply(200, { lines: ['late line'], available: true, paused: false }));
  await turns();
  assert.ok(!w.container.innerHTML.includes('late line'), 'the late answer is dropped');
  waiting[1].resolve(reply(200, { text: 'ISSUE TEXT', hasLines: true }));
  await until(() => w.container.innerHTML.includes('ISSUE TEXT'), 'the second answer');
});

test('a failed answer shows the words, and no answer shows the usual words', async () => {
  const refused = world({ api: url => (url.startsWith('/api/admin/logs') ? reply(503, { error: 'The log could not be read.' }) : reply(200, LIST_BODY)) });
  refused.page.selectView('server');
  await until(() => refused.container.innerHTML.includes('The log could not be read.'), 'the words');
  const silent = world({ api: url => { if (url.startsWith('/api/admin/logs')) throw new Error('offline'); return reply(200, LIST_BODY); } });
  silent.page.selectView('server');
  await until(() => silent.container.innerHTML.includes('Octo did not answer. Try Refresh.'), 'the no-answer words');
  const odd = world({ api: url => (url.startsWith('/api/admin/logs') ? reply(500, {}) : reply(200, LIST_BODY)) });
  odd.page.selectView('server');
  await until(() => odd.container.innerHTML.includes('Octo could not load the log (error 500). Try Refresh.'), 'the status words');
});

test('Refresh reloads the Server log, and leaving it hides the bar', async () => {
  const w = world({ api: url => (url.startsWith('/api/admin/logs') ? reply(200, { lines: ['a'], available: true, paused: false }) : reply(200, LIST_BODY)) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'the log');
  const before = w.calls.filter(url => url.startsWith('/api/admin/logs')).length;
  w.page.reload();
  await until(() => w.calls.filter(url => url.startsWith('/api/admin/logs')).length === before + 1, 'the reload');
  w.page.selectView('crashes');
  assert.equal(w.bar.hidden, true);
  assert.equal(w.page.state().view, 'crashes');
});

test('the download name is the day of the time it is made', () => {
  assert.equal(C.logFileName(Date.parse('2026-01-09T12:00:00Z')), 'octo-server-log-2026-01-09.txt');
  assert.equal(typeof C.serverLogView, 'function');
});

test('the names can stay line shows once for a server panic and never for an app report', () => {
  const NOTICE = 'Song, artist, album or playlist names in these lines can stay.';
  const group = platform => ({
    signature: 'a1b2c3d4e5f60718', platform, os: null, kind: platform === 'server' ? 'panic' : 'crash',
    title: 'T', problem: 'p', place: 'x', message: 'boom', top: [], firstSeen: NOW, lastSeen: NOW, count: 1,
    versions: [], systems: [], people: [], reports: [], issue: null, openedOnGithubAt: null,
  });
  const count = html => html.split(NOTICE).length - 1;
  const draw = (platform, text) => C.renderDetail({ group: group(platform), text, draft: {} }, NOW);
  const server = draw('server', 'Server:\nOcto 1\n');
  assert.equal(count(server), 1, 'a server panic whose text lacks the line gets it under the message');
  assert.ok(server.indexOf('boom') < server.indexOf(NOTICE));
  assert.equal(count(draw('server', `Server:\nOcto 1\n${NOTICE}\n`)), 1, 'the text already carries it: shown once');
  assert.equal(count(draw('android', 'Octo 1\n')), 0);
  assert.equal(count(draw('ios', null)), 0);
});

test('the control line is one row, the bar is in the page, and nothing is cut with an ellipsis', () => {
  assert.ok(indexHtml.includes('class="cr-line"'));
  assert.ok(indexHtml.includes('id="crashes-log-bar"') && indexHtml.includes('id="crashes-views"'));
  assert.ok(indexHtml.indexOf('id="crashes-views"') < indexHtml.indexOf('id="crashes-log-bar"'));
  assert.ok(crashesCss.includes('.cr-log-bar') && crashesCss.includes('.cr-line'));
  assert.ok(!/ellipsis|text-overflow/i.test(crashesCss));
});
