// The Server log tab of the Crashes page: it joins the views row, draws the log as text under a
// caption for its mode, offers Everything and Warnings and errors, copies and downloads exactly
// what is shown, says what failed through the dashboard's Errors helpers, and drops late answers.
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
const adminSource = read('../admin.js');

const sandbox = { window: {}, Blob };
vm.createContext(sandbox);
vm.runInContext(crashesSource, sandbox);
const C = sandbox.window.OctoCrashes;

// The Errors block of admin.js: the page gets failure and failureWords from it through its env.
const errorsStart = adminSource.indexOf('// ── Errors');
const errorsEnd = adminSource.indexOf('// ── end Errors', errorsStart);
assert.ok(errorsStart > 0 && errorsEnd > errorsStart, 'the Errors block is in admin.js');
const errors = { console: { warn() {} } };
vm.createContext(errors);
vm.runInContext(`${adminSource.slice(errorsStart, errorsEnd)}\nthis.NO_ANSWER = NO_ANSWER;`, errors);

const NOW = Date.parse('2026-12-03T12:00:00Z');
const LIST_BODY = {
  groups: [], new: 0, serverTime: NOW,
  limits: { maxGroups: 100, textsPerGroup: 5, maxTextBytes: 67108864, maxAgeDays: 90 },
};
const EVERYTHING_CAPTION = "Not cleaned: holds this server's names and folders. Use Warnings and errors for an issue.";
const ISSUE_CAPTION = "Ready to paste into an issue: only warnings and errors, with this server's names and folders taken out.";

function reply(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: name => (/^content-type$/i.test(name) ? 'application/json' : null) },
    json: async () => body,
    text: async () => JSON.stringify(body),
  };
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

const hiddenButton = (html, action) => new RegExp(`data-cr-log="${action}"[^>]* hidden`).test(html);

function world(options = {}) {
  const bar = options.noBar ? null : makeEl();
  const calls = [];
  const saved = [];
  const toasts = [];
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
    navigator: options.navigator ?? {},
    document: options.noBar ? {} : { getElementById: id => (id === 'crashes-log-bar' ? bar : null) },
    isSecure: true,
    askDialog: async () => false,
    askConfirm: async () => true,
    note: () => {},
    toast: (text, kind) => { toasts.push([text, kind]); },
    failure: errors.failure,
    failureWords: errors.failureWords,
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
  return { env, bar, container, page, calls, saved, toasts };
}

test('the Server log tab joins the views row only when the page has its bar', () => {
  const without = world({ noBar: true });
  assert.equal(without.env.viewsBar.hidden, true, 'one view needs no row');
  const withBar = world();
  assert.equal(withBar.env.viewsBar.hidden, false);
  assert.ok(withBar.env.viewsBar.innerHTML.includes('Crashes') && withBar.env.viewsBar.innerHTML.includes('Server log'));
});

test('Everything draws the last lines as text under its caption, with Copy and Download', async () => {
  const w = world({ api: url => (url === '/api/admin/logs?lines=500' ? reply(200, { lines: ['<img src=x onerror=1>', 'plain'], available: true, paused: false }) : reply(200, LIST_BODY)) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'the log being drawn');
  assert.ok(w.container.innerHTML.includes('&lt;img src=x onerror=1&gt;'));
  assert.ok(!w.container.innerHTML.includes('<img'));
  assert.ok(w.container.innerHTML.includes(`<p class="cr-log-caption">${C.esc(EVERYTHING_CAPTION)}</p>`));
  assert.ok(!w.container.innerHTML.includes(C.esc(ISSUE_CAPTION)));
  assert.equal(w.bar.hidden, false);
  assert.ok(w.bar.innerHTML.includes('Everything') && w.bar.innerHTML.includes('Warnings and errors'));
  assert.ok(!w.bar.innerHTML.includes('For an issue'));
  assert.ok(w.bar.innerHTML.includes('data-cr-log="issue"'), 'the mode keeps its id');
  assert.ok(w.bar.innerHTML.includes('data-cr-log="copy"') && !hiddenButton(w.bar.innerHTML, 'copy'));
  assert.ok(w.bar.innerHTML.includes('data-cr-log="download"') && !hiddenButton(w.bar.innerHTML, 'download'));
});

test('Download in Everything saves exactly the lines shown under its own name', async () => {
  const w = world({ api: url => (url === '/api/admin/logs?lines=500' ? reply(200, { lines: ['a <b>', 'two'], available: true, paused: false }) : reply(200, LIST_BODY)) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'the log being drawn');
  w.bar.handlers.click(pick('download'));
  assert.equal(w.saved.length, 1);
  assert.equal(w.saved[0].name, 'octo-server-log-everything-2026-12-03.txt');
  assert.equal(await w.saved[0].blob.text(), 'a <b>\ntwo');
});

test('an empty or paused log says so', async () => {
  const empty = world({ api: () => reply(200, { lines: [], available: true, paused: false }) });
  empty.page.selectView('server');
  await until(() => empty.container.innerHTML.includes('The log has no lines yet.'), 'the empty words');
  assert.ok(hiddenButton(empty.bar.innerHTML, 'copy') && hiddenButton(empty.bar.innerHTML, 'download'), 'nothing to copy or save');
  const paused = world({ api: () => reply(200, { lines: [], available: false, paused: true }) });
  paused.page.selectView('server');
  await until(() => paused.container.innerHTML.includes('Octo is not writing a log file right now.'), 'the paused words');
});

test('Warnings and errors shows the cleaned text under its caption, and Download saves exactly it under a dated name', async () => {
  const text = 'Song, artist, album or playlist names in these lines can stay.\n\nWARN a <b>';
  const w = world({ api: url => (url === '/api/admin/logs/for-issue' ? reply(200, { text, hasLines: true }) : reply(200, { lines: ['x'], available: true, paused: false })) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'Everything');
  w.bar.handlers.click(pick('issue'));
  await until(() => w.container.innerHTML.includes('WARN a &lt;b&gt;'), 'the issue text');
  assert.ok(w.container.innerHTML.includes(`<p class="cr-log-caption">${C.esc(ISSUE_CAPTION)}</p>`));
  assert.ok(!w.container.innerHTML.includes(C.esc(EVERYTHING_CAPTION)));
  assert.ok(w.bar.innerHTML.includes('data-cr-log="download"') && !hiddenButton(w.bar.innerHTML, 'download'));
  assert.ok(w.bar.innerHTML.includes('data-cr-log="copy"') && !hiddenButton(w.bar.innerHTML, 'copy'));
  w.bar.handlers.click(pick('download'));
  assert.equal(w.saved.length, 1);
  assert.equal(w.saved[0].name, 'octo-server-log-2026-12-03.txt');
  assert.equal(await w.saved[0].blob.text(), text);
});

test('Copy and Download are hidden and do nothing when the log has no warnings', async () => {
  const w = world({ api: url => (url === '/api/admin/logs/for-issue' ? reply(200, { text: 'No warnings or errors are in the log yet.', hasLines: false }) : reply(200, { lines: ['x'], available: true, paused: false })) });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'Everything');
  w.bar.handlers.click(pick('issue'));
  await until(() => w.container.innerHTML.includes('No warnings or errors'), 'the issue text');
  assert.ok(hiddenButton(w.bar.innerHTML, 'download'), 'Download is hidden');
  assert.ok(hiddenButton(w.bar.innerHTML, 'copy'), 'Copy is hidden');
  w.bar.handlers.click(pick('download'));
  w.bar.handlers.click(pick('copy'));
  await turns();
  assert.equal(w.saved.length, 0);
  assert.equal(w.toasts.length, 0);
});

test('Copy puts the text on screen on the clipboard in either mode and says so, or says the browser blocked it', async () => {
  const copied = [];
  const api = url => (url === '/api/admin/logs/for-issue' ? reply(200, { text: 'WARN one', hasLines: true }) : reply(200, { lines: ['x', 'y'], available: true, paused: false }));
  const w = world({ api, navigator: { clipboard: { writeText: async text => { copied.push(text); } } } });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('cr-log'), 'Everything');
  w.bar.handlers.click(pick('copy'));
  await until(() => w.toasts.length === 1, 'the copy toast');
  assert.deepEqual(copied, ['x\ny']);
  assert.deepEqual(w.toasts, [['Copied.', 'ok']]);
  w.bar.handlers.click(pick('issue'));
  await until(() => w.container.innerHTML.includes('WARN one'), 'Warnings and errors');
  w.bar.handlers.click(pick('copy'));
  await until(() => w.toasts.length === 2, 'the second copy toast');
  assert.deepEqual(copied, ['x\ny', 'WARN one']);

  // No clipboard and no page to copy through: the browser gave no way to copy.
  const blocked = world({ api });
  blocked.page.selectView('server');
  await until(() => blocked.container.innerHTML.includes('cr-log'), 'Everything');
  blocked.bar.handlers.click(pick('copy'));
  await until(() => blocked.toasts.length === 1, 'the blocked toast');
  assert.deepEqual(blocked.toasts, [['Your browser blocked copying. Use Download instead.', 'error']]);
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

test("a refusal shows the server's words, no answer shows the no-answer words, and anything else says what failed", async () => {
  const refused = world({ api: url => (url.startsWith('/api/admin/logs') ? reply(503, { error: 'The log could not be read.' }) : reply(200, LIST_BODY)) });
  refused.page.selectView('server');
  await until(() => refused.container.innerHTML.includes('The log could not be read.'), 'the words');
  const silent = world({ api: url => { if (url.startsWith('/api/admin/logs')) throw Object.assign(new Error('offline'), { noAnswer: true }); return reply(200, LIST_BODY); } });
  silent.page.selectView('server');
  await until(() => silent.container.innerHTML.includes(C.esc(errors.NO_ANSWER)), 'the no-answer words');
  const odd = world({ api: url => (url.startsWith('/api/admin/logs') ? reply(500, {}) : reply(200, LIST_BODY)) });
  odd.page.selectView('server');
  await until(() => odd.container.innerHTML.includes('Octo could not load the log. Try Refresh.'), 'the fallback words');
  assert.ok(!odd.container.innerHTML.includes('500'), 'no status number reaches the page');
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

test('the download name is the day of the time it is made, with Everything named as such', () => {
  assert.equal(C.logFileName(Date.parse('2026-01-09T12:00:00Z')), 'octo-server-log-2026-01-09.txt');
  assert.equal(C.logFileName(Date.parse('2026-01-09T12:00:00Z'), 'issue'), 'octo-server-log-2026-01-09.txt');
  assert.equal(C.logFileName(Date.parse('2026-01-09T12:00:00Z'), 'everything'), 'octo-server-log-everything-2026-01-09.txt');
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
  assert.ok(indexHtml.includes('<div class="cr-views" id="crashes-views" role="tablist" aria-label="Crashes and logs views" hidden></div>'));
  assert.ok(crashesCss.includes('.cr-log-bar') && crashesCss.includes('.cr-line'));
  assert.ok(crashesCss.includes('.cr-log-bar .cr-log-actions {') && crashesCss.includes('.cr-log-caption {'));
  assert.ok(!/ellipsis|text-overflow/i.test(crashesCss));
});

test("the page's header says it holds the apps' crashes, the server's and the server's log", () => {
  assert.ok(indexHtml.includes("<p>Crashes from the Octo apps and this server, and the server's log. Report a crash on GitHub with its details already copied.</p>"));
  assert.ok(!indexHtml.includes('Every time an Octo app or this server closes unexpectedly'));
});

test('leaving while Server log is active and returning remounts the toolbar and reloads the log, while a crash spot switches back to Crashes', async () => {
  const sig = 'a1b2c3d4e5f60718';
  let logFetches = 0;
  const w = world({
    api: url => {
      if (url === '/api/admin/logs?lines=500') {
        logFetches += 1;
        return reply(200, { lines: [`line-${logFetches}`], available: true, paused: false });
      }
      if (url === `/api/admin/crash-reports/${sig}`) {
        return reply(200, {
          group: {
            signature: sig, platform: 'server', os: null, kind: 'panic',
            title: 'T', problem: 'p', place: 'x', message: 'boom', top: [],
            firstSeen: NOW, lastSeen: NOW, count: 1, versions: [], systems: [], people: [],
            reports: [], issue: null, openedOnGithubAt: null,
          },
          text: 'Server:\nOcto 1\n',
          draft: {},
        });
      }
      return reply(200, LIST_BODY);
    },
  });
  w.page.selectView('server');
  await until(() => w.container.innerHTML.includes('line-1'), 'initial log draw');
  assert.equal(w.bar.hidden, false);

  w.page.hide();
  assert.equal(w.bar.hidden, true);

  w.page.show();
  await until(() => w.container.innerHTML.includes('line-2'), 'reload log after returning');
  assert.equal(w.bar.hidden, false);
  assert.equal(w.page.state().view, 'server');

  w.page.hide();
  w.page.show(sig);
  await until(() => w.calls.includes(`/api/admin/crash-reports/${sig}`), 'crash deep link from Server log');
  assert.equal(w.page.state().view, 'crashes');
  assert.equal(w.bar.hidden, true);
});
