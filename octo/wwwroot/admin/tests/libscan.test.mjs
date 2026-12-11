// The Library scan page: every stage's words drawn from a status answer, and the mounted page
// following a whole switch to Octo (restart, down, back, finding, reading, tidying, ready), a
// reload in the middle of one, a restart that comes back still on Navidrome, and its polling.
//
//   node --test octo/wwwroot/admin/tests/libscan.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { after, test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../libscan.js');
const css = read('../libscan.css');
const adminSource = read('../admin.js');
const indexHtml = read('../index.html');

const sandbox = { window: {}, setTimeout, clearTimeout };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const S = sandbox.window.OctoLibScan;

async function until(condition, words = 'the awaited work') {
  for (let turn = 0; turn < 2000; turn += 1) {
    if (condition()) return;
    await new Promise(resolve => setTimeout(resolve, 1));
  }
  assert.fail(`${words} never happened`);
}

function octoStatus(library) {
  return { startupMode: 'octo', serverMode: 'Octo', playerUrl: 'http://octo.lan/player/', library };
}

function makeStorage(initial = {}) {
  const data = new Map(Object.entries(initial));
  return {
    data,
    getItem: key => (data.has(key) ? data.get(key) : null),
    setItem: (key, value) => data.set(key, String(value)),
    removeItem: key => data.delete(key),
  };
}

function makePage() {
  const listeners = [];
  const bodyClasses = new Set();
  const lsBody = { innerHTML: '' };
  const pane = { addEventListener: (ev, fn) => listeners.push(fn) };
  return {
    lsBody,
    bodyClasses,
    click: target => listeners.forEach(fn => fn({ target })),
    document: {
      body: { classList: { add: c => bodyClasses.add(c), remove: c => bodyClasses.delete(c) } },
      querySelector: sel => (sel === 'section[data-pane="libscan"]' ? pane : null),
      getElementById: id => (id === 'ls-body' ? lsBody : null),
    },
  };
}

const mounted = [];
after(() => mounted.forEach(entry => entry.stop()));

function mountWith({ statuses, storage = makeStorage(), stepMs = 4000, extra = {}, lightMissing = false }) {
  const page = makePage();
  let clock = 1_000_000;
  const calls = [];
  const seenStages = [];
  const opened = [];
  const queue = [...statuses];
  let ctrl = null;
  const answerNext = async () => {
    const stage = ctrl?.getView()?.stage;
    if (stage) seenStages.push(stage);
    clock += stepMs;
    const next = queue.length > 1 ? queue.shift() : queue[0];
    if (next === 'down') throw new Error('ECONNREFUSED');
    return { ok: true, status: 200, json: async () => structuredClone(next) };
  };
  const api = async (url, init = {}) => {
    calls.push(`${init.method || 'GET'} ${url}`);
    if (url === '/api/admin/restart') return { ok: true, json: async () => ({}) };
    if (url === '/api/admin/library-scan') {
      if (lightMissing) return { ok: false, status: 404, json: async () => ({}) };
      return answerNext();
    }
    if (url === '/api/admin/status') {
      if (lightMissing) return answerNext();
      const current = queue[0];
      if (current === 'down') throw new Error('ECONNREFUSED');
      return { ok: true, status: 200, json: async () => ({ ...structuredClone(current), services: {} }) };
    }
    throw new Error(`unexpected ${url}`);
  };
  ctrl = S.mount({
    document: page.document,
    api,
    storage,
    now: () => clock,
    pollMs: 1,
    openTab: name => {
      opened.push(name);
      if (name === 'libscan') ctrl.shown();
    },
    ...extra,
  });
  mounted.push({
    stop: () => {
      queue.splice(0, queue.length, octoStatus({ scanning: false, songs: 1 }));
      ctrl.hidden();
    },
  });
  return { ctrl, page, calls, seenStages, opened, storage, queue };
}

test('a whole switch: restart, down, back in Octo, find, read with pace, tidy, ready, then the flag is gone', async () => {
  const modeEvents = [];
  const readyEvents = [];
  const progress = [];
  const snapshots = [];
  const statuses = [
    { startupMode: 'navidrome', serverMode: 'Octo' },
    'down',
    octoStatus({ scanning: true, scanPhase: 'listing', scanKind: 'whole', scanListed: 640, songs: 0, albums: 0, artists: 0 }),
    octoStatus({ scanning: true, scanPhase: 'reading', scanKind: 'whole', scanListed: 1000, scanRead: 100, scanTotal: 1000, scanElapsedMs: 42_000, songs: 100, albums: 9, artists: 6 }),
    octoStatus({ scanning: true, scanPhase: 'reading', scanKind: 'whole', scanListed: 1000, scanRead: 600, scanTotal: 1000, scanElapsedMs: 46_000, songs: 600, albums: 51, artists: 40 }),
    octoStatus({ scanning: true, scanPhase: 'reconciling', scanKind: 'whole', scanListed: 1000, scanRead: 1000, scanTotal: 1000, songs: 1000, albums: 84, artists: 67 }),
    octoStatus({ scanning: false, songs: 1000, albums: 84, artists: 67 }),
  ];
  const run = mountWith({
    statuses,
    extra: {
      onModeActive: status => modeEvents.push(status.startupMode),
      onProgress: status => progress.push(status.library?.scanRead ?? null),
      onReady: status => readyEvents.push(status.library.songs),
    },
  });
  const original = run.ctrl.getView;
  run.ctrl.getView = () => {
    const view = original();
    if (view) snapshots.push(view);
    return view;
  };

  await run.ctrl.beginSwitch({ fromMigration: true });
  assert.deepEqual(run.opened, ['libscan']);
  assert.ok(run.page.bodyClasses.has('ls-focused'), 'the page takes the whole window');
  assert.ok(run.storage.getItem(S.SWITCH_KEY), 'a reload mid-switch can find its way back');
  await until(() => run.ctrl.getView()?.stage === 'ready', 'ready');

  assert.equal(run.calls.filter(c => c === 'POST /api/admin/restart').length, 1);
  assert.deepEqual(modeEvents, ['octo'], 'Octo mode is adopted once');
  assert.deepEqual(readyEvents, [1000]);
  assert.ok(progress.length > 0, 'the rest of the dashboard hears the full status');
  assert.ok(run.calls.includes('GET /api/admin/library-scan'), 'it follows the scan on the light endpoint');
  const lightCalls = run.calls.filter(c => c === 'GET /api/admin/library-scan').length;
  const fullCalls = run.calls.filter(c => c === 'GET /api/admin/status').length;
  assert.ok(fullCalls < lightCalls, `the full status is asked less often (${fullCalls} vs ${lightCalls})`);
  assert.equal(run.storage.getItem(S.SWITCH_KEY), null);

  for (const stage of ['restarting', 'scanning']) assert.ok(run.seenStages.includes(stage), `saw ${stage}`);

  const listing = snapshots.find(v => v.stage === 'scanning' && v.title === 'Finding your music');
  assert.ok(listing, 'a finding stage was drawn');
  assert.equal(listing.meter.value, '640');
  assert.equal(listing.meter.unit, 'files found');
  assert.equal(listing.steps.find(s => s.id === 'restart').state, 'done');
  assert.equal(listing.steps.find(s => s.id === 'find').state, 'active');

  const reading = snapshots.find(v => v.title === 'Indexing your music' && v.meter?.value === '600');
  assert.ok(reading, 'a reading stage at 600 was drawn');
  assert.equal(reading.meter.of, '1,000');
  assert.equal(reading.meter.percent, 60);
  assert.equal(reading.eyebrow, 'Step 3 of 4');
  assert.equal(reading.pace, 'Less than a minute left · 125 songs a second · 0:46 so far');
  assert.equal(reading.early.label, 'Start listening now: 600 songs are ready');
  assert.equal(reading.actions.length, 0, 'no button competes with the indexing');

  const ready = run.ctrl.getView();
  assert.equal(ready.title, 'Your library is ready');
  assert.equal(ready.eyebrow, 'All done');
  assert.match(ready.lead, /^1,000 songs, 84 albums and 67 artists are in Octo\. Your playlists, stars and listening history came across too\.$/);
  assert.equal(ready.steps.map(s => s.state).join(' '), 'done done done done');
  assert.equal(ready.actions[0].href, 'http://octo.lan/player/');
  assert.equal(ready.actions[0].kind, 'primary');
  assert.match(run.page.lsBody.innerHTML, /data-ls-action="player"/);
  run.ctrl.hidden();
});

test('a dashboard listener that throws never stops the page', async () => {
  const run = mountWith({
    statuses: [
      octoStatus({ scanning: true, scanPhase: 'reading', scanRead: 1, scanTotal: 4, songs: 1 }),
      octoStatus({ scanning: false, songs: 4, albums: 1, artists: 1 }),
    ],
    extra: {
      onProgress: () => { throw new Error('a card broke'); },
      onReady: () => { throw new Error('so did this'); },
    },
  });
  run.ctrl.shown();
  await until(() => run.ctrl.getView()?.stage === 'ready', 'ready despite throwing listeners');
  assert.equal(run.ctrl.getView().title, 'Your library is ready');
  run.ctrl.hidden();
});

test('a reload in the middle of a switch comes back to the page and finishes it', async () => {
  const storage = makeStorage({ [S.SWITCH_KEY]: JSON.stringify({ at: 1_000_000 - 5000, fromMigration: false }) });
  const run = mountWith({ statuses: [octoStatus({ scanning: false, songs: 12, albums: 2, artists: 1 })], storage });
  assert.equal(run.ctrl.resume(), true);
  assert.deepEqual(run.opened, ['libscan']);
  await until(() => run.ctrl.getView()?.stage === 'ready', 'ready');
  assert.ok(run.seenStages.includes('starting'), 'a just-restarted Octo gets a moment to start its scan');
  assert.equal(run.ctrl.getView().steps.length, 4);
  assert.doesNotMatch(run.ctrl.getView().lead, /came across/);
  assert.equal(storage.getItem(S.SWITCH_KEY), null);
  assert.equal(run.calls.filter(c => c.startsWith('POST')).length, 0, 'a resume never restarts Octo again');
  run.ctrl.hidden();
});

test('an old flag is dropped and nothing opens', () => {
  const storage = makeStorage({ [S.SWITCH_KEY]: JSON.stringify({ at: 1, fromMigration: true }) });
  const run = mountWith({ statuses: [octoStatus({ scanning: false, songs: 1 })], storage });
  assert.equal(run.ctrl.resume(), false);
  assert.deepEqual(run.opened, []);
  assert.equal(storage.getItem(S.SWITCH_KEY), null);
});

test('a restart that comes back still on Navidrome says so and stops', async () => {
  const run = mountWith({ statuses: ['down', { startupMode: 'navidrome', serverMode: 'Navidrome' }] });
  await run.ctrl.beginSwitch();
  await until(() => run.ctrl.getView()?.stage === 'wrong-mode', 'wrong-mode');
  const view = run.ctrl.getView();
  assert.equal(view.tone, 'warn');
  assert.equal(view.title, 'Octo restarted, but it is still using Navidrome');
  assert.equal(view.actions[0].id, 'music-server');
  assert.equal(run.storage.getItem(S.SWITCH_KEY), null);
  const count = run.calls.length;
  await new Promise(resolve => setTimeout(resolve, 30));
  assert.equal(run.calls.length, count, 'no more polling after a dead end');
  run.page.click({ closest: sel => (sel === '[data-ls-action]' ? { getAttribute: () => 'music-server' } : null) });
  assert.deepEqual(run.opened.slice(-1), ['subsonic']);
});

test('a restart that never answers times out, and Check again starts looking again without a second restart', async () => {
  const run = mountWith({ statuses: ['down'], stepMs: 30_000 });
  await run.ctrl.beginSwitch();
  await until(() => run.ctrl.getView()?.stage === 'timeout', 'timeout');
  assert.equal(run.ctrl.getView().actions[0].id, 'retry');
  run.queue.splice(0, run.queue.length, octoStatus({ scanning: false, songs: 3 }));
  run.page.click({ closest: sel => (sel === '[data-ls-action]' ? { getAttribute: () => 'retry' } : null) });
  await until(() => run.ctrl.getView()?.stage === 'ready', 'ready after retry');
  assert.equal(run.calls.filter(c => c === 'POST /api/admin/restart').length, 1);
  run.ctrl.hidden();
});

test('opened on its own, the page polls only while shown', async () => {
  const run = mountWith({ statuses: [octoStatus({ scanning: true, scanPhase: 'reading', scanKind: 'watcher', scanRead: 2, scanTotal: 10, songs: 500 })] });
  run.ctrl.shown();
  await until(() => run.ctrl.getView()?.stage === 'scanning', 'scanning');
  const view = run.ctrl.getView();
  assert.equal(view.title, 'Updating your library');
  assert.equal(view.steps.length, 3, 'no restart step when nothing restarted');
  assert.equal(view.pace, 'Working out the time left');
  run.ctrl.hidden();
  assert.ok(!run.page.bodyClasses.has('ls-focused'));
  const count = run.calls.length;
  await new Promise(resolve => setTimeout(resolve, 30));
  assert.ok(run.calls.length <= count + 1, 'polling stops once the page is left');
});

test('every stage has words that say what is happening and what to do', () => {
  const off = S.buildView({ stage: 'off', lib: S.readLibrary({ startupMode: 'navidrome' }) });
  assert.equal(off.title, 'Octo is not running its own library');
  assert.equal(off.actions[0].id, 'move');
  assert.equal(off.counts, null);

  const restarting = S.buildView({ stage: 'restarting', switching: true });
  assert.equal(restarting.eyebrow, 'Step 1 of 4');
  assert.equal(restarting.meter.indeterminate, true);
  assert.match(restarting.lead, /5 to 10 seconds/);

  const empty = S.buildView({ stage: 'ready', lib: S.readLibrary(octoStatus({ scanning: false, songs: 0 })) });
  assert.equal(empty.title, 'Octo found no music yet');
  assert.equal(empty.actions[0].id, 'library');

  const tidy = S.buildView({ stage: 'scanning', lib: S.readLibrary(octoStatus({ scanning: true, scanPhase: 'reconciling', scanTotal: 1, songs: 1 })) });
  assert.equal(tidy.title, 'Almost done');
  assert.equal(tidy.meter.unit, 'songs read');
  assert.equal(tidy.early.label, 'Start listening now: 1 song is ready');

  const one = S.buildView({ stage: 'ready', lib: S.readLibrary(octoStatus({ scanning: false, songs: 1, albums: 1, artists: 1 })) });
  assert.equal(one.lead, '1 song, 1 album and 1 artist are in Octo.');
});

test('a server without the light endpoint is followed on the full status', async () => {
  const run = mountWith({
    lightMissing: true,
    statuses: [octoStatus({ scanning: true, scanPhase: 'reading', scanRead: 2, scanTotal: 4, songs: 2 }), octoStatus({ scanning: false, songs: 4, albums: 1, artists: 1 })],
  });
  run.ctrl.shown();
  await until(() => run.ctrl.getView()?.stage === 'ready', 'ready on the full status');
  assert.ok(run.calls.includes('GET /api/admin/library-scan'));
  assert.ok(run.calls.includes('GET /api/admin/status'));
  run.ctrl.hidden();
});

test('the speed is steadied: a sudden burst moves it a fifth of the way, not all of it', () => {
  assert.equal(S.easeRate(null, 50), 50);
  assert.equal(S.easeRate(50, 150), 70);
  assert.equal(S.easeRate(70, null), 70, 'a window with no answer keeps the speed shown');
  const steady = [0, 500, 1000, 1500, 2000, 2500, 3000, 3500].map((at, i) => ({ at, read: i * 25 + (i % 2 ? 6 : -6) }));
  const rate = S.songsPerSecond(steady);
  assert.ok(rate > 45 && rate < 55, `a fit through jittery counts stays near 50 a second, got ${rate}`);
});

test('only a change of layout redraws the page; new numbers are patched in place', () => {
  const at = read => S.buildView({ stage: 'scanning', lib: S.readLibrary(octoStatus({ scanning: true, scanPhase: 'reading', scanRead: read, scanTotal: 2827, scanElapsedMs: read * 20, songs: read, albums: 3, artists: 2 })), rate: 50 });
  assert.equal(S.layoutKey(at(100)), S.layoutKey(at(1400)), 'counts, percent and pace never redraw');
  const done = S.buildView({ stage: 'ready', lib: S.readLibrary(octoStatus({ scanning: false, songs: 2827, albums: 84, artists: 67 })) });
  assert.notEqual(S.layoutKey(at(1400)), S.layoutKey(done));
  assert.equal(at(1400).meter.count, 1400);
  assert.equal(at(1400).counts.find(c => c.id === 'songs').count, 1400);
});

test('time, pace and clock words read naturally', () => {
  assert.equal(S.timeLeftWords(30), 'Less than a minute left');
  assert.equal(S.timeLeftWords(600), 'About 10 min left');
  assert.equal(S.timeLeftWords(7500), 'About 2 h 5 min left');
  assert.equal(S.timeLeftWords(7200), 'About 2 h left');
  assert.equal(S.rateWords(4.25), '4.3 songs a second');
  assert.equal(S.rateWords(1), '1 song a second');
  assert.equal(S.rateWords(1234.4), '1,234 songs a second');
  assert.equal(S.clockWords(42_000), '0:42');
  assert.equal(S.clockWords(3_723_000), '1:02:03');
  assert.equal(S.songsPerSecond([{ at: 0, read: 0 }, { at: 1000, read: 50 }]), null, 'too short a window says nothing');
  assert.equal(S.songsPerSecond([{ at: 0, read: 0 }, { at: 4000, read: 400 }]), 100);
});

test('the drawn page escapes what it shows and labels its progress bar', () => {
  const view = S.buildView({
    stage: 'scanning',
    lib: S.readLibrary(octoStatus({ scanning: true, scanPhase: 'reading', scanRead: 5, scanTotal: 10, songs: 5 })),
    playerHref: '/player/?a=<b>',
  });
  const html = S.renderView(view);
  assert.match(html, /role="progressbar" aria-label="5 of 10 songs" aria-valuemin="0" aria-valuemax="100" aria-valuenow="50"/);
  assert.match(html, /href="\/player\/\?a=&lt;b&gt;"/);
  assert.doesNotMatch(html, /<b>/);
  assert.match(html, /aria-current="step"/);
});

test('the admin page wires every restart path and every scan link to the page', () => {
  assert.match(indexHtml, /<section data-pane="libscan" aria-labelledby="ls-title">/);
  assert.match(indexHtml, /<div id="ls-body"><\/div>/);
  assert.match(indexHtml, /href="\/admin\/libscan\.css"/);
  assert.ok(indexHtml.indexOf('/admin/libscan.js') < indexHtml.indexOf('/admin/admin.js'), 'loaded before admin.js');
  assert.match(indexHtml, /id="point-at-octo" data-spot="point-at-octo"/);

  assert.match(adminSource, /if \(restartSwitchesToOcto\(\) && ensureLibScan\(\)\) \{\s*ensureLibScan\(\)\.beginSwitch\(\{ fromMigration: false \}\);/);
  assert.match(adminSource, /onSwitchRequested: \(\) => ensureLibScan\(\)\?\.beginSwitch\(\{ fromMigration: true \}\)/);
  assert.match(adminSource, /ensureLibScan\(\)\?\.resume\(\);/);
  assert.match(adminSource, /if \(name === 'libscan' && typeof ensureLibScan === 'function'\) ensureLibScan\(\)\?\.shown\(\);/);
  assert.match(adminSource, /tab: scanning && isOcto \? 'libscan' : 'library'/);
  assert.match(adminSource, /actionLabel: scanning \? \(isOcto \? 'Watch progress' : 'View folder'\)/);
  assert.match(adminSource, /tab: ownLibrary \? 'libscan' : 'status'/);
});

test('motion stops for people who ask for less of it', () => {
  const reduced = css.slice(css.indexOf('@media (prefers-reduced-motion: reduce)'));
  for (const rule of ['.ls-mark.is-working::before', '.ls-spin', '.ls-bar > span::after', '.ls-bar.is-open > span']) {
    assert.ok(reduced.includes(rule), `${rule} is still under reduced motion`);
  }
});
