// Smart playlists visual rule editor & per-player bitrate caps tests:
//   node --test octo/wwwroot/admin/tests/smart_playlists.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const source = read('../smart-playlists.js');
const css = read('../smart-playlists.css');
const indexHtml = read('../index.html');
const adminJs = read('../admin.js');

const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(source, sandbox);
const SP = sandbox.window.OctoSmartPlaylists;

function makeEl(id, extra = {}) {
  const listeners = new Map();
  return {
    id,
    value: '',
    checked: false,
    hidden: false,
    disabled: false,
    textContent: '',
    innerHTML: '',
    dataset: {},
    focused: false,
    focus() { this.focused = true; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatch(type, event = {}) {
      for (const fn of listeners.get(type) || []) fn(event);
    },
    ...extra,
  };
}

function makeMockDoc() {
  const ids = [
    'sp-add-btn', 'sp-refresh', 'sp-stats', 'sp-list-root',
    'sp-caps-list', 'sp-cap-form', 'sp-cap-user', 'sp-cap-client',
    'sp-cap-bitrate', 'sp-cap-format', 'sp-cap-error',
    'smart-playlist-modal', 'sp-form', 'sp-modal-title', 'sp-name',
    'sp-comment', 'sp-public', 'sp-match-mode', 'sp-add-rule',
    'sp-rules-rows', 'sp-sort', 'sp-order', 'sp-limit',
    'sp-preview-summary', 'sp-preview-btn', 'sp-preview-list',
    'sp-error', 'sp-cancel', 'sp-submit',
  ];
  const map = new Map(ids.map(id => [id, makeEl(id)]));
  map.get('smart-playlist-modal').hidden = true;
  map.get('sp-cap-error').hidden = true;
  return {
    map,
    getElementById(id) { return map.get(id) || null; },
  };
}

function jsonResp(body, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    async json() { return body; },
  };
}

test('field metadata, operators, normalization, and validation', () => {
  assert.equal(SP.FIELD_DEFS.length, 11);
  assert.deepEqual(
    [...SP.opsForField('loved').map(o => o.key)],
    ['is', 'isNot'],
  );
  assert.deepEqual(
    [...SP.opsForField('rating').map(o => o.key)],
    ['is', 'isNot', 'gt', 'gte', 'lt', 'lte'],
  );
  assert.deepEqual(
    [...SP.opsForField('genre').map(o => o.key)],
    ['is', 'isNot', 'contains', 'notContains', 'startsWith'],
  );

  const normalized = { ...SP.normalizeRulesPayload({
    matchMode: 'ANY',
    rules: [{ field: 'rating', op: 'gte', value: '4' }, { field: 'loved', op: 'is', value: 'true' }],
    sort: 'playCount',
    order: 'DESC',
    limit: 5000,
  }) };
  assert.equal(normalized.matchMode, 'any');
  assert.equal(normalized.sort, 'playCount');
  assert.equal(normalized.order, 'desc');
  assert.equal(normalized.limit, 2000);
  assert.equal(normalized.rules[0].value, 4);
  assert.equal(normalized.rules[1].value, true);

  assert.equal(SP.validateDraft({ name: '', rules: normalized }, { requireName: true }).ok, false);
  assert.equal(SP.validateDraft({ name: '', rules: normalized }, { requireName: false }).ok, true);
  assert.equal(
    SP.validateDraft({
      name: 'Bad numeric',
      rules: { matchMode: 'all', rules: [{ field: 'year', op: 'gte', value: '' }], sort: 'title', order: 'asc', limit: 50 },
    }).ok,
    false,
  );
  assert.equal(
    SP.validateDraft({
      name: 'Zero limit',
      rules: { matchMode: 'all', rules: [], sort: 'title', order: 'asc', limit: 0 },
    }).ok,
    false,
  );
});

test('duration and player cap formatters', () => {
  assert.equal(SP.formatDuration(0), '0:00');
  assert.equal(SP.formatDuration(185), '3:05');
  assert.equal(SP.formatDuration(4200), '1h 10m');
  assert.equal(SP.summarizeCap({ maxBitRate: 192, format: 'opus' }), '192 kbps · OPUS');
  assert.equal(SP.summarizeCap({ maxBitRate: 0, format: '' }), 'Original bitrate · Auto format');
});

test('mount renders playlists, caps, XSS-safe chips, preview, and CRUD flows', async () => {
  const doc = makeMockDoc();
  const calls = [];
  const toasts = [];
  const samplePlaylists = [
    {
      id: 'sp_1',
      owner: 'brandon',
      name: 'Late <Night> Mix',
      comment: 'Chill & warm',
      public: true,
      songCount: 14,
      duration: 3120,
      rules: {
        matchMode: 'all',
        rules: [
          { field: 'loved', op: 'is', value: true },
          { field: 'genre', op: 'contains', value: 'Ambient' },
        ],
        sort: 'rating',
        order: 'desc',
        limit: 100,
      },
    },
  ];
  const sampleCaps = [
    { username: 'brandon', clientName: 'Symfonium', maxBitRate: 192, format: 'opus' },
  ];

  const api = async (url, opts = {}) => {
    calls.push({ url, method: opts.method || 'GET', body: opts.body ? JSON.parse(opts.body) : null });
    if (url === '/api/admin/smart-playlists' && (!opts.method || opts.method === 'GET')) {
      return jsonResp({ playlists: samplePlaylists });
    }
    if (url === '/api/admin/player-caps' && (!opts.method || opts.method === 'GET')) {
      return jsonResp({ caps: sampleCaps });
    }
    if (url === '/api/admin/smart-playlists/preview' && opts.method === 'POST') {
      return jsonResp({
        total: 2,
        songs: [
          { id: 's1', title: 'Midnight', artist: 'Boards', album: 'Geogaddi', duration: 245, suffix: 'flac', bitRate: 980, starred: true, userRating: 5 },
          { id: 's2', title: 'Dawn', artist: 'Tycho', album: 'Dive', duration: 310, suffix: 'mp3', bitRate: 320, starred: false, userRating: 4 },
        ],
      });
    }
    if (url === '/api/admin/smart-playlists' && opts.method === 'POST') {
      return jsonResp({ playlist: { ...samplePlaylists[0], id: 'sp_2', name: 'New Gems' } });
    }
    if (url === '/api/admin/smart-playlists/sp_1' && opts.method === 'PUT') {
      return jsonResp({ playlist: samplePlaylists[0] });
    }
    if (url === '/api/admin/player-caps' && opts.method === 'PUT') {
      return jsonResp({ cap: { username: 'alex', clientName: 'Amperfy', maxBitRate: 128, format: 'mp3' } });
    }
    return jsonResp({ ok: true });
  };

  const ctrl = SP.mount({
    document: doc,
    api,
    toast: msg => toasts.push(msg),
    confirm: async () => true,
  });

  await ctrl.refresh();

  // Stats & playlist list rendered with escaped HTML
  assert.match(doc.map.get('sp-stats').innerHTML, /Smart playlists/);
  assert.match(doc.map.get('sp-stats').innerHTML, />14</);
  const listHtml = doc.map.get('sp-list-root').innerHTML;
  assert.match(listHtml, /Late &lt;Night&gt; Mix/);
  assert.doesNotMatch(listHtml, /<Night>/);
  assert.match(listHtml, /Public/);
  assert.match(listHtml, /14 tracks/);
  assert.match(doc.map.get('sp-caps-list').innerHTML, /Symfonium/);
  assert.match(doc.map.get('sp-caps-list').innerHTML, /192 kbps · OPUS/);

  // Open new editor and run live preview
  ctrl.openEditor(null, false);
  assert.equal(doc.map.get('smart-playlist-modal').hidden, false);
  doc.map.get('sp-name').value = 'New Gems';
  doc.map.get('sp-match-mode').value = 'all';
  doc.map.get('sp-sort').value = 'rating';
  doc.map.get('sp-order').value = 'desc';
  doc.map.get('sp-limit').value = '50';

  await ctrl.runPreview();
  assert.equal(doc.map.get('sp-preview-summary').textContent, 'Matches 2 tracks');
  assert.match(doc.map.get('sp-preview-list').innerHTML, /Midnight/);
  assert.match(doc.map.get('sp-preview-list').innerHTML, /FLAC 980k/);

  // Submit create
  await doc.map.get('sp-form').dispatch('submit', { preventDefault() {} });
  // Wait for async submit microtasks
  await new Promise(r => setTimeout(r, 10));
  const createCall = calls.find(c => c.url === '/api/admin/smart-playlists' && c.method === 'POST');
  assert.ok(createCall);
  assert.equal(createCall.body.name, 'New Gems');
  assert.equal(createCall.body.rules.limit, 50);
  assert.equal(createCall.body.rules.sort, 'rating');

  // Save a player cap
  doc.map.get('sp-cap-user').value = 'alex';
  doc.map.get('sp-cap-client').value = 'Amperfy';
  doc.map.get('sp-cap-bitrate').value = '128';
  doc.map.get('sp-cap-format').value = 'mp3';
  await doc.map.get('sp-cap-form').dispatch('submit', { preventDefault() {} });
  await new Promise(r => setTimeout(r, 10));
  const capCall = calls.find(c => c.url === '/api/admin/player-caps' && c.method === 'PUT');
  assert.ok(capCall);
  assert.equal(capCall.body.username, 'alex');
  assert.equal(capCall.body.clientName, 'Amperfy');
  assert.equal(capCall.body.maxBitRate, 128);
  assert.equal(capCall.body.format, 'mp3');
  assert.ok(toasts.some(t => t.includes('Amperfy')));
});

test('empty state renders one-click starter presets', async () => {
  const doc = makeMockDoc();
  const api = async url => {
    if (url === '/api/admin/smart-playlists') return jsonResp({ playlists: [] });
    return jsonResp({ caps: [] });
  };
  const ctrl = SP.mount({ document: doc, api });
  await ctrl.refresh();
  assert.match(doc.map.get('sp-list-root').innerHTML, /No smart playlists yet/);
  assert.match(doc.map.get('sp-list-root').innerHTML, /data-sp-preset="loved"/);
  assert.match(doc.map.get('sp-caps-list').innerHTML, /No per-player caps configured/);
});

test('index.html, admin.js, and smart-playlists.css are wired cleanly', () => {
  assert.match(indexHtml, /href="\/admin\/smart-playlists\.css"/);
  assert.match(indexHtml, /src="\/admin\/smart-playlists\.js"/);
  assert.match(indexHtml, /data-tab="smartplaylists"/);
  assert.match(indexHtml, /data-pane="smartplaylists"/);
  assert.match(indexHtml, /id="smart-playlist-modal"/);
  assert.match(adminJs, /name === 'smartplaylists' && typeof loadSmartPlaylists === 'function'/);
  assert.match(adminJs, /window\.OctoSmartPlaylists\.mount/);
  assert.match(css, /@media \(max-width: 720px\)/);
});

test('widened rules, an unknown sort and a nested group save unchanged', async () => {
  const widened = {
    matchMode: 'any',
    rules: [
      { field: 'loved', op: 'is', value: true },
      { field: 'bpm', op: 'between', value: [120, 130] },
      { matchMode: 'all', rules: [{ field: 'tag:mood', op: 'is', value: 'happy' }, { field: 'year', op: 'gte', value: 1990 }] },
      { field: 'genre', op: 'endswith', value: 'wave' },
    ],
    sort: [{ field: 'year', order: 'desc' }, { field: 'title', order: 'asc' }],
    limitPercent: 10,
  };

  // Editable rules normalize; the rest goes back exactly as it came.
  const roundTrip = JSON.parse(JSON.stringify(SP.serializeRulesForApi(SP.normalizeRulesPayload(widened))));
  assert.deepEqual(roundTrip, widened);
  assert.equal(SP.isEditableRule(widened.rules[0]), true);
  assert.equal(SP.isEditableRule(widened.rules[1]), false);
  assert.equal(SP.isEditableRule(widened.rules[2]), false);
  assert.equal(SP.isEditableRule(widened.rules[3]), false);
  assert.equal(SP.isEditableRule({ field: 'rating', op: 'gte', value: '4' }), true);
  assert.equal(SP.describeKeptRule(widened.rules[1]), 'bpm between 120 and 130');
  assert.equal(SP.describeKeptRule(widened.rules[2]), 'A group: all of 2 rules');

  const doc = makeMockDoc();
  doc.map.set('sp-kept-note', makeEl('sp-kept-note', { hidden: true }));
  const calls = [];
  const playlist = { id: 'sp_w', owner: 'brandon', name: 'Mixed', comment: '', public: false, songCount: 3, duration: 600, rules: widened };
  const api = async (url, opts = {}) => {
    calls.push({ url, method: opts.method || 'GET', body: opts.body ? JSON.parse(opts.body) : null });
    if (url === '/api/admin/smart-playlists' && !opts.method) return jsonResp({ playlists: [playlist] });
    if (url === '/api/admin/player-caps' && !opts.method) return jsonResp({ caps: [] });
    if (url === '/api/admin/smart-playlists/sp_w' && opts.method === 'PUT') return jsonResp({ playlist });
    return jsonResp({ ok: true });
  };
  const ctrl = SP.mount({ document: doc, api, toast: () => {}, confirm: async () => true });
  await ctrl.refresh();
  const listHtml = doc.map.get('sp-list-root').innerHTML;
  assert.match(listHtml, /sp-rule-chip sp-rule-chip-kept/);
  assert.match(listHtml, /bpm between 120 and 130/);
  assert.match(listHtml, /Sort set in the web player/);
  assert.match(listHtml, /Limit set in the web player/);

  ctrl.openEditor(playlist, true);
  assert.equal(doc.map.get('sp-kept-note').hidden, false);
  assert.equal(doc.map.get('sp-sort').disabled, true);
  assert.equal(doc.map.get('sp-order').disabled, true);
  assert.equal(doc.map.get('sp-limit').disabled, true);
  const rows = doc.map.get('sp-rules-rows').innerHTML;
  assert.equal((rows.match(/sp-rule-row sp-rule-kept/g) || []).length, 3);
  assert.match(rows, /bpm between 120 and 130/);

  doc.map.get('sp-form').dispatch('submit', { preventDefault() {} });
  const started = performance.now();
  while (!calls.some(c => c.method === 'PUT') && performance.now() - started < 2000) {
    await new Promise(resolve => setImmediate(resolve));
  }
  const put = calls.find(c => c.method === 'PUT');
  assert.ok(put, 'the save went out');
  assert.deepEqual(put.body.rules, widened);

  // A new playlist starts with nothing locked and no note.
  ctrl.openEditor(null, false);
  assert.equal(doc.map.get('sp-kept-note').hidden, true);
  assert.equal(doc.map.get('sp-sort').disabled, false);
  assert.equal(doc.map.get('sp-limit').disabled, false);
});

test('the caps load on their own for the Users page', async () => {
  const doc = makeMockDoc();
  const urls = [];
  let capsOk = true;
  const api = async url => {
    urls.push(url);
    if (url === '/api/admin/player-caps') {
      return capsOk
        ? jsonResp({ caps: [{ username: 'brandon', clientName: 'Symfonium', maxBitRate: 192, format: 'opus' }] })
        : jsonResp({ error: 'Octo is restarting.' }, 503);
    }
    return jsonResp({ playlists: [] });
  };
  const ctrl = SP.mount({ document: doc, api });
  const caps = await ctrl.refreshCaps();
  assert.deepEqual([...urls], ['/api/admin/player-caps']);
  assert.equal(caps.length, 1);
  assert.match(doc.map.get('sp-caps-list').innerHTML, /Symfonium/);
  assert.match(doc.map.get('sp-stats').innerHTML, /Player bitrate caps/);

  capsOk = false;
  await ctrl.refreshCaps();
  assert.match(doc.map.get('sp-caps-list').innerHTML, /Player caps could not be read\. Octo is restarting\./);
});

test('a playlist without a limit shows no limit, keeps none on save, and says how many it plays', async () => {
  const noLimit = { matchMode: 'all', rules: [{ field: 'year', op: 'gt', value: 2014 }], sort: 'title', order: 'asc' };
  assert.deepEqual(
    JSON.parse(JSON.stringify(SP.serializeRulesForApi(SP.normalizeRulesPayload(noLimit)))),
    noLimit,
    'the payload the server test saves',
  );
  assert.equal(SP.normalizeRulesPayload(noLimit).limit, null);

  const doc = makeMockDoc();
  const calls = [];
  const playlist = { id: 'sp_n', owner: 'brandon', name: 'Recent', comment: '', public: false, songCount: 2000, duration: 600, rules: noLimit };
  const api = async (url, opts = {}) => {
    calls.push({ url, method: opts.method || 'GET', body: opts.body ? JSON.parse(opts.body) : null });
    if (url === '/api/admin/smart-playlists' && !opts.method) return jsonResp({ playlists: [playlist] });
    if (url === '/api/admin/player-caps' && !opts.method) return jsonResp({ caps: [] });
    if (url === '/api/admin/smart-playlists/preview' && opts.method === 'POST') {
      return jsonResp({ total: 2450, plays: 2000, songs: [{ id: 's1', title: 'Midnight', artist: 'Boards', album: 'Geogaddi', duration: 245 }] });
    }
    if (url === '/api/admin/smart-playlists/sp_n' && opts.method === 'PUT') return jsonResp({ playlist });
    return jsonResp({ ok: true });
  };
  const ctrl = SP.mount({ document: doc, api, toast: () => {}, confirm: async () => true });
  await ctrl.refresh();
  assert.match(doc.map.get('sp-list-root').innerHTML, /No limit \(up to 2,000\)/);
  assert.match(doc.map.get('sp-list-root').innerHTML, /2,000 tracks/);

  ctrl.openEditor(playlist, true);
  assert.equal(doc.map.get('sp-limit').value, '', 'the field is empty, never 200');
  assert.equal(doc.map.get('sp-limit').placeholder, 'No limit (up to 2,000)');
  assert.equal(doc.map.get('sp-limit').disabled, false);

  await ctrl.runPreview();
  const previewCall = calls.find(c => c.url === '/api/admin/smart-playlists/preview');
  assert.deepEqual(previewCall.body.rules, noLimit);
  assert.equal(
    doc.map.get('sp-preview-summary').textContent,
    'Matches 2,450 tracks (showing first 1). It plays the first 2,000.',
  );

  doc.map.get('sp-form').dispatch('submit', { preventDefault() {} });
  const started = performance.now();
  while (!calls.some(c => c.method === 'PUT') && performance.now() - started < 2000) {
    await new Promise(resolve => setImmediate(resolve));
  }
  const put = calls.find(c => c.method === 'PUT');
  assert.ok(put, 'the save went out');
  assert.deepEqual(put.body.rules, noLimit);
  assert.equal('limit' in put.body.rules, false, 'no 200 is written back');

  ctrl.openEditor(null, false);
  assert.equal(doc.map.get('sp-limit').value, '200', 'a new playlist still starts at 200');
});
