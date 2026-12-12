// Octo's own library card: its drawing from a status answer, the report list, and the mounted
// card's refresh, busy poll, buttons and report toggle. Plain fakes stand in for the page and the
// server; timers are fired by hand and every wait is on work that has to happen.
//
//   node --test octo/wwwroot/admin/tests/own-library.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../own-library.js');
const css = read('../own-library.css');
const adminSource = read('../admin.js');
const indexHtml = read('../index.html');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const L = sandbox.window.OctoOwnLibrary;

async function until(condition, words = 'the awaited work') {
  for (let turn = 0; turn < 500; turn += 1) {
    if (condition()) return;
    await new Promise(resolve => setImmediate(resolve));
  }
  assert.fail(`${words} never happened`);
}

const upToDate = {
  enabled: true,
  root: '/music',
  card: {
    tone: 'ok',
    headline: 'Up to date',
    detail: 'Last checked 5 min ago.',
    progress: null,
    facts: [{ label: 'Songs', value: '1,234' }],
    lines: [{ tone: 'warn', text: '2 files could not be read.', report: 'unreadable' }],
    actions: [{ id: 'scan', label: 'Check now', kind: 'quiet', confirm: null, expect: null }],
    busy: false,
  },
};

const unproven = {
  enabled: true,
  root: '/music',
  card: {
    tone: 'warn',
    headline: 'The music folder looks different',
    detail: null,
    progress: null,
    facts: [],
    lines: [],
    actions: [
      { id: 'accept-preview', label: 'Check again', kind: 'quiet', confirm: null, expect: null },
      {
        id: 'accept-apply',
        label: 'Use this folder as the library',
        kind: 'danger',
        confirm: { title: 'Use this folder as the library?', body: 'Counts.', ok: 'Use this folder' },
        expect: { filesHere: 3, knownFound: 0, known: 2 },
      },
    ],
    busy: false,
  },
};

const indexing = {
  enabled: true,
  root: '/music',
  card: { ...upToDate.card, tone: 'pending', headline: 'Indexing your music for the first time', progress: { done: 0, total: null, words: '12 files found so far' }, actions: [], lines: [], busy: true },
};

test('off draws nothing, and a card escapes what it shows', () => {
  assert.equal(L.render({ enabled: false, card: upToDate.card }), '');
  assert.equal(L.render(null), '');
  const html = L.render({ ...upToDate, root: '/music/<b>' });
  assert.match(html, /status-card own-library-card ok/);
  assert.match(html, /Up to date/);
  assert.match(html, /Your music folder, \/music\/&lt;b&gt;/);
  assert.match(html, /data-report="unreadable"/);
  assert.match(html, /class="btn btn-sm btn-ghost" data-action-index="0">Check now/);
  assert.doesNotMatch(html, /<b>/);
});

test('progress shows a bar with a value when the total is known and an open bar before', () => {
  assert.match(L.render(indexing), /own-library-bar is-open/);
  assert.doesNotMatch(L.render(indexing), /aria-valuenow/);
  const reading = { ...indexing, card: { ...indexing.card, progress: { done: 1, total: 4, words: '1 of 4 files read' } } };
  assert.match(L.render(reading), /aria-valuenow="25"/);
  assert.match(L.render(reading), /width:25%/);
});

test('a danger action takes the danger tint and an unknown tone falls back to pending', () => {
  assert.match(L.render(unproven), /btn-ghost btn-danger" data-action-index="1">Use this folder as the library/);
  assert.match(L.render({ ...upToDate, card: { ...upToDate.card, tone: 'purple' } }), /own-library-card pending/);
});

test('reports list files with their reason, the rest as a count, and held as one line', () => {
  const unreadable = L.reportHtml('unreadable', [{ body: { count: 3, files: [{ path: 'A/<x>.flac', error: 'bad' }] } }]);
  assert.match(unreadable, /A\/&lt;x&gt;\.flac/);
  assert.match(unreadable, /And 2 more\./);
  const cut = L.reportHtml('raw-cut', [{ body: { count: 1, files: ['B/long.flac'] } }]);
  assert.match(cut, /B\/long\.flac/);
  assert.doesNotMatch(cut, /more/);
  assert.match(L.reportHtml('held', [{ body: { held: 1 } }]), /1 song looks gone/);
  assert.match(L.reportHtml('held', []), /Nothing to show yet/);
});

function fakeHolder() {
  const panel = { hidden: true, innerHTML: '', dataset: {} };
  const holder = {
    hidden: true,
    innerHTML: '',
    handler: null,
    addEventListener(kind, handler) {
      assert.equal(kind, 'click');
      this.handler = handler;
    },
    querySelector(selector) {
      return selector === '.own-library-report' ? panel : null;
    },
    contains: () => true,
  };
  return { holder, panel };
}

function button(dataset) {
  return {
    dataset,
    disabled: false,
    attributes: {},
    setAttribute(name, value) {
      this.attributes[name] = value;
    },
  };
}

function click(holder, target) {
  holder.handler({ target: { closest: () => target } });
}

function deps(answers) {
  const calls = [];
  const timers = [];
  const notes = [];
  const confirms = [];
  return {
    calls,
    timers,
    notes,
    confirms,
    answerConfirm: true,
    api: async (url, options = {}) => {
      calls.push({ url, method: options.method || 'GET', body: options.body ? JSON.parse(options.body) : undefined });
      const next = answers.shift() ?? { status: upToDate };
      return { ok: (next.code ?? 200) < 400, status: next.code ?? 200, json: async () => next.status ?? next.body };
    },
    askConfirm: async function (title, body, ok, danger) {
      confirms.push({ title, ok, danger });
      return this.answerConfirm;
    },
    note: (anchor, words, kind) => notes.push({ words, kind }),
    setTimeout: (fn, ms) => {
      timers.push({ fn, ms, cleared: false });
      return timers.length - 1;
    },
    clearTimeout: id => {
      if (timers[id]) timers[id].cleared = true;
    },
  };
}

test('a busy card asks again every 2 s and stops once it settles', async () => {
  const { holder } = fakeHolder();
  const d = deps([{ status: indexing }, { status: upToDate }]);
  const card = L.mount(holder, d);
  await card.refresh();
  assert.equal(holder.hidden, false);
  assert.match(holder.innerHTML, /Indexing your music/);
  assert.equal(d.timers.length, 1);
  assert.equal(d.timers[0].ms, L.BUSY_MS);
  await d.timers[0].fn();
  assert.match(holder.innerHTML, /Up to date/);
  assert.equal(d.timers.length, 1, 'a settled card schedules nothing');
  card.stop();
});

test('off hides the holder', async () => {
  const { holder } = fakeHolder();
  const card = L.mount(holder, deps([{ status: { enabled: false } }]));
  await card.refresh();
  assert.equal(holder.hidden, true);
  assert.equal(holder.innerHTML, '');
});

test('a failed status keeps the last card', async () => {
  const { holder } = fakeHolder();
  const d = deps([{ status: upToDate }, { code: 503, body: { error: 'x' } }]);
  const card = L.mount(holder, d);
  await card.refresh();
  await card.refresh();
  assert.match(holder.innerHTML, /Up to date/);
});

test('Check now posts a scan and draws the answer after it', async () => {
  const { holder } = fakeHolder();
  const d = deps([{ status: upToDate }, { body: { asked: true } }, { status: indexing }]);
  const card = L.mount(holder, d);
  await card.refresh();
  click(holder, button({ actionIndex: '0' }));
  await until(() => d.calls.length === 3, 'the scan and the refresh after it');
  assert.deepEqual(d.calls[1], { url: '/api/admin/own-library/scan', method: 'POST', body: { full: false } });
  await until(() => /Indexing/.test(holder.innerHTML), 'the new card');
  card.stop();
});

test('the apply asks first, sends the counts it showed, and a refusal shows its words', async () => {
  const { holder } = fakeHolder();
  const refused = { code: 409, body: { error: 'The music folder is already the library; there is nothing to accept.' } };
  const d = deps([{ status: unproven }, refused, { status: unproven }]);
  const card = L.mount(holder, d);
  await card.refresh();

  d.answerConfirm = false;
  click(holder, button({ actionIndex: '1' }));
  await until(() => d.confirms.length === 1, 'the confirm');
  assert.equal(d.calls.length, 1, 'a declined confirm sends nothing');
  assert.deepEqual(d.confirms[0], { title: 'Use this folder as the library?', ok: 'Use this folder', danger: true });

  d.answerConfirm = true;
  click(holder, button({ actionIndex: '1' }));
  await until(() => d.calls.length === 3, 'the apply and the refresh after it');
  assert.deepEqual(d.calls[1].body, { mode: 'apply', expect: { filesHere: 3, knownFound: 0, known: 2 } });
  assert.deepEqual(d.notes, [{ words: 'The music folder is already the library; there is nothing to accept.', kind: 'error' }]);
});

test('Show files opens the newest report and a second click closes it', async () => {
  const { holder, panel } = fakeHolder();
  const report = { body: { reports: [{ kind: 'unreadable', body: { count: 1, files: [{ path: 'A/bad.flac', error: 'bad' }] } }] } };
  const d = deps([{ status: upToDate }, report]);
  const card = L.mount(holder, d);
  await card.refresh();
  const show = button({ report: 'unreadable' });
  click(holder, show);
  await until(() => !panel.hidden, 'the report');
  assert.equal(d.calls[1].url, '/api/admin/own-library/report?kind=unreadable&limit=1');
  assert.match(panel.innerHTML, /A\/bad\.flac/);
  assert.equal(show.attributes['aria-expanded'], 'true');
  click(holder, show);
  assert.equal(panel.hidden, true);
  assert.equal(show.attributes['aria-expanded'], 'false');
  assert.equal(d.calls.length, 2, 'closing asks nothing');
});

test('the page wires the card: its holder, files, refresh and settings form', () => {
  assert.match(indexHtml, /<div class="own-library-holder" id="own-library-card" data-spot="own-library" hidden><\/div>/);
  assert.match(indexHtml, /href="\/admin\/own-library\.css"/);
  assert.match(indexHtml, /src="\/admin\/own-library\.js"/);
  assert.match(indexHtml, /data-section="own-library"/);
  assert.match(indexHtml, /name="OwnLibrary\.Enabled"/);
  assert.match(adminSource, /ownLibraryCard\(\)\?\.refresh\(\)/);
  assert.match(adminSource, /window\.OctoOwnLibrary\.mount/);
});

test('the waiting panel renders targets, closed clocks, hold lines, and origin chips escaped', () => {
  const waitingStatus = {
    enabled: true,
    root: '/music',
    card: {
      ...upToDate.card,
      busy: true,
      waiting: {
        total: 5,
        summary: '5 items waiting',
        targets: [
          {
            id: 'music',
            label: 'Music folder',
            count: 4,
            state: 'warn',
            closedFor: 'Unavailable for 12 min',
            line: 'Music folder <stopped> answering.',
          },
          {
            id: 'pool',
            label: 'Members folder',
            count: 1,
            state: 'warn',
            closedFor: 'Unavailable for 2 min',
            line: null,
          },
        ],
        origins: [
          { id: 'heart', label: 'hearts', count: 3 },
          { id: 'member-link', label: 'member link', count: 1 },
        ],
      },
    },
  };
  const html = L.render(waitingStatus);
  assert.match(html, /class="own-library-waiting"/);
  assert.match(html, /5 items waiting/);
  assert.match(html, /data-target="music"/);
  assert.match(html, /4 waiting/);
  assert.match(html, /Unavailable for 12 min/);
  assert.match(html, /Music folder &lt;stopped&gt; answering\./);
  assert.doesNotMatch(html, /<stopped>/);
  assert.match(html, /data-origin="heart"[^>]*><span class="own-library-chip-n">3<\/span> hearts/);
  assert.match(html, /data-origin="member-link"[^>]*><span class="own-library-chip-n">1<\/span> member link/);
});

test('showWhenOff renders waiting work even while own library is off', () => {
  const poolOnly = {
    enabled: false,
    root: null,
    card: {
      tone: 'warn',
      headline: 'Waiting for the members folder',
      detail: 'Octo keeps waiting work queued and finishes it automatically once the folder answers.',
      progress: null,
      facts: [],
      waiting: {
        total: 2,
        summary: '2 items waiting',
        targets: [{ id: 'pool', label: 'Members folder', count: 2, state: 'warn', closedFor: 'Unavailable for 5 min', line: null }],
        origins: [{ id: 'request', label: 'family requests', count: 2 }],
      },
      lines: [],
      actions: [],
      busy: true,
      showWhenOff: true,
    },
  };
  const html = L.render(poolOnly);
  assert.match(html, /<span class="status-card-title">Waiting work<\/span>/);
  assert.match(html, /Waiting for the members folder/);
  assert.match(html, /<div class="status-card-foot">Members folder<\/div>/);
});

test('admin.js handles trickle waitingForMusicFolder and activity waiting state', () => {
  const adminCss = read('../admin.css');
  assert.ok(adminSource.includes("waitingForMusicFolder: 'Waiting for the music folder'"));
  assert.ok(adminSource.includes("if (t.state === 'waitingForMusicFolder') parts.push('The music folder is not available right now; it goes on once it answers.');"));
  assert.match(adminSource, /function activityIsActive\(state\)/);
  assert.match(adminSource, /state === 'running' \|\| state === 'waiting'/);
  assert.match(adminSource, /status:\s*\(\)\s*=>\s*typeof ownLibraryCard === 'function'/);
  assert.match(adminSource, /if \(item\.kind === 'gate'\) return icon\('i-hard-drives'\);/);
  assert.match(adminCss, /\.act\[data-state="waiting"\]/);
});

test('the styles use the dashboard tokens and no fixed colors', () => {
  assert.doesNotMatch(css, /#[0-9a-fA-F]{3,8}\b/);
  for (const token of ['--inset', '--hairline', '--bad', '--warn', '--warn-line', '--nest']) {
    assert.ok(css.includes(`var(${token})`), token);
  }
  assert.match(css, /prefers-reduced-motion/);
});

test('action button 409 error survives refresh and background polls until dismissed or retried', async () => {
  const { holder } = fakeHolder();
  const conflict = { code: 409, body: { error: 'A check is already running.' } };
  const d = deps([
    { status: upToDate },
    conflict,
    { status: upToDate },
    { status: upToDate },
    { body: { asked: true } },
    { status: indexing },
  ]);
  const card = L.mount(holder, d);
  await card.refresh();

  click(holder, button({ actionIndex: '0' }));
  await until(() => d.calls.length === 3, 'scan conflict and refresh');
  assert.match(holder.innerHTML, /own-library-action-error/);
  assert.match(holder.innerHTML, /A check is already running\./);

  // Even a subsequent background refresh keeps the unresolved action error visible.
  await card.refresh();
  assert.match(holder.innerHTML, /A check is already running\./);

  // Clicking dismiss clears the error note cleanly.
  click(holder, button({ dismissError: '1' }));
  assert.doesNotMatch(holder.innerHTML, /A check is already running\./);

  // A subsequent successful action stays clear.
  click(holder, button({ actionIndex: '0' }));
  await until(() => d.calls.length === 6, 'successful scan and refresh');
  assert.doesNotMatch(holder.innerHTML, /own-library-action-error/);
  card.stop();
});

test('open Show files drawer survives 2 s busy poll ticks', async () => {
  const { holder, panel } = fakeHolder();
  const busyWithUnreadable = {
    enabled: true,
    root: '/music',
    card: {
      ...upToDate.card,
      busy: true,
      lines: [{ tone: 'warn', text: '2 files could not be read.', report: 'unreadable' }],
    },
  };
  const report = {
    body: {
      reports: [{ kind: 'unreadable', body: { count: 2, files: [{ path: 'A/bad.flac', error: 'truncated' }] } }],
    },
  };
  const d = deps([
    { status: busyWithUnreadable },
    report,
    { status: busyWithUnreadable },
  ]);
  const card = L.mount(holder, d);
  await card.refresh();
  const show = button({ report: 'unreadable' });
  click(holder, show);
  await until(() => !panel.hidden, 'report opens');
  assert.match(panel.innerHTML, /A\/bad\.flac/);
  assert.match(holder.innerHTML, /aria-expanded="true"/);

  // Fire the 2 s BUSY_MS poll timer: the open report must stay open and populated.
  assert.ok(d.timers.length >= 1);
  const lastTimer = d.timers[d.timers.length - 1];
  await lastTimer.fn();
  assert.equal(panel.hidden, false);
  assert.match(panel.innerHTML, /A\/bad\.flac/);
  assert.match(holder.innerHTML, /data-kind="unreadable"/);
  assert.match(holder.innerHTML, /aria-expanded="true"/);
  card.stop();
});

test('Show waiting items toggle expands details and survives busy polls', async () => {
  const { holder } = fakeHolder();
  const waitingStatus = {
    enabled: true,
    root: '/music',
    card: {
      ...upToDate.card,
      busy: true,
      waiting: {
        total: 3,
        summary: '3 items waiting',
        targets: [
          { id: 'music', label: 'Music folder', count: 3, state: 'warn', closedFor: 'Unavailable for 4 min', line: 'Music folder stopped answering.' },
        ],
        origins: [{ id: 'heart', label: 'hearts', count: 3 }],
      },
    },
  };
  const d = deps([{ status: waitingStatus }, { status: waitingStatus }]);
  const card = L.mount(holder, d);
  await card.refresh();
  assert.match(holder.innerHTML, /Show waiting items/);
  assert.match(holder.innerHTML, /class="own-library-waiting-details" hidden/);

  click(holder, button({ waitingToggle: '1' }));
  assert.match(holder.innerHTML, /Hide waiting items/);
  assert.doesNotMatch(holder.innerHTML, /class="own-library-waiting-details" hidden/);
  assert.match(holder.innerHTML, /Octo retries automatically as soon as each folder answers\./);

  // Fire busy poll: waiting details stay open.
  const lastTimer = d.timers[d.timers.length - 1];
  await lastTimer.fn();
  assert.match(holder.innerHTML, /Hide waiting items/);
  assert.doesNotMatch(holder.innerHTML, /class="own-library-waiting-details" hidden/);
  card.stop();
});

test('held report renders actual sample file paths and remaining count', () => {
  const html = L.reportHtml('held', [{
    body: {
      held: 4,
      files: ['Artist/Album/01.flac', 'Artist/Album/02.flac'],
    },
  }]);
  assert.match(html, /own-library-report-list/);
  assert.match(html, /Artist\/Album\/01\.flac/);
  assert.match(html, /Artist\/Album\/02\.flac/);
  assert.match(html, /And 2 more\./);
});

test('single-user music outage when off renders Music folder footer, never Members folder', () => {
  const musicOff = {
    enabled: false,
    root: null,
    card: {
      tone: 'warn',
      headline: 'Waiting for the music folder',
      detail: 'Octo keeps waiting work queued and finishes it automatically once the folder answers.',
      progress: null,
      facts: [],
      waiting: {
        total: 1,
        summary: '1 item waiting',
        targets: [{ id: 'music', label: 'Music folder', count: 1, state: 'warn', closedFor: 'Unavailable for 1 min', line: null }],
        origins: [{ id: 'heart', label: 'heart', count: 1 }],
      },
      lines: [],
      actions: [],
      busy: true,
      showWhenOff: true,
    },
  };
  const html = L.render(musicOff);
  assert.match(html, /<div class="status-card-foot">Music folder<\/div>/);
  assert.doesNotMatch(html, /<div class="status-card-foot">Members folder<\/div>/);

  const serverFoot = L.render({ ...musicOff, card: { ...musicOff.card, foot: 'Config folder' } });
  assert.match(serverFoot, /<div class="status-card-foot">Config folder<\/div>/);
});

test('retry action button posts to /api/admin/own-library/retry', async () => {
  const { holder } = fakeHolder();
  const openErrorStatus = {
    enabled: true,
    root: null,
    card: {
      tone: 'bad',
      headline: 'The library database could not be opened',
      detail: 'Disk full. Octo tries again every few seconds.',
      progress: null,
      facts: [],
      lines: [],
      actions: [{ id: 'retry', label: 'Try again', kind: 'quiet', confirm: null, expect: null }],
      busy: true,
    },
  };
  const d = deps([{ status: openErrorStatus }, { body: { retried: true } }, { status: upToDate }]);
  const card = L.mount(holder, d);
  await card.refresh();
  click(holder, button({ actionIndex: '0' }));
  await until(() => d.calls.length === 3, 'retry post and refresh');
  assert.deepEqual(d.calls[1], { url: '/api/admin/own-library/retry', method: 'POST', body: {} });
  card.stop();
});

test('needsAttention flags warn/bad Own Library and Waiting Work cards and notifies onStatus', async () => {
  assert.equal(L.needsAttention(upToDate), false);
  assert.equal(L.needsAttention({ enabled: false, card: { ...upToDate.card, tone: 'bad', showWhenOff: false } }), false);
  assert.equal(L.needsAttention(unproven), true);
  assert.equal(L.needsAttention({
    enabled: false,
    card: { tone: 'warn', headline: 'Waiting for the music folder', showWhenOff: true, lines: [], actions: [], facts: [], busy: true },
  }), true);

  const seen = [];
  const { holder } = fakeHolder();
  const d = { ...deps([{ status: unproven }]), onStatus: s => seen.push(s) };
  const card = L.mount(holder, d);
  await card.refresh();
  assert.equal(seen.length, 1);
  assert.equal(L.needsAttention(seen[0]), true);
  card.stop();
});

test('settings UI disables Watch in Navidrome mode, explains QuickScanMinutes=0, and wires sidebar badge', () => {
  assert.match(indexHtml, /Check folder every <span class="set-opt">minutes<\/span>/);
  assert.match(indexHtml, /id="own-library-quick-zero-note"/);
  assert.match(indexHtml, /id="f-own-library-watch"[^>]*disabled/);
  assert.match(indexHtml, /Available once Octo serves your library directly\./);
  assert.match(adminSource, /function syncOwnLibrarySettings\(\)/);
  assert.match(adminSource, /function updateStatusBadge\(data, ownStatus\)/);
  assert.match(adminSource, /OctoOwnLibrary\?\.needsAttention\?\.\(ownStatus\)/);
});
