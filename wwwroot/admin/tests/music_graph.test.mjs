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
const ANNOUNCE_BLOCK = slice(adminJs, 'function announceError(message) {', '\n}\n') + '\n}\n';
const plainSpaces = (text) => text.replaceAll(' ', ' ');
const COLLECT_BLOCK =slice(adminJs, 'function collectPatch(form) {', '\n}\n') + '\n}\n';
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
    children: [],
    replaceChildren(...nodes) {
      this.children = nodes;
      this.textContent = nodes.map((n) => n.textContent).join(' · ');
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
  const noteEl = makeElement({ id: 'music-graph-note', tagName: 'P', hidden: true });
  const noteTextEl = makeElement({ id: 'music-graph-note-text', tagName: 'SPAN' });
  const issueEl = makeElement({ id: 'music-graph-issue', tagName: 'P', hidden: true });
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
    'music-graph-note': noteEl,
    'music-graph-note-text': noteTextEl,
    'music-graph-issue': issueEl,
    'music-graph-update': updateBtn,
    'f-music-graph-schedule': scheduleEl,
    'music-graph-quiet-row': quietRow,
    'f-music-graph-quiet-start': quietStart,
    'f-music-graph-quiet-end': quietEnd,
  };
  const notes = [];
  const calls = [];
  const srAlert = makeElement({ id: 'sr-alert' });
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
      createElement: (tag) => makeElement({ tagName: tag.toUpperCase() }),
    },
    note: (anchor, message, kind = 'ok') => {
      notes.push({ anchor, message, kind });
    },
    srAlert,
    setTimeout: (fn) => fn(),
  };
  vm.createContext(context);
  vm.runInContext(`${ERRORS_BLOCK}\n${ANNOUNCE_BLOCK}\n${MUSIC_GRAPH_BLOCK}\n${COLLECT_BLOCK}\n${DIRTY_BLOCK}`, context);
  context.api = api;
  return {
    context,
    statusEl,
    pillEl,
    metricsEl,
    noteEl,
    noteTextEl,
    issueEl,
    updateBtn,
    scheduleEl,
    quietRow,
    quietStart,
    quietEnd,
    notes,
    calls,
    srAlert,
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

test('musicGraphStatusText renders mounted state with counts, size, and learned links; the next check is a fact', () => {
  const { context } = createHarness();
  const drawn = context.musicGraphStatusText(SAMPLE_MOUNTED);
  assert.ok(drawn.includes(', and 722 styles (56.8 MB).'), 'the last count and the size wrap together');
  const text = plainSpaces(drawn);
  assert.equal(text, '120,000 artists, 202,329 songs, and 722 styles (56.8 MB). Learned 14 fresh release links.');
  assert.doesNotMatch(text, /Next/);
  assert.match(context.musicGraphMetricsText(SAMPLE_MOUNTED), / · Next check [^·]+$/);
  assert.equal(
    context.musicGraphMetricsText({ ...SAMPLE_MOUNTED, schedule: 'off' }).includes('Next check'),
    false,
  );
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
  assert.equal(plainSpaces(offText), '120,000 artists, 202,329 songs, and 722 styles (56.8 MB).');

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
  assert.equal(plainSpaces(singularText), '1 artist, 1 song, and 1 style. Learned 1 fresh release link.');
  assert.equal(
    context.musicGraphIssueText({ mounted: true, lastError: 'Connection timed out' }),
    'Last update issue: Connection timed out.',
  );

  const advice =
    'If this copy of Octo was built without its music catalog, download the file named in music-graph.pin into your server config folder once, then click Update now.';
  const unmounted = { mounted: false, updating: false, lastError: null };
  assert.equal(context.musicGraphStatusText(unmounted), 'No catalog loaded yet.');
  assert.equal(context.musicGraphNoteText(unmounted), advice);
  assert.equal(context.musicGraphNoteIsWarning(unmounted), false);
  assert.doesNotMatch(context.musicGraphNoteText(unmounted), /update address/);
  assert.equal(context.musicGraphIssueText(unmounted), '');

  const unmountedErr = { mounted: false, updating: false, lastError: 'Catalog file could not be opened.' };
  assert.equal(context.musicGraphStatusText(unmountedErr), 'No catalog loaded yet.');
  assert.equal(context.musicGraphNoteText(unmountedErr), advice);
  assert.equal(context.musicGraphIssueText(unmountedErr), 'Last update issue: Catalog file could not be opened.');

  assert.equal(context.musicGraphNoteText({ ...SAMPLE_MOUNTED, updating: true, note: 'Held.' }), '');
  assert.equal(context.musicGraphIssueText({ ...SAMPLE_MOUNTED, updating: true, lastError: 'Held.' }), '');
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
  assert.deepEqual({ ...context.musicGraphPillState({ ...SAMPLE_MOUNTED, lastError: 'Retry soon' }) }, { label: 'Ready, update failed', tone: 'warn' });
  assert.deepEqual({ ...context.musicGraphPillState({ mounted: false, lastError: 'Missing file' }) }, { label: 'Needs attention', tone: 'warn' });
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
  assert.match(plainSpaces(statusEl.textContent), /^120,000 artists, 202,329 songs, and 722 styles \(56\.8 MB\)\./);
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
  const { context, updateBtn, notes, issueEl } = createHarness({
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
  assert.equal(notes.length, 0, 'the card issue line already says it');
  assert.equal(issueEl.hidden, false);
  assert.equal(issueEl.textContent, 'Last update issue: Update address did not reply.');

  const { context: offline, updateBtn: offlineBtn, notes: offlineNotes } = createHarness({
    apiImpl: async (url, opts) => {
      if (url === '/api/admin/music-graph/update' && opts.method === 'POST') {
        return { ok: false, status: 502, json: async () => ({ error: 'Update address did not reply.' }) };
      }
      return { ok: true, status: 200, json: async () => ({ mounted: false, updating: false, lastError: null }) };
    },
  });
  await offline.triggerMusicGraphUpdate(offlineBtn);
  assert.equal(offlineNotes.length, 1, 'an error the card does not show still shows beside the button');
  assert.equal(offlineNotes[0].message, 'Update address did not reply.');
  assert.equal(offlineNotes[0].kind, 'error');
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
  assert.match(mgSectionHtml, /Octo's own music catalog for smart radio and recommendations, built in\./);
  assert.match(
    mgSectionHtml,
    /<p class="music-graph-note" id="music-graph-note" aria-live="polite" hidden><span class="visually-hidden">Note: <\/span><span id="music-graph-note-text"><\/span><\/p>/,
  );
  assert.match(mgSectionHtml, /<p class="music-graph-issue" id="music-graph-issue" aria-live="polite" hidden><\/p>/);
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
  const unscheduled = { ...SAMPLE_MOUNTED, nextScheduledUtc: null };
  const builtIn = { ...unscheduled, source: 'builtIn', builtUnixS: 1797052908 };
  assert.equal(context.musicGraphSourceText(builtIn), 'Built in, December 2026');
  assert.equal(
    context.musicGraphMetricsText(builtIn),
    'Built in, December 2026 \u00b7 2,610,000 artist links \u00b7 2,060,000 song links',
  );
  assert.equal(context.musicGraphSourceText({ ...builtIn, builtUnixS: 0 }), 'Built in');

  const named = { ...unscheduled, source: 'named' };
  assert.equal(context.musicGraphSourceText(named), 'From the file set in OCTO_MUSIC_GRAPH_FILE');
  assert.equal(
    context.musicGraphMetricsText(named),
    'From the file set in OCTO_MUSIC_GRAPH_FILE \u00b7 2,610,000 artist links \u00b7 2,060,000 song links',
  );

  const downloaded = { ...unscheduled, source: 'configFolder', sourceUrlConfigured: true };
  assert.match(context.musicGraphSourceText(downloaded), /^Downloaded \S.*$/);
  const downloadedMetrics = context.musicGraphMetricsText(downloaded);
  assert.match(downloadedMetrics, /^Downloaded .+ \u00b7 2,610,000 artist links \u00b7 2,060,000 song links$/);
  assert.doesNotMatch(downloadedMetrics, /Updated /);
  assert.equal(context.musicGraphSourceText({ ...downloaded, lastUpdatedUtc: null }), 'Downloaded');

  const local = { ...unscheduled, source: 'configFolder', sourceUrlConfigured: false };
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
  assert.doesNotMatch(text, /Note:|update address|Last update issue/);
  assert.equal(context.musicGraphNoteText(noted), olderNote);
  assert.equal(context.musicGraphNoteIsWarning(noted), false);
  assert.equal(context.musicGraphIssueText(noted), '');
  assert.deepEqual({ ...context.musicGraphPillState(noted) }, { label: 'Ready', tone: 'ok' });
  const notedAndFailed = { ...noted, lastError: 'Could not download the catalog update.' };
  assert.doesNotMatch(context.musicGraphStatusText(notedAndFailed), /Note:|Last update issue/);
  assert.equal(context.musicGraphNoteText(notedAndFailed), olderNote);
  assert.equal(context.musicGraphIssueText(notedAndFailed), 'Last update issue: Could not download the catalog update.');
  assert.deepEqual({ ...context.musicGraphPillState(notedAndFailed) }, { label: 'Ready, update failed', tone: 'warn' });

  const olderConfigNote =
    'The catalog file in your config folder is older than the built-in one and is not used, so you can delete it.';
  assert.doesNotMatch(context.musicGraphStatusText({ ...builtIn, note: olderConfigNote }), /Note:|config folder/);
  assert.equal(context.musicGraphNoteText({ ...builtIn, note: olderConfigNote }), olderConfigNote);

  for (const [body, words] of [
    [{ ...builtIn, sourceUrlConfigured: false }, 'No newer file found.'],
    [{ ...SAMPLE_MOUNTED, source: 'named', sourceUrlConfigured: false }, 'Already up to date.'],
  ]) {
    const { context: clicked, updateBtn, notes } = createHarness({
      apiImpl: async () => ({ ok: true, status: 200, json: async () => body }),
    });
    clicked.applyMusicGraphStatus(body);
    await clicked.triggerMusicGraphUpdate(updateBtn);
    assert.equal(notes.length, 1);
    assert.equal(notes[0].message, words);
    assert.equal(notes[0].kind, 'ok');
    for (const re of BANNED_JARGON) assert.doesNotMatch(words, re);
  }
});

test('Update now puts nothing beside the button that the card line already says (2c and 9)', async () => {
  const builtIn = { ...SAMPLE_MOUNTED, source: 'builtIn', builtUnixS: 1797052908, sourceUrlConfigured: true };
  const notNewer = {
    ...builtIn,
    note: 'The catalog at your update address is not newer than the built-in one, so the built-in one stays in use.',
  };
  const failed = { ...builtIn, lastError: 'Could not download the catalog update. Check the address and try again.' };
  for (const [label, after] of [['2c', notNewer], ['9', failed]]) {
    const { context, updateBtn, notes, noteEl, issueEl } = createHarness({
      apiImpl: async () => ({ ok: true, status: 200, json: async () => after }),
    });
    await context.triggerMusicGraphUpdate(updateBtn);
    assert.deepEqual(notes, [], `${label}: no message beside the button`);
    assert.equal(noteEl.hidden && issueEl.hidden, false, `${label}: the card line says it`);
  }

  const { context } = createHarness();
  assert.equal(context.musicGraphCardSays(notNewer, notNewer.note), true);
  assert.equal(context.musicGraphCardSays(failed, 'Could not download the catalog update. Check the address and try again'), true);
  assert.equal(context.musicGraphCardSays(builtIn, 'Already up to date.'), false);
  assert.equal(context.musicGraphCardSays(null, 'Anything.'), false);
});

test('a note that was already on the card does not swallow the answer to a click (2b and 6a)', async () => {
  const builtIn = { ...SAMPLE_MOUNTED, source: 'builtIn', builtUnixS: 1797052908, sourceUrlConfigured: false };
  const older = {
    ...builtIn,
    note: 'The catalog file in your config folder is older than the built-in one and is not used, so you can delete it.',
  };
  const fellBack = { ...builtIn, note: NAMED_UNUSABLE };
  for (const [label, status] of [['2b', older], ['6a', fellBack]]) {
    const { context, updateBtn, notes, noteEl, noteTextEl } = createHarness({
      apiImpl: async () => ({ ok: true, status: 200, json: async () => status }),
    });
    await context.loadMusicGraph();
    await context.triggerMusicGraphUpdate(updateBtn);
    assert.deepEqual(notes.map((n) => [n.message, n.kind]), [['No newer file found.', 'ok']], label);
    assert.equal(noteEl.hidden, false, `${label}: the note stays on the card`);
    assert.equal(noteTextEl.textContent, status.note);
  }

  const { context } = createHarness();
  const repaired = { ...builtIn, source: 'named', sha256Prefix: 'c0ffee000000' };
  assert.deepEqual([...context.musicGraphUpdateAnswer(fellBack, repaired)], ['Catalog updated.', 'ok']);
  assert.deepEqual([...context.musicGraphUpdateAnswer(builtIn, older)], [older.note, 'info']);
});

test('an error is skipped beside the button only when the card drew it, and is announced either way', async () => {
  const words = 'Update address did not reply.';
  let statusFails = false;
  const { context, updateBtn, notes, issueEl, srAlert } = createHarness({
    apiImpl: async (url, opts) => {
      if (url === '/api/admin/music-graph/update' && opts.method === 'POST') {
        return { ok: false, status: 400, json: async () => ({ error: words }) };
      }
      if (statusFails) return { ok: false, status: 503, json: async () => ({ error: 'Try again soon.' }) };
      return { ok: true, status: 200, json: async () => ({ ...SAMPLE_MOUNTED, lastError: words }) };
    },
  });

  await context.triggerMusicGraphUpdate(updateBtn);
  assert.equal(issueEl.hidden, false);
  assert.equal(notes.length, 0, 'the card says it');
  assert.equal(srAlert.textContent, words, 'a skipped error still reaches the assertive region');

  statusFails = true;
  await context.triggerMusicGraphUpdate(updateBtn);
  assert.equal(issueEl.hidden, true, 'the failed status read hid the card line');
  assert.deepEqual(notes.map((n) => [n.message, n.kind]), [[words, 'error']]);
});

test('the success messages fade, like every good answer beside a button', async () => {
  const downloaded = { ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: true };
  const newer = { ...downloaded, sha256Prefix: 'c0ffee0000000000' };
  const { context } = createHarness();
  assert.deepEqual([...context.musicGraphUpdateAnswer(downloaded, downloaded)], ['Already up to date.', 'ok']);
  assert.deepEqual([...context.musicGraphUpdateAnswer(downloaded, newer)], ['Catalog updated.', 'ok']);

  const timers = [];
  const holderEl = makeElement({ tagName: 'SPAN' });
  const anchor = makeElement({
    after(node) {
      this.nextElementSibling = node;
    },
  });
  const noteContext = {
    WeakMap,
    srAlert: null,
    icon: () => '',
    esc: (s) => String(s),
    setTimeout: (fn, ms) => {
      timers.push({ fn, ms });
      return timers.length;
    },
    clearTimeout: () => {},
    document: { createElement: () => holderEl },
  };
  vm.createContext(noteContext);
  vm.runInContext(slice(adminJs, 'const noteTimers = new WeakMap();', '\n}\n') + '\n}\n', noteContext);
  for (const [message, kind] of [['Already up to date.', 'ok'], ['Catalog updated.', 'ok'], ['No newer file found.', 'ok']]) {
    timers.length = 0;
    noteContext.note(anchor, message, kind);
    assert.equal(holderEl.hidden, false);
    assert.equal(timers.length, 1, `${message} gets a fade timer`);
    timers[0].fn();
    assert.equal(holderEl.hidden, true, `${message} fades`);
  }
  timers.length = 0;
  noteContext.note(anchor, 'Catalog update started.', 'info');
  assert.equal(timers.length, 0);
});

test('a message beside Update now wraps under it and never squeezes the status column', () => {
  const block = adminCss.slice(adminCss.indexOf('.music-graph-status-row'), adminCss.indexOf('/* Get the apps:'));
  assert.match(block, /\.music-graph-status-row \.set-info \{[^}]*flex: 1 1 auto;[^}]*min-width: 34ch;/);
  assert.match(block, /\.music-graph-actions \{[^}]*flex-direction: column;[^}]*align-items: flex-end;[^}]*flex-shrink: 1;/);
  assert.match(block, /\.music-graph-actions > \.inline-note \{[^}]*max-width: 32ch;/);
  assert.doesNotMatch(block, /text-align: right/);
  assert.match(block, /\.music-graph-note:not\(\[hidden\]\) \+ \.music-graph-issue \{\s*margin-top: var\(--s-xs\);/);
  assert.doesNotMatch(block, /\.music-graph-note \+ \.music-graph-issue/);
  const narrow = [...block.matchAll(/@(?:container|media) \(max-width: (?:480|760)px\) \{([\s\S]*?)\n\}/g)].map((m) => m[1]);
  assert.equal(narrow.length, 2);
  for (const rules of narrow) {
    assert.match(rules, /\.music-graph-status-row \.set-info \{\s*min-width: 0;/);
    assert.match(rules, /\.music-graph-actions \{[^}]*align-items: flex-start;/);
  }
});

const NAMED_UNUSABLE =
  'The catalog file set in OCTO_MUSIC_GRAPH_FILE is missing or damaged, so it is not used. Fix the path or clear the variable.';

test('an unmounted status with a note shows the note in place of the generic advice', () => {
  const { context } = createHarness();
  const status = { mounted: false, updating: false, lastError: null, note: NAMED_UNUSABLE };
  assert.equal(context.musicGraphStatusText(status), 'No catalog loaded yet.');
  const text = context.musicGraphNoteText(status);
  assert.equal(text, NAMED_UNUSABLE);
  assert.doesNotMatch(text, /music-graph\.pin|built-in/);
  const failed = { ...status, lastError: 'No catalog file found.' };
  assert.equal(context.musicGraphNoteText(failed), NAMED_UNUSABLE);
  assert.equal(context.musicGraphIssueText(failed), 'Last update issue: No catalog file found.');
  assert.deepEqual(
    { ...context.musicGraphPillState({ mounted: false, note: null }) },
    { label: 'Not loaded', tone: 'off' },
  );
  for (const re of BANNED_JARGON) assert.doesNotMatch(text, re);
});

test('a named catalog file that cannot be used, with nothing loaded, needs attention in amber', () => {
  const { context, pillEl, noteEl, noteTextEl, issueEl, metricsEl } = createHarness();
  const status = { mounted: false, updating: false, lastError: null, note: NAMED_UNUSABLE };
  assert.deepEqual({ ...context.musicGraphPillState(status) }, { label: 'Needs attention', tone: 'warn' });
  assert.equal(context.musicGraphNoteIsWarning(status), true);
  context.applyMusicGraphStatus(status);
  assert.equal(pillEl.textContent, 'Needs attention');
  assert.equal(pillEl.className, 'music-graph-pill is-warn');
  assert.equal(noteEl.hidden, false);
  assert.equal(noteEl.classList.contains('is-warn'), true);
  assert.equal(noteTextEl.textContent, NAMED_UNUSABLE);
  assert.equal(issueEl.hidden, true);
  assert.equal(metricsEl.hidden, true);

  context.applyMusicGraphStatus({ mounted: false, updating: false, lastError: null, note: null });
  assert.equal(pillEl.textContent, 'Not loaded');
  assert.equal(pillEl.className, 'music-graph-pill is-off');
  assert.equal(noteEl.classList.contains('is-warn'), false);
  assert.match(noteTextEl.textContent, /^If this copy of Octo was built without its music catalog/);

  const fellBack = { ...SAMPLE_MOUNTED, source: 'builtIn', note: NAMED_UNUSABLE };
  assert.deepEqual({ ...context.musicGraphPillState(fellBack) }, { label: 'Ready', tone: 'ok' });
  assert.equal(context.musicGraphNoteIsWarning(fellBack), false);
});

test('while an update runs, the last status stays and only the pill and button say busy', () => {
  const { context, statusEl, pillEl, metricsEl, noteEl, noteTextEl, issueEl, updateBtn } = createHarness();
  const settled = {
    ...SAMPLE_MOUNTED,
    source: 'builtIn',
    sourceUrlConfigured: true,
    note: 'The catalog at your update address is not newer than the built-in one, so the built-in one stays in use.',
    lastError: 'Could not download the catalog update.',
  };
  context.applyMusicGraphStatus(settled);
  const counts = statusEl.textContent;
  const facts = metricsEl.textContent;
  const noteText = noteTextEl.textContent;
  const issueText = issueEl.textContent;
  assert.equal(pillEl.textContent, 'Ready, update failed');
  assert.ok(counts && facts && noteText && issueText);

  context.applyMusicGraphStatus({ updating: true });
  assert.equal(pillEl.textContent, 'Updating');
  assert.equal(pillEl.className, 'music-graph-pill is-busy');
  assert.equal(updateBtn.disabled, true);
  assert.equal(updateBtn._span.textContent, 'Updating...');
  assert.equal(statusEl.textContent, counts);
  assert.equal(metricsEl.textContent, facts);
  assert.equal(metricsEl.hidden, false);
  assert.equal(noteTextEl.textContent, noteText);
  assert.equal(noteEl.hidden, false);
  assert.equal(issueEl.textContent, issueText);
  assert.equal(issueEl.hidden, false);

  context.applyMusicGraphStatus({ ...settled, lastError: null, note: null });
  assert.equal(pillEl.textContent, 'Ready');
  assert.equal(updateBtn.disabled, false);
  assert.equal(noteEl.hidden, true);
  assert.equal(issueEl.hidden, true);
});

test('the facts line is whole facts, one span each, with no dot of its own', () => {
  const { context, metricsEl } = createHarness();
  context.applyMusicGraphStatus({ ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: false });
  assert.ok(metricsEl.children.length >= 4);
  for (const fact of metricsEl.children) {
    assert.equal(fact.tagName, 'SPAN');
    assert.doesNotMatch(fact.textContent, /\u00b7/);
    assert.ok(fact.textContent.trim().length > 0);
  }
  assert.match(metricsEl.children.at(-1).textContent, /^Next check /);
  const css = adminCss.slice(adminCss.indexOf('.music-graph-metrics {'), adminCss.indexOf('.music-graph-actions {'));
  assert.match(css, /\.music-graph-metrics > span \{[^}]*white-space: nowrap;/);
  assert.match(css, /\.music-graph-metrics > span \+ span::before \{[^}]*content: "\\00B7";/);
});

test('Update now says Already up to date when the catalog did not change', async () => {
  const downloaded = { ...SAMPLE_MOUNTED, source: 'configFolder', sourceUrlConfigured: true };
  const newer = { ...downloaded, sha256Prefix: 'c0ffee0000000000', lastUpdatedUtc: '2026-12-12T04:00:00Z' };
  for (const [after, words, kind] of [
    [downloaded, 'Already up to date.', 'ok'],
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
