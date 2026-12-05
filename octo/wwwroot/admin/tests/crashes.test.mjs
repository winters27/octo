// The Crashes page: its drawing, the Report on GitHub link flow, the issue lookup, the page's
// routing and the pieces of admin.js that carry it. Plain fakes stand in for the browser and
// for GitHub; every wait is on work that has to happen, and timers are fired by hand.
//
//   node --test octo/wwwroot/admin/tests/crashes.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const crashesSource = read('../crashes.js');
const crashesCss = read('../crashes.css');
const adminSource = read('../admin.js');
const indexHtml = read('../index.html');
const iconsSvg = read('../icons.svg');
const fixture = JSON.parse(readFileSync(here('../../../../crates/octo/src/services/crash_reports/cases.json'), 'utf8'));

const sandbox = { window: {} };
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

const API = '/api/admin/crash-reports';
const SIG = 'a1b2c3d4e5f60718';
const REPO = 'winters27/octo-player';
const ISSUES = `https://github.com/${REPO}/issues/`;
const PREFIX = `${ISSUES}new?title=Crash&body=`;
const T0 = Date.parse('2026-12-03T12:00:00Z');
const NOW = Date.parse('2026-12-03T15:00:00Z');
const REPORT_ID = '11111111-1111-1111-1111-111111111111';
const LOOKS_7 = 'This%20looks%20like%20%237%20again.%0A%0A';

const plain = value => JSON.parse(JSON.stringify(value));

// Waits for work to happen, a turn at a time, and fails with the condition's text if it never does.
async function until(condition, words = 'the awaited work') {
  for (let turn = 0; turn < 500; turn += 1) {
    if (condition()) return;
    await new Promise(resolve => setImmediate(resolve));
  }
  assert.fail(`${words} never happened`);
}

function reply(status, body, extra = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    redirected: !!extra.redirected,
    headers: { get: name => (extra.headers && extra.headers[name]) ?? (/^content-type$/i.test(name) && body !== undefined ? 'application/json' : null) },
    json: async () => {
      if (body === undefined) throw new Error('no body');
      return body;
    },
    text: async () => {
      if (body === undefined) throw new Error('no body');
      return JSON.stringify(body);
    },
    blob: async () => extra.blob ?? { size: 1 },
  };
}

function routes(map) {
  return call => {
    const key = `${call.method} ${call.url}`;
    if (!Object.hasOwn(map, key)) return reply(404, { error: `no route ${key}` });
    const value = map[key];
    return typeof value === 'function' ? value(call) : value;
  };
}

function makeEl() {
  return { hidden: true, innerHTML: '', handlers: {}, addEventListener(type, fn) { this.handlers[type] = fn; } };
}

function makeContainer(query = {}) {
  return {
    innerHTML: '',
    handlers: {},
    addEventListener(type, fn) { this.handlers[type] = fn; },
    querySelector(selector) { return Object.hasOwn(query, selector) ? query[selector] : null; },
  };
}

function makeDocument(exec = true) {
  const doc = { events: [], attached: [], fields: [], activeElement: null, exec };
  doc.createElement = tag => {
    const el = {
      tag, style: {}, value: '', readOnly: false, attrs: {}, range: null,
      setAttribute(name, value) { this.attrs[name] = value; },
      focus() { doc.events.push('focus'); doc.activeElement = el; },
      select() { doc.events.push('select'); },
      setSelectionRange(a, b) { doc.events.push(`range ${a} ${b}`); el.range = [a, b]; },
    };
    doc.fields.push(el);
    return el;
  };
  doc.body = {
    appendChild(el) { doc.attached.push(el); doc.events.push('attach'); },
    removeChild(el) { doc.attached = doc.attached.filter(item => item !== el); doc.events.push('detach'); },
  };
  doc.execCommand = command => {
    doc.events.push(`exec ${command} attached=${doc.attached.length}`);
    return doc.exec;
  };
  return doc;
}

// A new tab. Reading `document` hands out a fresh object each time, and an object whose page has
// been closed refuses more writes, so only code that re-reads the document can rewrite the page.
function makeTab() {
  const tab = {
    closed: false, opener: 'parent', location: null, events: [], writes: [], reads: 0,
    link: { handlers: {}, addEventListener(type, fn) { this.handlers[type] = fn; } },
  };
  Object.defineProperty(tab, 'document', {
    get() {
      tab.reads += 1;
      const doc = {
        dead: false,
        open() { if (doc.dead) throw new Error('stale document'); tab.events.push('open'); },
        write(html) { if (doc.dead) throw new Error('stale document'); tab.events.push('write'); tab.writes.push(html); },
        close() { tab.events.push('close'); doc.dead = true; },
        getElementById(id) { return id === 'go' ? tab.link : null; },
      };
      return doc;
    },
  });
  return tab;
}

function makeEnv(options = {}) {
  const log = [];
  const calls = [];
  const hub = [];
  const timers = [];
  const out = { notes: [], toasts: [], dialogs: [], confirms: [], badges: [], saved: [], opened: [], pushes: [], replaces: [], backs: 0, copied: null };
  const history = {
    state: null,
    pushState(state, title, url) { history.state = state; out.pushes.push(url); },
    replaceState(state, title, url) { history.state = state; out.replaces.push(url); },
    back() { out.backs += 1; },
  };
  const tab = options.tab === undefined ? makeTab() : options.tab;
  const document = options.document ?? makeDocument(options.exec ?? true);
  const env = {
    header: { hidden: false },
    viewsBar: makeEl(),
    barEnd: null,
    api: async (url, opts = {}) => {
      calls.push({ url, method: opts.method || 'GET', body: opts.body, headers: opts.headers });
      log.push('api');
      const answer = options.api ? options.api(calls.at(-1)) : reply(200, {});
      if (answer instanceof Error) throw answer;
      return answer;
    },
    github: async url => {
      hub.push(url);
      log.push('github');
      const answer = options.github ? options.github(url) : reply(200, { items: [] });
      if (answer instanceof Error) throw answer;
      return answer;
    },
    open: (url, target) => { log.push('open'); out.opened.push([url, target]); return tab; },
    navigator: 'navigator' in options ? options.navigator : {
      clipboard: {
        writeText: text => {
          log.push('copy');
          out.copied = text;
          return options.writeText ? options.writeText(text) : Promise.resolve();
        },
      },
    },
    document,
    isSecure: options.isSecure ?? true,
    askDialog: async dialog => { out.dialogs.push(dialog); return false; },
    askConfirm: async (...args) => { out.confirms.push(args); return options.confirm ?? true; },
    note: (anchor, message, kind) => { out.notes.push({ anchor, message, kind }); },
    toast: (message, kind) => { out.toasts.push([message, kind]); },
    setBadge: count => { log.push('badge'); out.badges.push(count); },
    setTimeout: (fn, ms) => { const timer = { fn, ms, cleared: false, done: false }; timers.push(timer); return timer; },
    clearTimeout: timer => { if (timer) timer.cleared = true; },
    history,
    saveBlob: (blob, name) => { out.saved.push({ blob, name }); },
    now: () => options.now ?? NOW,
    failure: errors.failure,
    failureWords: errors.failureWords,
  };
  Object.assign(env, { out, log, calls, hub, timers, tab, doc: document, history });
  env.fire = () => {
    for (const timer of timers.slice()) {
      if (!timer.cleared && !timer.done) { timer.done = true; timer.fn(); }
    }
  };
  return env;
}

function mountPage(options = {}) {
  const env = makeEnv(options);
  const container = makeContainer(options.query);
  const page = C.mount(container, env);
  return { env, container, page };
}

function reportRow(extra = {}) {
  return {
    id: REPORT_ID, receivedAt: T0, happenedAt: T0, appVersion: '1.14.0', build: '1140',
    system: 'Android 15, Google Pixel 8', user: 'u1', bytes: 40, text: true, ...extra,
  };
}

function detailOf(options = {}) {
  const group = {
    signature: SIG, platform: 'android', os: null, kind: 'crash',
    title: 'Android 1.14.0: NullPointerException in MixAudioOutput.ringAt',
    problem: 'NullPointerException', place: 'MixAudioOutput.ringAt',
    message: "Attempt to read from field 'runs' on a null object reference",
    top: ['java.lang.NullPointerException', 'at app.winters.octo.audio.MixAudioOutput.ringAt(MixAudioOutput.kt:212)'],
    firstSeen: T0, lastSeen: T0, count: 1, versions: ['1.14.0'], systems: [], people: [],
    reports: [reportRow()], issue: null, openedOnGithubAt: null,
    ...options.group,
  };
  const draft = {
    repo: REPO, title: group.title, body: 'body', url: `${PREFIX}copied`, urlNoCopy: `${PREFIX}notcopied`,
    urlPrefix: PREFIX, encodedBody: 'body', clipboard: '\n| | |\n|---|---|\n| App | `Android 1.14.0 (1140)` |\n',
    ...options.draft,
  };
  return { group, text: options.text === undefined ? 'log line one\nlog line two\n' : options.text, draft };
}

function issueLink(number) {
  return { repo: REPO, number, url: `${ISSUES}${number}`, linkedAt: T0 };
}

function listOf(groups, extra = {}) {
  return {
    groups, new: groups.filter(group => group.new).length,
    limits: { maxGroups: 100, textsPerGroup: 5, maxTextBytes: 67108864, maxAgeDays: 90 },
    serverTime: NOW, ...extra,
  };
}

function routesFor(detail, more = {}) {
  return routes({
    [`GET ${API}/${SIG}`]: reply(200, detail),
    [`POST ${API}/${SIG}/opened`]: reply(200, { opened: true }),
    ...more,
  });
}

async function detailPage(detail, options = {}) {
  const world = mountPage({ api: routesFor(detail), ...options });
  world.page.show(SIG);
  await until(() => world.page.state().mode === 'detail' && world.container.innerHTML.includes('data-cr="report"'), 'the detail');
  return world;
}

const lastNote = env => env.out.notes.at(-1);

function unescapeHtml(text) {
  return text.replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&amp;/g, '&');
}
const textOf = html => unescapeHtml(html.replace(/<[^>]*>/g, '\n'));
const squash = text => text.replace(/`/g, '').replace(/\s+/g, ' ').trim();

// ---- drawing -----------------------------------------------------------------------------------

test('every field a report can carry is drawn as text, never as markup', () => {
  const hostile = '<img src=x onerror=alert(1)><script>alert(2)</script>';
  const detail = detailOf({
    group: {
      title: hostile, message: hostile, top: [hostile, hostile], versions: [hostile], kind: hostile, platform: hostile,
      reports: [reportRow({ appVersion: hostile, build: hostile, system: hostile, user: hostile })],
      issue: { repo: REPO, number: hostile, url: `${ISSUES}12`, linkedAt: T0 },
    },
    text: hostile,
  });
  const listing = C.renderList(listOf([{ ...detail.group, new: true }]), NOW);
  const page = C.renderDetail(detail, NOW);
  for (const html of [listing, page]) {
    assert.ok(!html.includes('<img'), 'no image tag');
    assert.ok(!html.includes('<script'), 'no script tag');
    assert.ok(html.includes('&lt;img'), 'the text is shown');
  }
});

test('a GitHub address is only used when it is one of the project issue addresses', () => {
  const fresh = `${ISSUES}new?title=a`;
  assert.equal(C.safeLink(fresh, ''), fresh);
  assert.equal(C.safeLink('https://evil.example/winters27/octo/issues/1', `${ISSUES}1`), `${ISSUES}1`);
  assert.equal(C.safeLink('javascript:alert(1)', ''), '');
  assert.equal(C.safeLink(`${ISSUES}12/../../x`, ''), '');
  assert.equal(C.safeLink('https://github.com/winters27/octo-evil/issues/1', ''), '');
  assert.equal(C.safeLink(`${ISSUES}12`, '', 'winters27/octo'), '', 'another repository is refused when one is named');
  assert.equal(C.safeLink(`${ISSUES}12`, '', REPO), `${ISSUES}12`);
  assert.equal(C.safeLink(undefined, undefined), '');
});

test('the looks-like address puts the line in front of the body for both copy states', () => {
  const draft = detailOf().draft;
  assert.equal(C.looksLikeUrl(draft, 7, false), `${PREFIX}${LOOKS_7}copied`);
  assert.equal(C.looksLikeUrl(draft, 7, true), `${PREFIX}${LOOKS_7}notcopied`);
  assert.equal(C.looksLikeLine(7), 'This looks like #7 again.\n\n');
  assert.equal(C.encode("a!'()*b~ c\n"), 'a%21%27%28%29%2Ab~%20c%0A');
  assert.equal(C.encode('\ud800'), '%EF%BF%BD');
});

test('the looks-like address stays under the length caps at the largest sizes in the fixture', () => {
  const largest = fixture.cases.filter(item => item.maximum === true && typeof item.output.url === 'string');
  assert.ok(largest.length >= 2, 'the fixture has its maximum cases');
  for (const item of largest) {
    const draft = { url: item.output.url, urlNoCopy: item.output.urlNoCopy, urlPrefix: item.output.urlPrefix };
    for (const failed of [false, true]) {
      const address = C.looksLikeUrl(draft, '9999999999', failed);
      const percents = address.split('%').length - 1;
      assert.ok(address.length <= 2000, `${item.name} ${failed}: ${address.length} characters`);
      assert.ok(57 + address.length + 2 * percents <= 3000, `${item.name} ${failed}: the sign-in round trip`);
      assert.ok(new URL(address).searchParams.get('body').startsWith(C.looksLikeLine('9999999999')));
    }
  }
});

test('app words match the fixture the apps share', () => {
  assert.ok(fixture.appWords.length >= 6);
  for (const row of fixture.appWords) assert.equal(C.appWords(row.platform, row.os), row.words);
  assert.equal(C.appWords('desktop', null), 'Desktop');
  assert.equal(C.appWords('toaster', null), 'toaster');
});

test('the list says what is empty and what failed', async () => {
  const empty = mountPage({ api: routes({ [`GET ${API}`]: reply(200, listOf([])) }) });
  empty.page.show('');
  await until(() => empty.container.innerHTML.includes('No crashes yet'));
  assert.ok(empty.container.innerHTML.includes('When an Octo app closes unexpectedly, the details arrive here on its next start.'));

  const down = mountPage({ api: routes({ [`GET ${API}`]: reply(503, { error: 'Octo could not read its crash reports. Try again later.' }) }) });
  down.page.show('');
  await until(() => down.container.innerHTML.includes('state-error'));
  assert.ok(down.container.innerHTML.includes('Octo could not read its crash reports. Try again later.'));
  assert.ok(down.container.innerHTML.includes('role="alert"'));

  const gone = mountPage({ api: () => Object.assign(new Error('offline'), { noAnswer: true }) });
  gone.page.show('');
  await until(() => gone.container.innerHTML.includes(C.esc(errors.NO_ANSWER)));

  const odd = mountPage({ api: routes({ [`GET ${API}`]: reply(500, {}) }) });
  odd.page.show('');
  await until(() => odd.container.innerHTML.includes('Octo could not load the crashes. Try Refresh.'));
  assert.ok(!odd.container.innerHTML.includes('500'), 'no status number reaches the page');
});

test('the list draws a row per crash with its words, chips and the keeping rule', () => {
  const group = { ...detailOf().group, count: 12, firstSeen: T0 - 13 * 86400000, new: true, issue: issueLink(9), versions: ['1.14.0', '1.13.0'] };
  const html = C.renderList(listOf([group]), NOW);
  assert.ok(html.includes(`data-cr="open" data-sig="${SIG}"`));
  assert.ok(html.includes('Android · Seen 12 times · 3 h ago · 1.14.0'));
  assert.ok(html.includes('<span class="cr-chip">New</span>'));
  assert.ok(html.includes('<span class="cr-pill">#9</span>'));
  assert.ok(html.includes('Octo keeps the newest 100 crashes and removes reports older than 90 days.'));
  assert.equal(C.relWhen(NOW, NOW), 'just now');
  assert.equal(C.relWhen(NOW - 5 * 60000, NOW), '5 min ago');
  assert.equal(C.relWhen(NOW - 30 * 3600000, NOW), 'yesterday');
  assert.equal(C.relWhen(NOW - 4 * 86400000, NOW), '4 days ago');
  assert.equal(C.relWhen(NOW + 5000, NOW), 'just now');
});

test('the detail hides Download .txt and says so when no log text was kept', () => {
  const without = C.renderDetail(detailOf({ text: null }), NOW);
  assert.ok(!without.includes('data-cr="download"'));
  assert.ok(without.includes('The full log was not kept.'));
  const kept = C.renderDetail(detailOf(), NOW);
  assert.ok(kept.includes('data-cr="download"'));
  assert.ok(kept.includes('log line one'));
  for (const name of ['report', 'copy', 'remove', 'back']) assert.ok(kept.includes(`data-cr="${name}"`), name);
});

test('titles wrap: nothing in the markup or the stylesheet cuts text short', () => {
  const long = 'W'.repeat(240);
  const detail = detailOf({ group: { title: long } });
  for (const html of [C.renderList(listOf([detail.group]), NOW), C.renderDetail(detail, NOW)]) {
    assert.ok(html.includes(long), 'the whole title is in the page');
    assert.ok(!/ellipsis|text-overflow/i.test(html));
  }
  assert.ok(!/ellipsis|text-overflow/i.test(crashesCss));
  assert.match(crashesCss, /\.cr-title\s*\{[^}]*overflow-wrap:\s*anywhere/);
  assert.match(crashesCss, /\.cr-detail-head h1\s*\{[^}]*overflow-wrap:\s*anywhere/);
});

// ---- the copied details and the page say the same --------------------------------------------

function resolveValue(value) {
  if (Array.isArray(value)) return value.map(resolveValue);
  if (value && typeof value === 'object') {
    if ('concat' in value) return value.concat.map(resolveValue).join('');
    const parts = Array.from({ length: value.count }, (item, index) => value.repeat.replaceAll('{i}', String(index + 1)));
    return parts.join(value.join ?? '\n');
  }
  return value;
}

function detailFromCase(item) {
  const input = Object.fromEntries(Object.entries(item.input).map(([key, value]) => [key, resolveValue(value)]));
  const day = text => Date.parse(`${text}T12:00:00Z`);
  const group = {
    signature: input.signature, platform: input.platform, os: input.os, kind: input.kind, title: input.title,
    message: input.message, top: input.top, firstSeen: day(input.firstSeen), lastSeen: day(input.lastSeen),
    count: input.count, versions: input.versions, issue: null,
    reports: [{
      id: REPORT_ID, receivedAt: day(input.lastSeen), appVersion: input.appVersion, build: input.build,
      system: input.system, text: input.log != null,
    }],
  };
  return { group, text: input.log, draft: { repo: item.output.repo, clipboard: item.output.clipboard, url: item.output.url, urlNoCopy: item.output.urlNoCopy, urlPrefix: item.output.urlPrefix } };
}

test('the copied details and the page show the same facts, messages and lines', () => {
  const cutMarker = /\((older lines )?cut, the \.txt file has (the rest|them)\)/;
  const checked = fixture.cases.filter(item => item.maximum !== true && typeof item.output.clipboard === 'string');
  assert.ok(checked.length >= 8, 'the fixture has its ordinary cases');
  let tableRows = 0;
  let blockLines = 0;
  for (const item of checked) {
    const html = C.renderDetail(detailFromCase(item), NOW);
    const raw = textOf(html);
    const squashed = squash(raw);
    const clipboard = item.output.clipboard;

    for (const row of clipboard.matchAll(/^\| (App|Device|Kind|Seen|Versions|Signature) \| (.*) \|$/gm)) {
      const value = squash(row[2].replace(/\\\|/g, '|'));
      assert.ok(squashed.includes(value), `${item.name}: the ${row[1]} cell "${value}" is on the page`);
      tableRows += 1;
    }
    for (const block of clipboard.matchAll(/^(`{3,})text\n([\s\S]*?)\n\1$/gm)) {
      for (const line of block[2].split('\n')) {
        const cut = cutMarker.test(line);
        const wanted = (cut ? line.replace(cutMarker, '') : line).trimEnd();
        if (wanted.trim() === '') continue;
        assert.ok(raw.includes(wanted), `${item.name}: the line "${wanted.slice(0, 60)}" is on the page`);
        blockLines += 1;
      }
    }
  }
  assert.ok(tableRows >= 8 * 6, 'the table cells were compared');
  assert.ok(blockLines >= 20, 'the fenced lines were compared');
});

// ---- the page's markup and icons ---------------------------------------------------------------

test('the index loads crashes.js before admin.js and carries the pane, the badge and the dialog link', () => {
  const at = text => indexHtml.indexOf(text);
  const listening = at('<script src="/admin/listening.js"></script>');
  const crashes = at('<script src="/admin/crashes.js"></script>');
  const admin = at('<script src="/admin/admin.js"></script>');
  assert.ok(listening > 0 && crashes > listening && admin > crashes, 'script order');
  for (const piece of [
    '<link rel="stylesheet" href="/admin/crashes.css" />', 'data-pane="crashes"', 'data-tab="crashes"', 'data-crashes-badge',
    'id="crashes-root"', 'id="crashes-header"', 'id="crashes-views"', 'id="crashes-bar-end"', 'id="crashes-refresh"',
  ]) assert.ok(indexHtml.includes(piece), piece);
  const anchor = /<a [^>]*id="ask-link"[^>]*>/.exec(indexHtml);
  assert.ok(anchor, 'the dialog has a link');
  assert.ok(anchor[0].includes('target="_blank"') && anchor[0].includes('rel="noopener noreferrer"') && anchor[0].includes('hidden'));
  const pane = indexHtml.slice(at('<section data-pane="crashes">'), at('<!-- ─── STATUS'));
  assert.ok(pane.length > 100 && pane.includes('</section>'));
  const used = [...pane.matchAll(/href="#(i-[a-z0-9-]+)"/g)].map(match => match[1])
    .concat([...crashesSource.matchAll(/'(i-[a-z0-9-]+)'/g)].map(match => match[1]))
    .concat([...indexHtml.matchAll(/data-tab="crashes"[\s\S]*?href="#(i-[a-z0-9-]+)"/g)].map(match => match[1]));
  assert.ok(used.length >= 6);
  for (const id of used) assert.ok(iconsSvg.includes(`id="${id}"`), `${id} is in the sprite`);
});

test('no GitHub credential is read, kept or sent anywhere in the page', () => {
  const glue = adminSource.slice(adminSource.indexOf('// ── Crashes'), adminSource.indexOf("// The browser's own confirm()"));
  assert.ok(glue.includes("credentials: 'omit'") && glue.includes("referrerPolicy: 'no-referrer'"));
  for (const source of [crashesSource, glue]) {
    assert.ok(!/authorization|bearer|access_token|client_secret|oauth|x-github|\bpat\b/i.test(source));
  }
});

// ---- Report on GitHub: copy, tab, outcome -----------------------------------------------------

test('Report on GitHub starts the copy and opens the tab before anything is awaited', async () => {
  const { env, page } = await detailPage(detailOf(), { writeText: () => new Promise(() => {}) });
  const before = env.log.length;
  const run = page.report();
  assert.deepEqual(env.log.slice(before, before + 3), ['copy', 'open', 'api'], 'copy, then the tab, then the opened note');
  assert.equal(env.out.copied, detailOf().draft.clipboard);
  assert.deepEqual(plain(env.out.opened), [['about:blank', '_blank']]);
  await until(() => env.timers.length >= 2, 'both waits');
  env.fire();
  await run;
});

test('a missing or insecure clipboard copies through an attached, selected, readable field', async () => {
  const clipboardText = 'details here';
  const absent = makeEnv({ navigator: null });
  assert.equal(await C.copyText(absent, clipboardText), true);
  assert.deepEqual(absent.doc.events, ['attach', 'focus', 'select', `range 0 ${clipboardText.length}`, 'exec copy attached=1', 'detach']);
  const field = absent.doc.fields[0];
  assert.equal(field.readOnly, true);
  assert.equal(field.value, clipboardText);
  assert.equal(field.style.position, 'fixed');
  assert.equal(field.style.opacity, '0');
  assert.equal(field.style.fontSize, '16px');
  assert.ok(!('display' in field.style) && !('visibility' in field.style), 'never hidden');

  const insecure = makeEnv({ isSecure: false });
  assert.equal(await C.copyText(insecure, clipboardText), true);
  assert.equal(insecure.out.copied, null, 'writeText is not called outside a secure page');
  assert.equal(insecure.doc.fields.length, 1);

  const refused = makeEnv({ navigator: null, exec: false });
  assert.equal(await C.copyText(refused, clipboardText), false, 'a refused copy command is a failed copy');
  assert.equal(refused.doc.attached.length, 0, 'the field is removed either way');

  const rejected = makeEnv({ writeText: () => Promise.reject(new Error('denied')) });
  assert.equal(await C.copyText(rejected, clipboardText), true, 'a refused clipboard call falls back to the field');
});

test('a failed copy opens the address whose body says to copy from the page, and says so', async () => {
  const { env, page } = await detailPage(detailOf(), { navigator: null, exec: false });
  await page.report();
  assert.equal(env.tab.location, `${PREFIX}notcopied`);
  assert.deepEqual(plain(lastNote(env)).kind, 'error');
  assert.equal(lastNote(env).message, 'Copying did not work. Use Download .txt and attach the file.');

  const bare = await detailPage(detailOf({ text: null }), { navigator: null, exec: false });
  await bare.page.report();
  assert.equal(lastNote(bare.env).message, 'Copying did not work. Copy the message and the top of the stack from this page.');
});

test('a hostile no-copy address is replaced by the draft address and nothing else is opened', async () => {
  const detail = detailOf({ draft: { urlNoCopy: 'javascript:alert(1)' } });
  const { env, page } = await detailPage(detail, { navigator: null, exec: false });
  await page.report();
  assert.equal(env.tab.location, detail.draft.url);
  assert.deepEqual(plain(env.out.opened).map(item => item[0]), ['about:blank']);
});

test('a copy or a lookup that has not settled after four seconds counts as failed', async () => {
  const { env, page } = await detailPage(detailOf(), { writeText: () => new Promise(() => {}), github: () => new Promise(() => {}) });
  const run = page.report();
  await until(() => env.timers.length >= 2, 'the two waits');
  assert.ok(env.timers.every(timer => timer.ms === C.WAIT_MS));
  assert.equal(env.tab.location, null, 'nothing happens before the wait is over');
  env.fire();
  await run;
  assert.equal(env.tab.location, `${PREFIX}notcopied`, 'an unsettled copy is a failed copy and an unsettled lookup is a new crash');
  assert.ok(env.timers.every(timer => timer.cleared || timer.done));
});

test('the new tab is written with document.open, write and close, and its link has no referrer', async () => {
  const detail = detailOf();
  const { env, page } = await detailPage(detail);
  await page.report();
  assert.equal(env.tab.opener, null);
  assert.deepEqual(env.tab.events.slice(0, 3), ['open', 'write', 'close']);
  const html = env.tab.writes[0];
  assert.ok(html.includes('rel="noreferrer"'));
  assert.ok(html.includes(`href="${C.esc(detail.draft.url)}"`));
  assert.ok(html.includes('id="go"'));
  assert.ok(html.includes('Looking for this crash on GitHub. If nothing happens, use the link below.'));
  assert.equal(env.tab.location, detail.draft.url);
});

test('a crash already on GitHub is never navigated to and the tab says where it is', async () => {
  const detail = detailOf({ group: { issue: issueLink(12) } });
  const github = url => (url.endsWith('/issues/12')
    ? reply(200, { number: 12, html_url: `${ISSUES}12`, state: 'open' })
    : reply(200, { items: [] }));
  const { env, page } = await detailPage(detail, { github });
  await page.report();
  assert.equal(env.tab.location, null, 'the tab is not sent to a new issue');
  assert.deepEqual(env.tab.events, ['open', 'write', 'close', 'open', 'write', 'close'], 'the tab is rewritten in place');
  assert.ok(env.tab.reads >= 3, 'the document is read again for the rewrite');
  const html = env.tab.writes[1];
  assert.ok(html.includes('This crash is already on GitHub as #12.'));
  assert.ok(html.includes(`href="${ISSUES}12"`) && html.includes('rel="noreferrer"') && html.includes('Open #12 on GitHub'));
  assert.deepEqual(env.out.dialogs, []);
});

test('the note is info when the details were copied and error when they were not', async () => {
  const detail = detailOf({ group: { issue: issueLink(12) } });
  const github = url => (url.endsWith('/issues/12') ? reply(200, { number: 12, html_url: `${ISSUES}12`, state: 'open' }) : reply(200, { items: [] }));
  const copied = await detailPage(detail, { github });
  await copied.page.report();
  assert.equal(lastNote(copied.env).kind, 'info');
  assert.equal(lastNote(copied.env).message, 'This crash is already on GitHub as #12. The crash details are on your clipboard. Open #12 and paste them as a comment.');

  const failed = await detailPage(detail, { github, navigator: null, exec: false });
  await failed.page.report();
  assert.equal(lastNote(failed.env).kind, 'error');
  assert.ok(lastNote(failed.env).message.includes('Copying did not work. Use Download .txt and attach the file as a comment.'));
});

test('a click on the tab link stops the automatic jump', async () => {
  let release = null;
  const { env, page } = await detailPage(detailOf(), { github: () => new Promise(resolve => { release = resolve; }) });
  const run = page.report();
  await until(() => release && env.tab.link.handlers.click, 'the lookup and the link');
  env.tab.link.handlers.click();
  release(reply(200, { items: [] }));
  await run;
  assert.equal(env.tab.location, null);
  assert.deepEqual(env.out.dialogs, []);
});

test('a blocked or closed tab opens the dialog with a real link', async () => {
  const detail = detailOf();
  const blocked = await detailPage(detail, { tab: null });
  await blocked.page.report();
  const closedTab = makeTab();
  closedTab.closed = true;
  const closed = await detailPage(detail, { tab: closedTab });
  await closed.page.report();
  for (const world of [blocked, closed]) {
    assert.equal(world.env.out.dialogs.length, 1);
    const dialog = plain(world.env.out.dialogs[0]);
    assert.equal(dialog.title, 'Report on GitHub');
    assert.equal(dialog.confirm, 'Open GitHub');
    assert.equal(dialog.cancel, 'Close');
    assert.deepEqual(dialog.link, { href: detail.draft.url, label: 'Open GitHub' });
    assert.ok(dialog.message.startsWith('Your browser did not open a new tab. '));
  }
});

test('an older closed issue is named in the new address', async () => {
  const github = () => reply(200, {
    items: [
      { number: 8, state: 'closed', state_reason: 'completed', html_url: `${ISSUES}8` },
      { number: 20, state: 'closed', state_reason: 'completed', html_url: `${ISSUES}20` },
    ],
  });
  const { env, page } = await detailPage(detailOf(), { github });
  await page.report();
  assert.equal(env.tab.location, `${PREFIX}${LOOKS_7.replace('%237', '%2320')}copied`);
});

test('a second click while a report runs does nothing', async () => {
  let release = null;
  let asked = 0;
  const github = () => {
    asked += 1;
    return asked === 1 ? new Promise(resolve => { release = resolve; }) : reply(200, { items: [] });
  };
  const { env, page } = await detailPage(detailOf(), { github });
  const first = page.report();
  const second = page.report();
  await until(() => release, 'the lookup');
  release(reply(200, { items: [] }));
  await Promise.all([first, second]);
  assert.equal(env.out.opened.length, 1);
  assert.equal(page.state().reporting, false);
  await page.report();
  assert.equal(env.out.opened.length, 2, 'a later click works again');
});

test('Copy details copies again and says how it went', async () => {
  const detail = detailOf();
  const good = await detailPage(detail);
  await good.page.copyDetails();
  assert.equal(good.env.out.copied, detail.draft.clipboard);
  assert.equal(lastNote(good.env).kind, 'ok');
  assert.equal(lastNote(good.env).message, 'Copied. Paste the details where the issue asks for them.');

  const bad = await detailPage(detail, { navigator: null, exec: false });
  await bad.page.copyDetails();
  assert.equal(lastNote(bad.env).kind, 'error');
  assert.equal(lastNote(bad.env).message, 'Copying did not work. Use Download .txt and attach the file.');
});

// ---- finding the crash on GitHub ---------------------------------------------------------------

const searchUrl = `https://api.github.com/search/issues?q=${SIG}+repo:${REPO}+is:issue`;
const storedUrl = number => `https://api.github.com/repos/${REPO}/issues/${number}`;
const hit = (number, state = 'open', reason = null, extra = {}) => ({ number, state, state_reason: reason, html_url: `${ISSUES}${number}`, ...extra });
const answers = map => url => {
  const value = map[url];
  if (value === undefined) return reply(200, { items: [] });
  return typeof value === 'function' ? value() : value;
};
const issueApi = routes({
  [`DELETE ${API}/${SIG}/issue`]: reply(200, { cleared: true }),
  [`PUT ${API}/${SIG}/issue`]: call => {
    const number = Number(/(\d+)$/.exec(JSON.parse(call.body).link)[1]);
    return reply(200, { issue: issueLink(number) });
  },
});

test('a stored open issue is found without searching', async () => {
  const env = makeEnv({ api: issueApi, github: answers({ [storedUrl(12)]: reply(200, hit(12)) }) });
  const found = plain(await C.findIssue(env, detailOf({ group: { issue: issueLink(12) } })));
  assert.deepEqual(found, { kind: 'existing', gone: 0, number: 12, url: `${ISSUES}12`, closed: false });
  assert.deepEqual(env.hub, [storedUrl(12)]);
  assert.equal(env.calls.length, 0);
});

test('a stored issue that cannot be read still counts as the crash being on GitHub', async () => {
  for (const github of [() => new Error('offline'), () => reply(503, {}), () => reply(200, undefined)]) {
    const env = makeEnv({ api: issueApi, github });
    const found = plain(await C.findIssue(env, detailOf({ group: { issue: issueLink(12) } })));
    assert.equal(found.kind, 'existing');
    assert.equal(found.number, 12);
    assert.equal(env.calls.length, 0, 'the stored link is kept');
  }
});

test('a stored issue that is gone is forgotten and the search goes on', async () => {
  for (const status of [404, 410]) {
    const detail = detailOf({ group: { issue: issueLink(12) } });
    const env = makeEnv({ api: issueApi, github: answers({ [storedUrl(12)]: reply(status, {}) }) });
    const found = plain(await C.findIssue(env, detail));
    assert.deepEqual(found, { kind: 'new', gone: 12 });
    assert.deepEqual(env.calls.map(call => call.method), ['DELETE']);
    assert.equal(detail.group.issue, null);
    assert.equal(env.hub[1], searchUrl);
  }
});

test('a stored issue closed as completed leads to a looks-like, not a new crash report', async () => {
  const env = makeEnv({ api: issueApi, github: answers({ [storedUrl(12)]: reply(200, hit(12, 'closed', 'completed')) }) });
  const found = plain(await C.findIssue(env, detailOf({ group: { issue: issueLink(12) } })));
  assert.deepEqual(found, { kind: 'looks', gone: 0, number: 12 });
});

test('the lowest open match wins and is linked to the crash', async () => {
  const detail = detailOf();
  const env = makeEnv({ api: issueApi, github: answers({ [searchUrl]: reply(200, { items: [hit(9), hit(4), hit(2, 'closed', 'duplicate')] }) }) });
  const found = plain(await C.findIssue(env, detail));
  assert.deepEqual(found, { kind: 'existing', gone: 0, number: 4, url: `${ISSUES}4`, closed: false });
  assert.deepEqual(env.calls.map(call => [call.method, JSON.parse(call.body).link]), [['PUT', `${ISSUES}4`]]);
  assert.equal(detail.group.issue.number, 4);
});

test('the best closed duplicate or not-planned match wins, and the stored one comes first', async () => {
  const items = [hit(8, 'closed', 'duplicate'), hit(12, 'closed', 'not_planned'), hit(20, 'closed', 'completed')];
  const env = makeEnv({ api: issueApi, github: answers({ [searchUrl]: reply(200, { items }) }) });
  const found = plain(await C.findIssue(env, detailOf()));
  assert.deepEqual(found, { kind: 'existing', gone: 0, number: 12, url: `${ISSUES}12`, closed: true });

  const stored = makeEnv({ api: issueApi, github: answers({ [storedUrl(5)]: reply(200, hit(5, 'closed', 'duplicate')), [searchUrl]: reply(200, { items }) }) });
  const first = plain(await C.findIssue(stored, detailOf({ group: { issue: issueLink(5) } })));
  assert.deepEqual(first, { kind: 'existing', gone: 0, number: 5, url: `${ISSUES}5`, closed: true });
});

test('a crash nobody reported is new, and a failed search is the same', async () => {
  for (const github of [() => reply(200, { items: [] }), () => reply(403, {}), () => new Error('offline'), () => reply(200, undefined)]) {
    const env = makeEnv({ api: issueApi, github });
    assert.deepEqual(plain(await C.findIssue(env, detailOf())), { kind: 'new', gone: 0 });
  }
});

test('pull requests, other repositories and odd addresses in a search answer are ignored', async () => {
  const items = [
    hit(3, 'open', null, { pull_request: {} }),
    hit(4, 'open', null, { html_url: 'https://github.com/winters27/octo/issues/4' }),
    hit(5, 'open', null, { html_url: 'https://evil.example/winters27/octo-player/issues/5' }),
    hit('6', 'open'),
    hit(7, 'open', null, { html_url: `${ISSUES}7/extra` }),
    null,
  ];
  const env = makeEnv({ api: issueApi, github: answers({ [searchUrl]: reply(200, { items }) }) });
  assert.deepEqual(plain(await C.findIssue(env, detailOf())), { kind: 'new', gone: 0 });
  assert.equal(env.calls.length, 0);
});

test('a stored link that turns out to be a pull request or an odd address is forgotten', async () => {
  for (const info of [hit(12, 'open', null, { pull_request: {} }), hit(12, 'open', null, { html_url: 'https://evil.example/x/issues/12' })]) {
    const detail = detailOf({ group: { issue: issueLink(12) } });
    const env = makeEnv({ api: issueApi, github: answers({ [storedUrl(12)]: reply(200, info) }) });
    assert.deepEqual(plain(await C.findIssue(env, detail)), { kind: 'new', gone: 0 });
    assert.deepEqual(env.calls.map(call => call.method), ['DELETE']);
    assert.equal(detail.group.issue, null);
  }
});

test('an issue that moved is linked at its new address', async () => {
  const detail = detailOf({ group: { issue: issueLink(12) } });
  const github = answers({ [storedUrl(12)]: reply(200, hit(30), { redirected: true }) });
  const env = makeEnv({ api: issueApi, github });
  const found = plain(await C.findIssue(env, detail));
  assert.deepEqual(found, { kind: 'existing', gone: 0, number: 30, url: `${ISSUES}30`, closed: false });
  assert.deepEqual(env.calls.map(call => [call.method, JSON.parse(call.body).link]), [['PUT', `${ISSUES}30`]]);
  assert.equal(detail.group.issue.number, 30);
});

test('the search names the signature and the repository and never searches the body only', async () => {
  const env = makeEnv({ api: issueApi });
  await C.findIssue(env, detailOf());
  assert.deepEqual(env.hub, [searchUrl]);
  assert.ok(!env.hub[0].includes('in:body'));
  assert.ok(!env.hub[0].includes('Authorization'));
});

// ---- the page: badge, routing, actions --------------------------------------------------------

test('the list is drawn before the viewed call and only then does the badge clear', async () => {
  const group = { ...detailOf().group, new: true };
  let drawnWhenViewed = null;
  let world = null;
  const api = routes({
    [`GET ${API}`]: reply(200, listOf([group])),
    [`POST ${API}/viewed`]: call => {
      drawnWhenViewed = { html: world.container.innerHTML, body: JSON.parse(call.body), badges: world.env.out.badges.length };
      return reply(200, { viewedAt: NOW });
    },
  });
  world = mountPage({ api });
  world.page.show('');
  await until(() => world.env.out.badges.length === 1, 'the badge');
  assert.ok(drawnWhenViewed.html.includes('cr-row'), 'the list was on screen first');
  assert.deepEqual(drawnWhenViewed.body, { upTo: NOW });
  assert.equal(drawnWhenViewed.badges, 0, 'the badge had not been cleared yet');
  assert.deepEqual(world.env.out.badges, [0]);
});

test('nothing is marked viewed when nothing is new', async () => {
  const world = mountPage({ api: routes({ [`GET ${API}`]: reply(200, listOf([detailOf().group])) }) });
  world.page.show('');
  await until(() => world.container.innerHTML.includes('cr-row'));
  assert.deepEqual(world.env.calls.map(call => call.method), ['GET']);
  assert.deepEqual(world.env.out.badges, []);
});

test('a deep link opens the detail and hides the pane header', async () => {
  const detail = detailOf();
  const { env, container, page } = await detailPage(detail);
  assert.equal(env.header.hidden, true);
  assert.ok(container.innerHTML.includes(C.esc(detail.group.title)));
  assert.deepEqual(plain(page.state()), { mode: 'detail', sig: SIG, view: 'crashes', active: true, reporting: false });
});

test('opening a crash pushes one history entry and Back after that goes back in history', async () => {
  const world = mountPage({ api: routesFor(detailOf(), { [`GET ${API}`]: reply(200, listOf([detailOf().group])) }) });
  world.page.show('');
  await until(() => world.container.innerHTML.includes('cr-row'));
  world.page.open(SIG);
  assert.deepEqual(world.env.out.pushes, [`#crashes/${SIG}`]);
  assert.deepEqual(plain(world.env.history.state), { crashes: true });
  await until(() => world.container.innerHTML.includes('data-cr="report"'));
  const listCalls = world.env.calls.filter(call => call.url === API).length;
  world.page.back();
  assert.equal(world.env.out.backs, 1);
  assert.equal(world.env.calls.filter(call => call.url === API).length, listCalls, 'the list is drawn by the address change, not by Back itself');
});

test('Back on a deep-linked detail goes to the list without leaving the dashboard', async () => {
  const world = mountPage({ api: routesFor(detailOf(), { [`GET ${API}`]: reply(200, listOf([detailOf().group])) }) });
  world.page.show(SIG);
  await until(() => world.container.innerHTML.includes('data-cr="report"'));
  world.page.back();
  assert.equal(world.env.out.backs, 0, 'history.back() would leave the page');
  assert.deepEqual(world.env.out.replaces, ['#crashes']);
  await until(() => world.container.innerHTML.includes('cr-row'));
  assert.equal(world.page.state().mode, 'list');
  assert.equal(world.env.header.hidden, false);
});

test('the route hook accepts only sixteen lower-case hex digits', async () => {
  const world = mountPage({ api: routesFor(detailOf(), { [`GET ${API}`]: reply(200, listOf([detailOf().group])) }) });
  world.page.show('');
  await until(() => world.container.innerHTML.includes('cr-row'));
  const detailCalls = () => world.env.calls.filter(call => call.url === `${API}/${SIG}`).length;
  for (const spot of ['../x', SIG.toUpperCase(), SIG.slice(1), `${SIG}0`, '__proto__', `${SIG}/x`]) {
    world.page.route(spot);
    await until(() => world.page.state().mode === 'list');
  }
  assert.equal(detailCalls(), 0, 'nothing odd reaches the server');
  assert.equal(world.env.out.replaces.length, 6);
  assert.ok(world.env.out.replaces.every(url => url === '#crashes'));
  world.page.route(SIG);
  await until(() => world.page.state().mode === 'detail' && detailCalls() === 1);
});

test('an answer that arrives after the page was left is dropped', async () => {
  let release = null;
  const world = mountPage({ api: call => (call.url === API ? new Promise(resolve => { release = resolve; }) : reply(200, {})) });
  world.page.show('');
  await until(() => release, 'the list request');
  world.page.hide();
  release(reply(200, listOf([{ ...detailOf().group, new: true }])));
  for (let turn = 0; turn < 20; turn += 1) await new Promise(resolve => setImmediate(resolve));
  assert.ok(!world.container.innerHTML.includes('cr-row'));
  assert.deepEqual(world.env.calls.map(call => call.method), ['GET'], 'no viewed call');
  assert.deepEqual(world.env.out.badges, []);
});

test('a crash that is gone says so and shows the list', async () => {
  const world = mountPage({ api: routes({
    [`GET ${API}/${SIG}`]: reply(404, { error: 'That crash is not here.' }),
    [`GET ${API}`]: reply(200, listOf([])),
  }) });
  world.page.show(SIG);
  await until(() => world.container.innerHTML.includes('No crashes yet'));
  assert.deepEqual(plain(world.env.out.toasts), [['That crash is not here anymore.', 'error']]);
  assert.deepEqual(world.env.out.replaces, ['#crashes']);
});

test('Remove asks first, deletes, and leaves the detail', async () => {
  const api = routesFor(detailOf(), { [`DELETE ${API}/${SIG}`]: reply(200, { removed: true }) });
  const no = mountPage({ api, confirm: false });
  no.page.open(SIG);
  await until(() => no.container.innerHTML.includes('data-cr="remove"'));
  await no.page.remove();
  assert.equal(no.env.out.confirms.length, 1);
  assert.equal(no.env.out.confirms[0][3], true, 'the question is a destructive one');
  assert.ok(!no.env.calls.some(call => call.method === 'DELETE'));
  assert.equal(no.env.out.backs, 0);

  const yes = mountPage({ api, confirm: true });
  yes.page.open(SIG);
  await until(() => yes.container.innerHTML.includes('data-cr="remove"'));
  await yes.page.remove();
  assert.deepEqual(yes.env.calls.filter(call => call.method === 'DELETE').map(call => call.url), [`${API}/${SIG}`]);
  assert.deepEqual(plain(yes.env.out.toasts), [['Crash removed.', 'ok']]);
  assert.equal(yes.env.out.backs, 1);

  const failing = mountPage({ api: routesFor(detailOf(), { [`DELETE ${API}/${SIG}`]: reply(500, {}) }), confirm: true, query: { '#cr-bar': {} } });
  failing.page.open(SIG);
  await until(() => failing.container.innerHTML.includes('data-cr="remove"'));
  await failing.page.remove();
  assert.equal(lastNote(failing.env).kind, 'error');
  assert.equal(failing.env.out.backs, 0, 'a crash that was not removed stays on screen');
});

test('the link field saves a link, shows the server words on a refusal, and Forget clears it', async () => {
  const holder = { innerHTML: '' };
  const row = {};
  const field = { value: '  12 ' };
  const query = { '#cr-link': field, '.cr-link-row': row, '[data-cr-issue]': holder };
  const sent = [];
  const api = routesFor(detailOf(), {
    [`PUT ${API}/${SIG}/issue`]: call => {
      sent.push(JSON.parse(call.body));
      return field.value.trim() === 'nope'
        ? reply(400, { error: "That is not an issue link. Paste the issue's address from GitHub, or its number." })
        : reply(200, { issue: issueLink(12) });
    },
    [`DELETE ${API}/${SIG}/issue`]: reply(200, { cleared: true }),
  });
  const { env, page } = await detailPage(detailOf(), { api, query });

  await page.saveLink();
  assert.deepEqual(sent, [{ link: '12' }]);
  assert.ok(holder.innerHTML.includes('#12 on GitHub') && holder.innerHTML.includes('data-cr="unlink"'));
  assert.ok(holder.innerHTML.includes('target="_blank"') && holder.innerHTML.includes('rel="noopener noreferrer"'));

  field.value = 'nope';
  await page.saveLink();
  assert.equal(lastNote(env).kind, 'error');
  assert.equal(lastNote(env).message, "That is not an issue link. Paste the issue's address from GitHub, or its number.");
  assert.equal(lastNote(env).anchor, row);

  field.value = '   ';
  const before = sent.length;
  await page.saveLink();
  assert.equal(sent.length, before, 'an empty field sends nothing');
  assert.equal(lastNote(env).message, 'Paste the issue’s address or its number first.');

  await page.unlink();
  assert.ok(holder.innerHTML.includes('Already on GitHub?') && holder.innerHTML.includes('id="cr-link"'));
});

test('a second view joins the row of views and takes over the page', async () => {
  const world = mountPage({ api: routes({ [`GET ${API}`]: reply(200, listOf([])) }) });
  assert.equal(world.env.viewsBar.hidden, true, 'one view needs no row');
  const events = [];
  world.page.registerView({ id: 'server', label: 'Server log', show: (box, context) => events.push(['show', box === world.container, context.barEnd]), hide: () => events.push(['hide']) });
  assert.equal(world.env.viewsBar.hidden, false);
  assert.ok(world.env.viewsBar.innerHTML.includes('Crashes') && world.env.viewsBar.innerHTML.includes('Server log'));
  assert.ok(world.env.viewsBar.innerHTML.includes('aria-selected="true"'));

  world.page.show('');
  await until(() => world.container.innerHTML.includes('No crashes yet'));
  world.env.viewsBar.handlers.click({ target: { closest: () => ({ getAttribute: () => 'server' }) } });
  assert.deepEqual(events, [['show', true, null]]);
  assert.equal(world.page.state().view, 'server');
  assert.equal(world.container.innerHTML, '');
  world.page.selectView('crashes');
  assert.deepEqual(events.at(-1), ['hide']);
  await until(() => world.container.innerHTML.includes('No crashes yet'));
  assert.equal(world.page.state().view, 'crashes');
});

test('every view button and log choice carries the check icon, and only the chosen one shows it', () => {
  const world = mountPage({ api: routes({ [`GET ${API}`]: reply(200, listOf([])) }) });
  world.page.registerView({ id: 'server', label: 'Server log', show() {}, hide() {} });
  const views = world.env.viewsBar.innerHTML.split('<button').slice(1);
  assert.equal(views.length, 2);
  for (const button of views) assert.ok(button.includes('href="#i-check"'), `the view button has the icon: ${button}`);

  const bar = makeEl();
  const log = C.serverLogView(makeEnv({ api: () => reply(200, { lines: [], available: true, paused: false }) }), bar);
  log.show({ innerHTML: '', querySelector: () => null });
  const choices = bar.innerHTML.split('<button').slice(1).filter(button => button.includes('cr-log-seg'));
  assert.equal(choices.length, 2);
  for (const button of choices) assert.ok(button.includes('href="#i-check"'), `the log choice has the icon: ${button}`);

  const adminCss = read('../admin.css');
  assert.ok(adminCss.includes('.page-views .btn:not(.on) .icon, .cr-views .btn:not(.on) .icon { visibility: hidden; }'));
  assert.ok(crashesCss.includes('.cr-log-segs .btn:not(.on) .icon { visibility: hidden; }'));
});

test('Download goes through the signed-in call and names the file from the response', async () => {
  const path = `${API}/${SIG}/reports/${REPORT_ID}`;
  const good = await detailPage(detailOf(), { api: routesFor(detailOf(), { [`GET ${path}`]: reply(200, {}, { blob: { size: 5 }, headers: { 'Content-Disposition': `attachment; filename="octo-crash-${SIG}-2026-12-03.txt"` } }) }) });
  await good.page.download();
  assert.equal(good.env.out.saved.length, 1);
  assert.equal(good.env.out.saved[0].name, `octo-crash-${SIG}-2026-12-03.txt`);
  assert.equal(good.env.out.saved[0].blob.size, 5);

  const hostile = await detailPage(detailOf(), { api: routesFor(detailOf(), { [`GET ${path}`]: reply(200, {}, { headers: { 'Content-Disposition': 'attachment; filename="../../evil.txt"' } }) }) });
  await hostile.page.download();
  assert.equal(hostile.env.out.saved[0].name, `octo-crash-${SIG}-2026-12-03.txt`);

  const missing = await detailPage(detailOf(), { api: routesFor(detailOf(), { [`GET ${path}`]: reply(404, { error: 'That report has no saved text.' }) }) });
  await missing.page.download();
  assert.equal(missing.env.out.saved.length, 0);
  assert.equal(lastNote(missing.env).message, 'That report has no saved text.');

  assert.equal(C.fileNameFrom(null, SIG, T0), `octo-crash-${SIG}-2026-12-03.txt`);
  assert.equal(C.fileNameFrom('attachment; filename="octo-crash-0000000000000000-2026-01-02.txt"', SIG, T0), 'octo-crash-0000000000000000-2026-01-02.txt');
  assert.equal(C.fileNameFrom('attachment; filename="a/b.txt"', SIG, T0), `octo-crash-${SIG}-2026-12-03.txt`);
});

test('clicks on a row or a button are routed by what they carry', async () => {
  const world = mountPage({ api: routesFor(detailOf(), { [`GET ${API}`]: reply(200, listOf([detailOf().group])) }) });
  world.page.show('');
  await until(() => world.container.innerHTML.includes('cr-row'));
  world.container.handlers.click({ target: { closest: () => null } });
  world.container.handlers.click({ target: {} });
  assert.deepEqual(world.env.out.pushes, []);
  world.container.handlers.click({ target: { closest: () => ({ getAttribute: name => (name === 'data-cr' ? 'open' : SIG) }) } });
  assert.deepEqual(world.env.out.pushes, [`#crashes/${SIG}`]);
  await until(() => world.container.innerHTML.includes('data-cr="report"'));
  world.container.handlers.click({ target: { closest: () => ({ getAttribute: () => 'back' }) } });
  assert.equal(world.env.out.backs, 1);
});

// ---- the parts of admin.js that carry the page -------------------------------------------------

function sliceBlock(source, header, closing) {
  const start = source.indexOf(header);
  assert.ok(start >= 0, `${header} is in admin.js`);
  const end = source.indexOf(closing, start);
  assert.ok(end > start, `${header} ends`);
  return source.slice(start, end + closing.length);
}

// `spots` maps a data-spot id to the pane that holds it, as index.html does.
function adminWorld({ hash = '', panes = {}, spots = {} } = {}) {
  const calls = { replace: [], show: [], route: [], spot: [] };
  const location = { hash };
  const history = { replaceState(state, title, url) { calls.replace.push(url); location.hash = url; } };
  const document = {
    querySelector: selector => {
      const spot = /^\[data-spot="([^"]+)"\]$/.exec(selector);
      if (spot) return Object.hasOwn(spots, spot[1]) ? { closest: () => ({ dataset: { pane: spots[spot[1]] } }) } : null;
      const match = /data-pane="([^"]+)"/.exec(selector);
      return match && Object.hasOwn(panes, match[1]) ? { classList: { contains: () => panes[match[1]] === 'active' } } : null;
    },
  };
  const context = {
    location, history, document, navItems: [], panes: [],
    window: { matchMedia: () => ({ matches: false }), scrollTo() {} },
    showCrashes: on => calls.show.push(on),
    routeCrashes: spot => { calls.route.push(spot); return true; },
    showSpot: spot => calls.spot.push(spot),
  };
  vm.createContext(context);
  vm.runInContext([
    sliceBlock(adminSource, 'const paneRoutes', '\n};\n'),
    sliceBlock(adminSource, 'function activateTab(', '\n}\n'),
    sliceBlock(adminSource, '// ── Tabs', '// ── end Tabs'),
  ].join('\n'), context);
  return { context, calls, location };
}

test('activateTab keeps #crashes/<sig> in the address and tells the page', () => {
  const kept = adminWorld({ hash: `#crashes/${SIG}` });
  kept.context.activateTab('crashes');
  assert.deepEqual(kept.calls.replace, []);
  assert.deepEqual(kept.calls.show, [true]);

  const plainHash = adminWorld({ hash: '#crashes' });
  plainHash.context.activateTab('crashes');
  assert.deepEqual(plainHash.calls.replace, []);

  const left = adminWorld({ hash: `#crashes/${SIG}` });
  left.context.activateTab('status');
  assert.deepEqual(left.calls.replace, ['#status']);
  assert.deepEqual(left.calls.show, [false]);

  const other = adminWorld({ hash: '#listening/x' });
  other.context.activateTab('listening');
  assert.deepEqual(other.calls.replace, ['#listening'], 'a pane without a route still drops its spot');

  const odd = adminWorld({ hash: '#__proto__/x' });
  odd.context.activateTab('__proto__');
  assert.deepEqual(odd.calls.replace, ['#__proto__']);
});

test('followHash sends an inactive Crashes pane through activateTab only', () => {
  const world = adminWorld({ hash: `#crashes/${SIG}`, panes: { crashes: 'idle' } });
  world.context.followHash();
  assert.deepEqual(world.calls.show, [true]);
  assert.deepEqual(world.calls.route, []);
  assert.deepEqual(world.calls.replace, []);
  assert.deepEqual(world.calls.spot, []);
});

test('followHash gives an active Crashes pane the spot and leaves the address alone', () => {
  const world = adminWorld({ hash: `#crashes/${SIG}`, panes: { crashes: 'active' } });
  world.context.followHash();
  assert.deepEqual(world.calls.route, [SIG]);
  assert.deepEqual(world.calls.replace, []);
  assert.deepEqual(world.calls.spot, []);
  assert.deepEqual(world.calls.show, []);

  const bare = adminWorld({ hash: '#crashes', panes: { crashes: 'active' } });
  bare.context.followHash();
  assert.equal(bare.calls.route.length, 1);
  assert.ok(!bare.calls.route[0]);
});

test('followHash sends a moved spot to the page it lives on now', () => {
  const world = adminWorld({ hash: '#status/public-address', panes: { status: 'active', subsonic: '' }, spots: { 'public-address': 'subsonic' } });
  world.context.followHash();
  assert.deepEqual(world.calls.replace, ['#subsonic']);
  assert.deepEqual(world.calls.spot, ['public-address']);
  assert.deepEqual(world.calls.route, []);

  const idle = adminWorld({ hash: '', panes: { status: 'active' } });
  idle.context.followHash();
  assert.deepEqual(idle.calls.replace, []);
});

function dialogWorld() {
  const elements = {};
  const doc = { activeElement: null, getElementById: id => elements[id] ?? null, querySelector: () => null };
  for (const id of ['ask-modal', 'ask-ok', 'ask-cancel', 'ask-input', 'ask-title', 'ask-desc', 'ask-fields', 'ask-label', 'ask-link']) {
    elements[id] = {
      id, hidden: false, textContent: '', value: '', placeholder: '', disabled: false, readOnly: false, href: '', listeners: {}, offsetParent: {},
      classList: { toggle() {} },
      addEventListener(type, fn) { this.listeners[type] = fn; },
      removeEventListener(type) { delete this.listeners[type]; },
      focus() { doc.activeElement = this; },
      select() {},
    };
  }
  elements['ask-modal'].querySelectorAll = () => [elements['ask-input'], elements['ask-cancel'], elements['ask-ok'], elements['ask-link']];
  const context = { document: doc, setTimeout: () => 0 };
  vm.createContext(context);
  vm.runInContext(sliceBlock(adminSource, 'function askDialog(', '\n}\n'), context);
  return { elements, doc, context };
}

test('the dialog link replaces OK with a real link, focuses it, and puts everything back on close', async () => {
  const world = dialogWorld();
  const ok = world.elements['ask-ok'];
  const link = world.elements['ask-link'];
  const address = `${ISSUES}new?title=a`;
  const answer = world.context.askDialog({ title: 'Report on GitHub', message: 'm', confirm: 'Open GitHub', cancel: 'Close', link: { href: address, label: 'Open GitHub' } });
  assert.equal(ok.hidden, true);
  assert.equal(link.hidden, false);
  assert.equal(link.href, address);
  assert.equal(link.textContent, 'Open GitHub');
  assert.equal(world.doc.activeElement, link);
  link.listeners.click();
  assert.equal(await answer, true);
  assert.equal(link.hidden, true);
  assert.equal(ok.hidden, false);
  assert.ok(!link.listeners.click, 'the click handler is removed');

  const refused = world.context.askDialog({ title: 't', message: 'm', link: { href: 'javascript:alert(1)', label: 'Go' } });
  assert.equal(ok.hidden, false, 'a link that is not https is not shown');
  assert.equal(link.hidden, true);
  assert.equal(world.doc.activeElement, ok);
  ok.listeners.click();
  assert.equal(await refused, true);

  const plainAsk = world.context.askDialog({ title: 't', message: 'm' });
  assert.equal(ok.hidden, false);
  assert.equal(link.hidden, true);
  world.elements['ask-cancel'].listeners.click();
  assert.equal(await plainAsk, false);
});
