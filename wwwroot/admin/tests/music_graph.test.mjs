import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const adminJs = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const indexHtml = readFileSync(new URL('../index.html', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const adminCss = readFileSync(new URL('../admin.css', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const iconsSvg = readFileSync(new URL('../icons.svg', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function slice(source, from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} .. ${to} is present`);
  return source.slice(start, end);
}

const MUSIC_GRAPH_BLOCK = slice(
  adminJs,
  'let musicGraphUpdatePending = false;',
  "// octo-sonic's analysis of every song",
);
const ERRORS_BLOCK = slice(adminJs, '// ── Errors', '// ── end Errors');
const COLLECT_BLOCK = slice(adminJs, 'function collectPatch(form) {', '\n}\n') + '\n}\n';
const DIRTY_BLOCK = slice(adminJs, 'function isFieldDirty(el) {', '\n}\n') + '\n}\n';

const BANNED_JARGON = [
  /\bsqlite\b/i,
  /\bsha-?256\b/i,
  /\bbinary\b/i,
  /\bdelta\b/i,
  /\bjson\b/i,
  /\bendpoint\b/i,
  /\bhttp\b/i,
  /\blru\b/i,
  /\bhash\b/i,
  /\bpayload\b/i,
  /\bcron\b/i,
  /\butc\b/i,
  /\bsnapshot\b/i,
  /\bmbid\b/i,
  /\bmmap\b/i,
];

function makeElement(extra = {}) {
  const listeners = new Map();
  const classes = new Set();
  const attributes = new Map();
  const span = { textContent: extra.labelText ?? 'Update now' };
  return {
    setAttribute(name, value) {
      attributes.set(name, String(value));
    },
    removeAttribute(name) {
      attributes.delete(name);
    },
    hasAttribute(name) {
      return attributes.has(name);
    },
    getAttribute(name) {
      return attributes.has(name) ? attributes.get(name) : null;
    },
    value: '',
    textContent: '',
    hidden: false,
    disabled: false,
    className: '',
    dataset: {},
    options: extra.options ?? [],
    tagName: extra.tagName ?? 'DIV',
    classList: {
      add(name) {
        classes.add(name);
      },
      remove(name) {
        classes.delete(name);
      },
      toggle(name, force) {
        if (force === undefined) {
          if (classes.has(name)) classes.delete(name);
          else classes.add(name);
        } else if (force) {
          classes.add(name);
        } else {
          classes.delete(name);
        }
      },
      contains(name) {
        return classes.has(name);
      },
    },
    querySelector(sel) {
      return sel === 'span' ? span : null;
    },
    addEventListener(type, fn) {
      const list = listeners.get(type) || [];
      list.push(fn);
      listeners.set(type, list);
    },
    dispatchEvent(event) {
      const list = listeners.get(event.type) || [];
      for (const fn of list) fn(event);
    },
    _span: span,
    ...extra,
  };
}

function createHarness({ apiImpl, initialSchedule = 'weekly' } = {}) {
  const statusEl = makeElement({ id: 'music-graph-status' });
  const pillEl = makeElement({ id: 'music-graph-pill', hidden: true });
  const metricsEl = makeElement({ id: 'music-graph-metrics', hidden: true });
  const updateBtn = makeElement({ id: 'music-graph-update', labelText: 'Update now' });
  const scheduleEl = makeElement({
    id: 'f-music-graph-schedule',
    name: 'RadioSources.OpenMusicGraphSchedule',
    tagName: 'SELECT',
    value: initialSchedule,
    options: [{ value: 'off' }, { value: 'daily' }, { value: 'weekly' }, { value: 'monthly' }],
  });
  const quietRow = makeElement({ id: 'music-graph-quiet-row' });
  const quietStart = makeElement({
    id: 'f-music-graph-quiet-start',
    name: 'RadioSources.OpenMusicGraphQuietStart',
    tagName: 'SELECT',
    value: '2',
    dataset: { number: 'true' },
    options: Array.from({ length: 24 }, (_, i) => ({ value: String(i) })),
  });
  const quietEnd = makeElement({
    id: 'f-music-graph-quiet-end',
    name: 'RadioSources.OpenMusicGraphQuietEnd',
    tagName: 'SELECT',
    value: '6',
    dataset: { number: 'true' },
    options: Array.from({ length: 24 }, (_, i) => ({ value: String(i) })),
  });
  const byId = {
    'music-graph-status': statusEl,
    'music-graph-pill': pillEl,
    'music-graph-metrics': metricsEl,
    'music-graph-update': updateBtn,
    'f-music-graph-schedule': scheduleEl,
    'music-graph-quiet-row': quietRow,
    'f-music-graph-quiet-start': quietStart,
    'f-music-graph-quiet-end': quietEnd,
  };
  const notes = [];
  const calls = [];
  const api = async (url, opts) => {
    calls.push({ url, opts: opts ?? {} });
    if (apiImpl) return apiImpl(url, opts ?? {});
    return { ok: true, status: 200, json: async () => ({ mounted: false, updating: false }) };
  };
  const context = {
    console: { warn() {} },
    currentSettings: {
      RadioSources: {
        OpenMusicGraph: true,
        OpenMusicGraphSchedule: initialSchedule,
        OpenMusicGraphQuietStart: 2,
        OpenMusicGraphQuietEnd: 6,
        OpenMusicGraphWeight: 1.0,
      },
    },
    document: {
      getElementById: id => byId[id] ?? null,
    },
    note: (anchor, message, kind = 'ok') => {
      notes.push({ anchor, message, kind });
    },
  };
  vm.createContext(context);
  vm.runInContext(`${ERRORS_BLOCK}\n${MUSIC_GRAPH_BLOCK}\n${COLLECT_BLOCK}\n${DIRTY_BLOCK}`, context);
  context.api = api;
  return {
    context,
    statusEl,
    pillEl,
    metricsEl,
    updateBtn,
    scheduleEl,
    quietRow,
    quietStart,
    quietEnd,
    notes,
    calls,
  };
}

const SAMPLE_MOUNTED = {
  enabled: true,
  mounted: true,
  version: 1,
  builtUnixS: 1796950000,
  artists: 120000,
  recordings: 202329,
  tags: 722,
  artistEdges: 2610000,
  recordingEdges: 2060000,
  sha256Prefix: 'b32242731ef0',
  sizeBytes: 59559116,
  overlayEntries: 14,
  schedule: 'weekly',
  quietStart: 2,
  quietEnd: 6,
  sourceUrlConfigured: false,
  lastUpdatedUtc: '2026-12-11T04:00:00Z',
  nextScheduledUtc: '2026-12-18T02:00:00Z',
  updating: false,
  lastError: null,
};

test('musicGraphStatusText renders mounted state with counts, size, learned links, and next check', () => {
  const { context } = createHarness();
  const text = context.musicGraphStatusText(SAMPLE_MOUNTED);
  assert.match(text, /^120,000 artists, 202,329 songs, and 722 styles \(56\.8 MB\)\./);
  assert.match(text, /Learned 14 fresh release links\./);
  assert.match(text, /Next automatic check: .+\./);
  assert.doesNotMatch(text, /b32242731ef0/);
  assert.doesNotMatch(text, /Last update issue/);
  for (const re of BANNED_JARGON) {
    assert.doesNotMatch(text, re, `status copy must not contain ${re}`);
  }
});

test('musicGraphStatusText covers updating, unmounted, schedule off, singular counts, and errors', () => {
  const { context } = createHarness();

  assert.equal(
    context.musicGraphStatusText({ ...SAMPLE_MOUNTED, updating: true }),
    'Updating catalog now...',
  );

  const offText = context.musicGraphStatusText({
    ...SAMPLE_MOUNTED,
    overlayEntries: 0,
    schedule: 'off',
  });
  assert.equal(offText, '120,000 artists, 202,329 songs, and 722 styles (56.8 MB).');

  const singularText = context.musicGraphStatusText({
    mounted: true,
    artists: 1,
    recordings: 1,
    tags: 1,
    sizeBytes: 0,
    overlayEntries: 1,
    schedule: 'off',
    updating: false,
    lastError: 'Connection timed out',
  });
  assert.equal(
    singularText,
    '1 artist, 1 song, and 1 style. Learned 1 fresh release link. Last update issue: Connection timed out.',
  );

  const unmountedText = context.musicGraphStatusText({
    mounted: false,
    updating: false,
    lastError: null,
  });
  assert.equal(
    unmountedText,
    'No catalog loaded yet. If this copy of Octo was built without its music catalog, download the file named in music-graph.pin once into your server config folder, then click Update now.',
  );
  assert.doesNotMatch(unmountedText, /update address/);

  const unmountedErr = context.musicGraphStatusText({
    mounted: false,
    updating: false,
    lastError: 'Catalog file could not be opened.',
  });
  assert.equal(
    unmountedErr,
    'No catalog loaded yet. If this copy of Octo was built without its music catalog, download the file named in music-graph.pin once into your server config folder, then click Update now. Last update issue: Catalog file could not be opened.',
  );

  assert.equal(context.musicGraphStatusText(null), 'Not loaded yet.');
});

test('musicGraphMetricsText and musicGraphPillState avoid jargon and reflect live states', () => {
  const { context } = createHarness();
  const metrics = context.musicGraphMetricsText(SAMPLE_MOUNTED);
  assert.match(metrics, /2,610,000 artist links/);
  assert.match(metrics, /2,060,000 song links/);
  assert.match(metrics, /Updated /);
  for (const re of BANNED_JARGON) {
    assert.doesNotMatch(metrics, re);
  }
  assert.equal(context.musicGraphMetricsText({ ...SAMPLE_MOUNTED, updating: true }), '');
  assert.equal(context.musicGraphMetricsText({ mounted: false }), '');

  assert.deepEqual({ ...context.musicGraphPillState(SAMPLE_MOUNTED) }, { label: 'Ready', tone: 'ok' });
  assert.deepEqual({ ...context.musicGraphPillState({ ...SAMPLE_MOUNTED, updating: true }) }, { label: 'Updating', tone: 'busy' });
  assert.deepEqual({ ...context.musicGraphPillState({ ...SAMPLE_MOUNTED, enabled: false }) }, { label: 'Paused', tone: 'off' });
  assert.deepEqual({ ...context.musicGraphPillState({ ...SAMPLE_MOUNTED, lastError: 'Retry soon' }) }, { label: 'Ready with note', tone: 'warn' });
  assert.deepEqual({ ...context.musicGraphPillState({ mounted: false, lastError: 'Missing file' }) }, { label: 'Needs attention', tone: 'bad' });
  assert.deepEqual({ ...context.musicGraphPillState({ mounted: false }) }, { label: 'Not loaded', tone: 'off' });
});

test('quiet hours hide and disable when schedule is off, and serialize as numbers via collectPatch', () => {
  const { context, scheduleEl, quietRow, quietStart, quietEnd } = createHarness({ initialSchedule: 'weekly' });
  assert.equal(quietRow.hidden, false);
  assert.equal(quietStart.disabled, false);
  assert.equal(quietEnd.disabled, false);

  const weightInput = makeElement({
    name: 'RadioSources.OpenMusicGraphWeight',
    type: 'number',
    value: '1.2',
  });
  quietStart.value = '0';
  quietEnd.value = '23';
  const form = { querySelectorAll: () => [scheduleEl, quietStart, quietEnd, weightInput] };
  const activePatch = context.collectPatch(form);
  assert.equal(activePatch.invalid, null);
  assert.strictEqual(activePatch.patch.RadioSources.OpenMusicGraphSchedule, 'weekly');
  assert.strictEqual(activePatch.patch.RadioSources.OpenMusicGraphQuietStart, 0);
  assert.strictEqual(activePatch.patch.RadioSources.OpenMusicGraphQuietEnd, 23);
  assert.strictEqual(activePatch.patch.RadioSources.OpenMusicGraphWeight, 1.2);
  assert.equal(context.isFieldDirty(quietStart), true);
  quietStart.value = '2';
  assert.equal(context.isFieldDirty(quietStart), false);

  scheduleEl.value = 'off';
  scheduleEl.dispatchEvent({ type: 'change' });
  assert.equal(quietRow.hidden, true);
  assert.equal(quietRow.classList.contains('is-disabled'), true);
  assert.equal(quietStart.disabled, true);
  assert.equal(quietEnd.disabled, true);

  const offPatch = context.collectPatch(form);
  assert.equal(offPatch.invalid, null);
  assert.strictEqual(offPatch.patch.RadioSources.OpenMusicGraphSchedule, 'off');
  assert.equal('OpenMusicGraphQuietStart' in offPatch.patch.RadioSources, false);
  assert.equal('OpenMusicGraphQuietEnd' in offPatch.patch.RadioSources, false);

  scheduleEl.value = 'monthly';
  scheduleEl.dispatchEvent({ type: 'change' });
  assert.equal(quietRow.hidden, false);
  assert.equal(quietStart.disabled, false);
  assert.equal(quietEnd.disabled, false);
});

test('loadMusicGraph and Update now button call backend routes, lock during run, and show inline notes', async () => {
  let resolvePost;
  const postPromise = new Promise(resolve => { resolvePost = resolve; });
  let statusCalls = 0;

  const { context, statusEl, pillEl, metricsEl, updateBtn, notes, calls } = createHarness({
    apiImpl: async (url, opts) => {
      if (url === '/api/admin/music-graph/status') {
        statusCalls += 1;
        return {
          ok: true,
          status: 200,
          json: async () => (statusCalls === 1
            ? { mounted: false, updating: false, lastError: null }
            : SAMPLE_MOUNTED),
        };
      }
      if (url === '/api/admin/music-graph/update' && opts.method === 'POST') {
        return postPromise;
      }
      throw new Error(`Unexpected url ${url}`);
    },
  });

  await context.loadMusicGraph();
  assert.match(statusEl.textContent, /^No catalog loaded yet\./);
  assert.equal(pillEl.textContent, 'Not loaded');
  assert.equal(metricsEl.hidden, true);
  assert.equal(updateBtn.disabled, false);

  const clickPromise = context.triggerMusicGraphUpdate(updateBtn);
  assert.equal(updateBtn.disabled, true);
  assert.equal(updateBtn.classList.contains('is-busy'), true);
  assert.equal(updateBtn._span.textContent, 'Updating...');

  resolvePost({ ok: true, status: 200, json: async () => SAMPLE_MOUNTED });
  await clickPromise;

  assert.equal(updateBtn.disabled, false);
  assert.equal(updateBtn.classList.contains('is-busy'), false);
  assert.equal(updateBtn._span.textContent, 'Update now');
  assert.match(statusEl.textContent, /^120,000 artists, 202,329 songs, and 722 styles \(56\.8 MB\)\./);
  assert.equal(pillEl.textContent, 'Ready');
  assert.equal(metricsEl.hidden, false);
  assert.deepEqual(
    calls.map(c => `${c.opts.method || 'GET'} ${c.url}`),
    [
      'GET /api/admin/music-graph/status',
      'POST /api/admin/music-graph/update',
      'GET /api/admin/music-graph/status',
    ],
  );
  assert.equal(notes.length, 1);
  assert.equal(notes[0].message, 'Catalog updated.');
  assert.equal(notes[0].kind, 'ok');
});

test('Update now surfaces backend errors cleanly and re-enables the button', async () => {
  const { context, updateBtn, notes } = createHarness({
    apiImpl: async (url, opts) => {
      if (url === '/api/admin/music-graph/update' && opts.method === 'POST') {
        return { ok: false, status: 502, json: async () => ({ error: 'Update address did not reply.' }) };
      }
      return { ok: true, status: 200, json: async () => ({ mounted: false, updating: false, lastError: 'Update address did not reply.' }) };
    },
  });

  await context.triggerMusicGraphUpdate(updateBtn);
  assert.equal(updateBtn.disabled, false);
  assert.equal(updateBtn._span.textContent, 'Update now');
  assert.equal(notes.length, 1);
  assert.equal(notes[0].message, 'Update address did not reply.');
  assert.equal(notes[0].kind, 'error');
});

test('index.html has exact OpenMusicGraph controls, quiet hours 0..23, weight row, icon symbol, and clean copy', () => {
  const formStart = indexHtml.indexOf('<form data-section="radio-sources" class="set-card" id="radio-sources-form">');
  const formEnd = indexHtml.indexOf('</form>', formStart);
  assert.ok(formStart > 0 && formEnd > formStart, 'radio-sources-form exists');
  const formHtml = indexHtml.slice(formStart, formEnd);

  const mgPos = formHtml.indexOf('name="RadioSources.OpenMusicGraph"');
  const ytPos = formHtml.indexOf('name="RadioSources.YouTubeMusic"');
  assert.ok(mgPos > 0 && ytPos > mgPos, 'Octo Music Graph is the first radio source row');

  for (const fieldName of [
    'RadioSources.OpenMusicGraph',
    'RadioSources.OpenMusicGraphSchedule',
    'RadioSources.OpenMusicGraphQuietStart',
    'RadioSources.OpenMusicGraphQuietEnd',
    'RadioSources.OpenMusicGraphUrl',
    'RadioSources.OpenMusicGraphWeight',
  ]) {
    assert.ok(formHtml.includes(`name="${fieldName}"`), `missing field ${fieldName}`);
  }

  assert.match(formHtml, /id="music-graph-status"/);
  assert.match(formHtml, /id="music-graph-update"/);
  assert.match(formHtml, /<use href="#i-arrows-clockwise"\/>/);
  assert.match(iconsSvg, /<symbol id="i-arrows-clockwise"/);

  for (const val of ['off', 'daily', 'weekly', 'monthly']) {
    assert.match(formHtml, new RegExp(`<option value="${val}"`));
  }

  for (const selectId of ['f-music-graph-quiet-start', 'f-music-graph-quiet-end']) {
    const selStart = formHtml.indexOf(`id="${selectId}"`);
    const selEnd = formHtml.indexOf('</select>', selStart);
    assert.ok(selStart > 0 && selEnd > selStart, `${selectId} select exists`);
    const selHtml = formHtml.slice(selStart, selEnd);
    assert.match(selHtml, /data-number="true"/);
    const options = [...selHtml.matchAll(/<option value="(\d+)"[^>]*>([^<]+)<\/option>/g)];
    assert.equal(options.length, 24, `${selectId} has 24 hourly options`);
    assert.deepEqual(
      options.map(m => Number(m[1])),
      Array.from({ length: 24 }, (_, i) => i),
    );
    assert.equal(options[0][2], '12:00 AM');
    assert.equal(options[12][2], '12:00 PM');
    assert.equal(options[23][2], '11:00 PM');
  }

  assert.match(formHtml, /name="RadioSources\.OpenMusicGraphUrl"[^>]*type="url"[^>]*placeholder="Leave blank to use a local catalog file"/);

  const weightsStart = formHtml.indexOf('<summary>How much each source counts</summary>');
  const weightsEnd = formHtml.indexOf('</details>', weightsStart);
  assert.ok(weightsStart > 0 && weightsEnd > weightsStart);
  const weightsHtml = formHtml.slice(weightsStart, weightsEnd);
  assert.match(weightsHtml, /name="RadioSources\.OpenMusicGraphWeight"[^>]*type="number"[^>]*min="0"[^>]*max="3"[^>]*step="0\.1"/);

  const mgSectionHtml = formHtml.slice(0, ytPos);
  assert.match(mgSectionHtml, /Octo's own music catalog that powers smart radio and recommendations, built into Octo\./);
  assert.match(mgSectionHtml, /Works offline on your server with no outside lookups, and Octo updates bring newer catalogs\./);
  assert.doesNotMatch(mgSectionHtml, /stays fresh with scheduled catalog updates/);
  assert.doesNotMatch(mgSectionHtml, /open listening and genre data/);
  assert.match(formHtml, /How often Octo checks the update address below\. With no address, Octo updates bring newer catalogs\./);
  assert.doesNotMatch(formHtml, /How often Octo checks for a refreshed music similarity catalog/);
  assert.doesNotMatch(mgSectionHtml, /learns new releases as you listen/i);
  assert.doesNotMatch(mgSectionHtml, /<!--|[\u2013\u2014]/);
  for (const re of BANNED_JARGON) {
    assert.doesNotMatch(mgSectionHtml, re, `HTML must not expose ${re}`);
  }
});

test('admin.js wires loadMusicGraph on Radio tab open, boot, 30s poll, and save without top-level calls', () => {
  assert.match(adminJs, /if \(name === 'radio' && typeof loadMusicGraph === 'function'\) loadMusicGraph\(\);/);
  assert.match(adminJs, /\n  loadMusicGraph\(\);\n  setInterval\(\(\) => \{ if \(document\.visibilityState === 'visible'\) loadMusicGraph\(\); \}, 30000\);/);
  assert.doesNotMatch(adminJs, /\nloadMusicGraph\(\);\s*\n/);
  assert.match(adminJs, /if \(form\.dataset\.section === 'radio-sources'\) setTimeout\(loadMusicGraph, 700\);/);
  assert.doesNotMatch(MUSIC_GRAPH_BLOCK, /\/\/|\/\*|\*\/|[\u2013\u2014]/);
  const cssStart = adminCss.indexOf('.music-graph-status-row');
  const cssEnd = adminCss.indexOf('/* Get the apps:', cssStart);
  assert.ok(cssStart > 0 && cssEnd > cssStart, 'music-graph CSS block exists, before the Get the apps block');
  assert.ok(adminCss.lastIndexOf('.music-graph-', adminCss.length) < cssEnd, 'every music-graph rule sits in the block');
  assert.doesNotMatch(adminCss.slice(cssStart, cssEnd), /\/\*|\*\/|[\u2013\u2014]/);
});

test('musicGraphSourceText names where the catalog came from in plain words', () => {
  const { context } = createHarness();
  const builtIn = { ...SAMPLE_MOUNTED, source: 'builtIn', builtUnixS: 1797052908 };
  assert.equal(context.musicGraphSourceText(builtIn), 'Built in, December 2026');
  assert.equal(
    context.musicGraphMetricsText(builtIn),
    'Built in, December 2026 \u00b7 2,610,000 artist links \u00b7 2,060,000 song links',
  );
  assert.equal(context.musicGraphSourceText({ ...builtIn, builtUnixS: 0 }), 'Built in');

  const named = { ...SAMPLE_MOUNTED, source: 'named' };
  assert.equal(context.musicGraphSourceText(named), 'From the file OCTO_MUSIC_GRAPH_FILE names');
  assert.equal(
    context.musicGraphMetricsText(named),
    'From the file OCTO_MUSIC_GRAPH_FILE names \u00b7 2,610,000 artist links \u00b7 2,060,000 song links',
  );

  const downloaded = { ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: true };
  assert.match(context.musicGraphSourceText(downloaded), /^Downloaded \S.*$/);
  const downloadedMetrics = context.musicGraphMetricsText(downloaded);
  assert.match(downloadedMetrics, /^Downloaded .+ \u00b7 2,610,000 artist links \u00b7 2,060,000 song links$/);
  assert.doesNotMatch(downloadedMetrics, /Updated /);
  assert.equal(context.musicGraphSourceText({ ...downloaded, lastUpdatedUtc: null }), 'Downloaded');

  const local = { ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: false };
  assert.equal(context.musicGraphSourceText(local), 'From your config folder');
  assert.match(
    context.musicGraphMetricsText(local),
    /^From your config folder \u00b7 2,610,000 artist links \u00b7 2,060,000 song links \u00b7 Updated .+$/,
  );

  assert.equal(context.musicGraphSourceText(SAMPLE_MOUNTED), '');
  assert.equal(context.musicGraphSourceText({ ...builtIn, mounted: false }), '');
  assert.equal(context.musicGraphSourceText(null), '');
  for (const text of [
    context.musicGraphMetricsText(builtIn),
    context.musicGraphMetricsText(named),
    downloadedMetrics,
    context.musicGraphMetricsText(local),
  ]) {
    for (const re of BANNED_JARGON) assert.doesNotMatch(text, re);
  }
});

test('a server note reads as a note under a green pill, apart from real update issues', async () => {
  const builtIn = { ...SAMPLE_MOUNTED, source: 'builtIn', builtUnixS: 1797052908 };
  const olderNote = 'The catalog at your update address is not newer than the built-in one, so the built-in one stays in use.';
  const noted = { ...builtIn, sourceUrlConfigured: true, note: olderNote };

  const { context } = createHarness();
  const text = context.musicGraphStatusText(noted);
  assert.match(text, /Note: The catalog at your update address is not newer than the built-in one/);
  assert.doesNotMatch(text, /Last update issue/);
  assert.deepEqual({ ...context.musicGraphPillState(noted) }, { label: 'Ready', tone: 'ok' });
  assert.match(
    context.musicGraphStatusText({ ...noted, lastError: 'Could not download the catalog update.' }),
    /Note: .+ Last update issue: Could not download the catalog update\./,
  );

  const olderConfigNote =
    'The catalog file in your config folder is older than the built-in one and is not used, so you can delete it.';
  assert.match(
    context.musicGraphStatusText({ ...builtIn, note: olderConfigNote }),
    /Note: The catalog file in your config folder is older than the built-in one and is not used, so you can delete it\./,
  );

  for (const [body, words] of [
    [{ ...builtIn, sourceUrlConfigured: false }, 'Using the built-in catalog. Newer ones come with Octo updates.'],
    [{ ...SAMPLE_MOUNTED, source: 'named', sourceUrlConfigured: false }, 'Using the catalog file OCTO_MUSIC_GRAPH_FILE names.'],
    [noted, olderNote],
  ]) {
    const { context: clicked, updateBtn, notes } = createHarness({
      apiImpl: async () => ({ ok: true, status: 200, json: async () => body }),
    });
    await clicked.triggerMusicGraphUpdate(updateBtn);
    assert.equal(notes.length, 1);
    assert.equal(notes[0].message, words);
    assert.equal(notes[0].kind, 'info');
    for (const re of BANNED_JARGON) assert.doesNotMatch(words, re);
  }
});

test('an unmounted status with a note shows the note in place of the generic advice', () => {
  const namedUnusable =
    'The catalog file OCTO_MUSIC_GRAPH_FILE names is missing or damaged, so it is not used. Fix the path or clear the variable to use the built-in one.';
  const { context } = createHarness();
  const text = context.musicGraphStatusText({ mounted: false, updating: false, lastError: null, note: namedUnusable });
  assert.equal(text, `No catalog loaded yet. Note: ${namedUnusable}`);
  assert.doesNotMatch(text, /music-graph\.pin/);
  assert.equal(
    context.musicGraphStatusText({ mounted: false, updating: false, lastError: 'No catalog file found.', note: namedUnusable }),
    `No catalog loaded yet. Note: ${namedUnusable} Last update issue: No catalog file found.`,
  );
  assert.deepEqual(
    { ...context.musicGraphPillState({ mounted: false, note: namedUnusable }) },
    { label: 'Not loaded', tone: 'off' },
  );
  for (const re of BANNED_JARGON) assert.doesNotMatch(text, re);
});

test('Update now says Already up to date when the catalog did not change', async () => {
  const downloaded = { ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: true };
  const newer = { ...downloaded, sha256Prefix: 'c0ffee0000000000', lastUpdatedUtc: '2026-12-12T04:00:00Z' };
  for (const [after, words, kind] of [
    [downloaded, 'Already up to date.', 'info'],
    [newer, 'Catalog updated.', 'ok'],
  ]) {
    const { context, updateBtn, notes } = createHarness({
      apiImpl: async (url, opts) => {
        if (url === '/api/admin/music-graph/update' && opts.method === 'POST') {
          return { ok: true, status: 200, json: async () => after };
        }
        return { ok: true, status: 200, json: async () => downloaded };
      },
    });
    await context.loadMusicGraph();
    await context.triggerMusicGraphUpdate(updateBtn);
    assert.equal(notes.length, 1);
    assert.equal(notes[0].message, words);
    assert.equal(notes[0].kind, kind);
  }
});
