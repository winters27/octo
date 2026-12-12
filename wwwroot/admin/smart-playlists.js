// Smart playlists visual rule editor and per-player bitrate caps for Octo's admin UI.
// Talks to /api/admin/smart-playlists/* and /api/admin/player-caps/*.
(function (root) {
  'use strict';

  const SP_API = '/api/admin/smart-playlists';
  const CAPS_API = '/api/admin/player-caps';
  const NO_ANSWER = 'Octo did not answer. Try again in a moment.';
  const DEFAULT_LIMIT = 200;
  const MAX_LIMIT = 2000;
  const NO_LIMIT = `No limit (up to ${fmtCount(MAX_LIMIT)})`;

  const FIELD_DEFS = [
    { key: 'loved', label: 'Loved', type: 'bool', defaultOp: 'is', defaultValue: true },
    { key: 'rating', label: 'Rating (0-5)', type: 'number', defaultOp: 'gte', defaultValue: 4, min: 0, max: 5, placeholder: '0 to 5' },
    { key: 'genre', label: 'Genre', type: 'text', defaultOp: 'contains', defaultValue: '', placeholder: 'e.g. Electronic' },
    { key: 'artist', label: 'Artist', type: 'text', defaultOp: 'contains', defaultValue: '', placeholder: 'e.g. Radiohead' },
    { key: 'album', label: 'Album', type: 'text', defaultOp: 'contains', defaultValue: '', placeholder: 'e.g. In Rainbows' },
    { key: 'title', label: 'Title', type: 'text', defaultOp: 'contains', defaultValue: '', placeholder: 'e.g. Live' },
    { key: 'year', label: 'Year', type: 'number', defaultOp: 'gte', defaultValue: 2020, min: 1900, max: 2100, placeholder: 'e.g. 2020' },
    { key: 'playCount', label: 'Play count', type: 'number', defaultOp: 'gte', defaultValue: 1, min: 0, max: 100000, placeholder: 'e.g. 5' },
    { key: 'bitRate', label: 'Bitrate (kbps)', type: 'number', defaultOp: 'gte', defaultValue: 320, min: 0, max: 10000, placeholder: 'e.g. 320' },
    { key: 'suffix', label: 'Format', type: 'text', defaultOp: 'is', defaultValue: 'flac', placeholder: 'e.g. flac, mp3' },
    { key: 'compilation', label: 'Compilation', type: 'bool', defaultOp: 'is', defaultValue: true },
  ];

  const OPS_BY_TYPE = {
    text: [
      { key: 'is', label: 'is' },
      { key: 'isNot', label: 'is not' },
      { key: 'contains', label: 'contains' },
      { key: 'notContains', label: 'does not contain' },
      { key: 'startsWith', label: 'starts with' },
    ],
    number: [
      { key: 'is', label: 'equals' },
      { key: 'isNot', label: 'does not equal' },
      { key: 'gt', label: 'greater than' },
      { key: 'gte', label: 'at least' },
      { key: 'lt', label: 'less than' },
      { key: 'lte', label: 'at most' },
    ],
    bool: [
      { key: 'is', label: 'is' },
      { key: 'isNot', label: 'is not' },
    ],
  };

  const SORT_FIELDS = [
    { key: 'title', label: 'Title' },
    { key: 'artist', label: 'Artist' },
    { key: 'album', label: 'Album' },
    { key: 'year', label: 'Year' },
    { key: 'created', label: 'Date added' },
    { key: 'rating', label: 'Rating' },
    { key: 'playCount', label: 'Play count' },
    { key: 'lastPlayed', label: 'Last played' },
    { key: 'random', label: 'Random' },
  ];

  const STARTER_PRESETS = [
    {
      key: 'loved',
      label: 'Loved tracks',
      name: 'Loved tracks',
      comment: 'All starred songs across your library.',
      public: false,
      rules: {
        matchMode: 'all',
        rules: [{ field: 'loved', op: 'is', value: true }],
        sort: 'lastPlayed',
        order: 'desc',
        limit: 200,
      },
    },
    {
      key: 'top-rated',
      label: 'Top rated (4+ stars)',
      name: 'Top rated',
      comment: 'Tracks rated 4 stars or higher.',
      public: false,
      rules: {
        matchMode: 'all',
        rules: [{ field: 'rating', op: 'gte', value: 4 }],
        sort: 'rating',
        order: 'desc',
        limit: 200,
      },
    },
    {
      key: 'lossless',
      label: 'Lossless FLAC',
      name: 'Lossless FLAC',
      comment: 'FLAC tracks sorted by newest additions.',
      public: true,
      rules: {
        matchMode: 'all',
        rules: [{ field: 'suffix', op: 'is', value: 'flac' }],
        sort: 'created',
        order: 'desc',
        limit: 200,
      },
    },
    {
      key: 'unplayed',
      label: 'Unplayed gems',
      name: 'Unplayed gems',
      comment: 'Tracks with zero plays, shuffled fresh.',
      public: false,
      rules: {
        matchMode: 'all',
        rules: [{ field: 'playCount', op: 'is', value: 0 }],
        sort: 'random',
        order: 'asc',
        limit: 100,
      },
    },
  ];

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fieldDef(key) {
    const lower = String(key || '').trim().toLowerCase();
    return FIELD_DEFS.find(f => f.key.toLowerCase() === lower) || FIELD_DEFS[0];
  }

  function opsForField(key) {
    return OPS_BY_TYPE[fieldDef(key).type] || OPS_BY_TYPE.text;
  }

  function opLabel(fieldKey, opKey) {
    const ops = opsForField(fieldKey);
    const lower = String(opKey || '').trim().toLowerCase();
    return (ops.find(o => o.key.toLowerCase() === lower) || ops[0]).label;
  }

  function sortLabel(sortKey) {
    const lower = String(sortKey || 'title').trim().toLowerCase();
    return (SORT_FIELDS.find(s => s.key.toLowerCase() === lower) || SORT_FIELDS[0]).label;
  }

  function formatDuration(totalSeconds) {
    const secs = Math.max(0, Math.floor(Number(totalSeconds) || 0));
    const hours = Math.floor(secs / 3600);
    const mins = Math.floor((secs % 3600) / 60);
    const rem = secs % 60;
    if (hours > 0) return `${hours}h ${mins}m`;
    return `${mins}:${String(rem).padStart(2, '0')}`;
  }

  function fmtCount(n) {
    const v = Math.max(0, Math.floor(Number(n) || 0));
    return String(v).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
  }

  function plural(count, singular, pluralWord = `${singular}s`) {
    return `${fmtCount(count)} ${count === 1 ? singular : pluralWord}`;
  }

  function normalizeRule(raw) {
    const def = fieldDef(raw?.field);
    const ops = OPS_BY_TYPE[def.type];
    const opLower = String(raw?.op || def.defaultOp).trim().toLowerCase();
    const matchedOp = ops.find(o => o.key.toLowerCase() === opLower) || ops.find(o => o.key === def.defaultOp) || ops[0];
    let value;
    if (def.type === 'bool') {
      if (typeof raw?.value === 'boolean') value = raw.value;
      else if (typeof raw?.value === 'string') value = raw.value.trim().toLowerCase() !== 'false' && raw.value.trim() !== '0';
      else if (typeof raw?.value === 'number') value = raw.value !== 0;
      else value = Boolean(def.defaultValue);
    } else if (def.type === 'number') {
      if (raw?.value === '' || raw?.value === null || raw?.value === undefined) {
        value = '';
      } else {
        const parsed = Number(raw.value);
        value = Number.isFinite(parsed) ? Math.trunc(parsed) : '';
      }
    } else {
      value = raw?.value === undefined || raw?.value === null ? '' : String(raw.value);
    }
    return { field: def.key, op: matchedOp.key, value };
  }

  // Top-level keys the editor reads; every other key is kept and sent back as it came.
  const TOP_LEVEL_KEYS = ['matchMode', 'rules', 'sort', 'order', 'limit', 'kept'];

  function cloneJson(value) {
    return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
  }

  function isPlainObject(value) {
    return value !== null && typeof value === 'object' && !Array.isArray(value);
  }

  function knownField(key) {
    const lower = String(key ?? '').trim().toLowerCase();
    return FIELD_DEFS.find(f => f.key.toLowerCase() === lower) || null;
  }

  // A rule this editor can show and save without changing what it matches: a known field, one of
  // that field's operators and a single value (a group, a range or an unknown field is not).
  function isEditableRule(raw) {
    if (!isPlainObject(raw) || Array.isArray(raw.rules)) return false;
    const def = knownField(raw.field);
    if (!def) return false;
    const opLower = String(raw.op ?? '').trim().toLowerCase();
    if (!OPS_BY_TYPE[def.type].some(o => o.key.toLowerCase() === opLower)) return false;
    const value = raw.value;
    if (value !== null && typeof value === 'object') return false;
    if (def.type === 'number' && typeof value === 'string' && value.trim() !== '' && !Number.isFinite(Number(value))) {
      return false;
    }
    return true;
  }

  function normalizeEntry(raw) {
    if (isPlainObject(raw) && Object.keys(raw).length === 1 && raw.kept !== undefined) {
      return { kept: cloneJson(raw.kept) };
    }
    if (isEditableRule(raw)) return normalizeRule(raw);
    return { kept: cloneJson(raw) };
  }

  // Plain words for a rule or group the editor keeps as it is.
  function describeKeptRule(entry) {
    if (!isPlainObject(entry)) return 'A rule set in the web player';
    if (Array.isArray(entry.rules)) {
      const any = String(entry.matchMode || 'all').trim().toLowerCase() === 'any';
      return `A group: ${any ? 'any' : 'all'} of ${plural(entry.rules.length, 'rule')}`;
    }
    const valueText = value => (isPlainObject(value) ? JSON.stringify(value) : String(value ?? ''));
    const value = Array.isArray(entry.value) ? entry.value.map(valueText).join(' and ') : valueText(entry.value);
    const text = [entry.field, entry.op, value].map(part => String(part ?? '').trim()).filter(Boolean).join(' ');
    return text || 'A rule set in the web player';
  }

  function hasKeptParts(rules) {
    return Array.isArray(rules) && rules.some(r => r && r.kept !== undefined);
  }

  function isForeignSort(sort) {
    if (Array.isArray(sort)) return sort.length > 0;
    if (sort === undefined || sort === null || sort === '') return false;
    if (typeof sort !== 'string') return true;
    const lower = sort.trim().toLowerCase();
    return !SORT_FIELDS.some(s => s.key.toLowerCase() === lower);
  }

  function isForeignLimit(raw) {
    const noLimit = raw?.limit === undefined || raw?.limit === null;
    return noLimit && raw?.limitPercent !== undefined && raw?.limitPercent !== null;
  }

  function extraKeys(raw) {
    if (!isPlainObject(raw)) return {};
    return Object.fromEntries(
      Object.entries(raw)
        .filter(([key]) => !TOP_LEVEL_KEYS.includes(key))
        .map(([key, value]) => [key, cloneJson(value)]),
    );
  }

  function normalizeRulesPayload(raw) {
    const mode = String(raw?.matchMode || 'all').trim().toLowerCase() === 'any' ? 'any' : 'all';
    const list = Array.isArray(raw?.rules) ? raw.rules.map(normalizeEntry) : [];
    const keptIn = isPlainObject(raw?.kept) ? raw.kept : null;
    const sortKept = keptIn ? Boolean(keptIn.sortKept) : isForeignSort(raw?.sort);
    const limitKept = keptIn ? Boolean(keptIn.limitKept) : isForeignLimit(raw);
    const kept = {
      sortKept,
      sort: sortKept ? cloneJson(keptIn ? keptIn.sort : raw.sort) : undefined,
      order: sortKept ? cloneJson(keptIn ? keptIn.order : raw?.order) : undefined,
      limitKept,
      extra: keptIn ? cloneJson(keptIn.extra || {}) : extraKeys(raw),
    };
    const sortLower = typeof raw?.sort === 'string' ? raw.sort.trim().toLowerCase() : 'title';
    const sortMatch = SORT_FIELDS.find(s => s.key.toLowerCase() === sortLower) || SORT_FIELDS[0];
    const order = String(raw?.order || 'asc').trim().toLowerCase() === 'desc' ? 'desc' : 'asc';
    const parsedLimit = Number(raw?.limit);
    const hasLimit = raw?.limit !== undefined && raw?.limit !== null && raw?.limit !== '';
    const limit = !limitKept && hasLimit && Number.isFinite(parsedLimit) && parsedLimit >= 1
      ? Math.min(MAX_LIMIT, Math.trunc(parsedLimit))
      : null;
    return {
      matchMode: mode,
      rules: list,
      sort: sortKept ? SORT_FIELDS[0].key : sortMatch.key,
      order: sortKept ? 'asc' : order,
      limit,
      kept,
    };
  }

  function validateDraft(draft, { requireName = true } = {}) {
    if (requireName && !String(draft?.name || '').trim()) {
      return { ok: false, error: 'Give this smart playlist a name.' };
    }
    const rules = draft?.rules;
    const mode = String(rules?.matchMode || 'all').trim().toLowerCase();
    if (mode !== 'all' && mode !== 'any') {
      return { ok: false, error: 'Choose whether tracks must match all rules or any rule.' };
    }
    const list = Array.isArray(rules?.rules) ? rules.rules : [];
    for (let i = 0; i < list.length; i += 1) {
      const r = list[i];
      if (r && r.kept !== undefined) continue;
      const def = fieldDef(r.field);
      if (def.type === 'number') {
        if (r.value === '' || r.value === null || r.value === undefined || !Number.isFinite(Number(r.value))) {
          return { ok: false, error: `Rule ${i + 1} (${def.label}) needs a whole number.` };
        }
      }
    }
    const noLimit = rules?.limit === null || rules?.limit === undefined;
    const limit = Number(rules?.limit);
    if (!rules?.kept?.limitKept && !noLimit && (!Number.isFinite(limit) || limit < 1 || limit > MAX_LIMIT)) {
      return { ok: false, error: `Max tracks must be between 1 and ${fmtCount(MAX_LIMIT)}, or left empty for no limit.` };
    }
    return { ok: true, error: '' };
  }

  function serializeRulesForApi(rules) {
    const norm = normalizeRulesPayload(rules);
    const out = { ...norm.kept.extra, matchMode: norm.matchMode };
    out.rules = norm.rules.map(r => {
      if (r.kept !== undefined) return cloneJson(r.kept);
      const def = fieldDef(r.field);
      if (def.type === 'number') return { field: def.key, op: r.op, value: Math.trunc(Number(r.value)) };
      if (def.type === 'bool') return { field: def.key, op: r.op, value: Boolean(r.value) };
      return { field: def.key, op: r.op, value: String(r.value ?? '') };
    });
    if (norm.kept.sortKept) {
      out.sort = cloneJson(norm.kept.sort);
      if (norm.kept.order !== undefined) out.order = cloneJson(norm.kept.order);
    } else {
      out.sort = norm.sort;
      out.order = norm.order;
    }
    if (!norm.kept.limitKept && norm.limit !== null) out.limit = norm.limit;
    return out;
  }

  function summarizeRuleChip(rule) {
    const def = fieldDef(rule.field);
    const op = opLabel(def.key, rule.op);
    const val = def.type === 'bool'
      ? (rule.value ? 'Yes' : 'No')
      : String(rule.value ?? '');
    return `${def.label} ${op} ${val}`;
  }

  function summarizeCap(cap) {
    const parts = [];
    const kbps = Number(cap?.maxBitRate || 0);
    parts.push(kbps > 0 ? `${kbps} kbps` : 'Original bitrate');
    if (cap?.format) parts.push(String(cap.format).toUpperCase());
    else parts.push('Auto format');
    return parts.join(' · ');
  }

  async function readError(response) {
    if (!response) return NO_ANSWER;
    const body = await response.json().catch(() => null);
    return body?.error || `Request failed (${response.status}).`;
  }

  function mount(deps) {
    const doc = deps.document;
    const api = deps.api;
    const toast = deps.toast || (() => {});
    const askConfirm = deps.confirm || (async () => true);
    const $ = id => doc.getElementById(id);

    const state = {
      playlists: [],
      caps: [],
      editingId: null,
      draft: null,
      preview: null,
      previewLoading: false,
    };

    function renderStats() {
      const box = $('sp-stats');
      if (!box) return;
      const totalTracks = state.playlists.reduce((acc, p) => acc + Math.max(0, Number(p.songCount) || 0), 0);
      box.innerHTML = [
        { label: 'Smart playlists', value: state.playlists.length },
        { label: 'Matched tracks', value: totalTracks.toLocaleString() },
        { label: 'Player bitrate caps', value: state.caps.length },
      ].map(s => (
        `<div class="sp-stat"><span class="sp-stat-label">${esc(s.label)}</span><span class="sp-stat-value">${esc(s.value)}</span></div>`
      )).join('');
    }

    function renderPlaylists() {
      const rootEl = $('sp-list-root');
      if (!rootEl) return;
      if (!state.playlists.length) {
        const presetBtns = STARTER_PRESETS.map(p => (
          `<button type="button" class="btn btn-ghost btn-sm" data-sp-preset="${esc(p.key)}">+ ${esc(p.label)}</button>`
        )).join('');
        rootEl.innerHTML = `
          <div class="sp-empty">
            <div class="sp-empty-title">No smart playlists yet</div>
            <div>Build rules over genres, ratings, hearts, years, formats, or play counts. Pick a starter below or start from scratch.</div>
            <div class="sp-preset-row">${presetBtns}</div>
          </div>`;
        return;
      }

      const items = state.playlists.map(pl => {
        const rulesObj = normalizeRulesPayload(pl.rules);
        const matchTag = rulesObj.matchMode === 'any' ? 'Any rule' : 'All rules';
        const sortTag = rulesObj.kept.sortKept
          ? 'Sort set in the web player'
          : rulesObj.sort === 'random'
            ? 'Random order'
            : `Sorted by ${sortLabel(rulesObj.sort)} (${rulesObj.order})`;
        const chips = rulesObj.rules.length
          ? rulesObj.rules.map(r => {
              if (r.kept !== undefined) {
                return `<span class="sp-rule-chip sp-rule-chip-kept">${esc(describeKeptRule(r.kept))}</span>`;
              }
              const def = fieldDef(r.field);
              const op = opLabel(def.key, r.op);
              const val = def.type === 'bool' ? (r.value ? 'Yes' : 'No') : String(r.value ?? '');
              return `<span class="sp-rule-chip"><strong>${esc(def.label)}</strong> ${esc(op)} <strong>${esc(val)}</strong></span>`;
            }).join('')
          : '<span class="sp-rule-chip">Matches all library tracks</span>';

        return `
          <li class="sp-row" data-sp-id="${esc(pl.id)}">
            <div class="sp-row-main">
              <div class="sp-row-head">
                <span class="sp-row-name">${esc(pl.name)}</span>
                <span class="sp-pill ${pl.public ? 'accent' : ''}">${pl.public ? 'Public' : 'Private'}</span>
                <span class="sp-pill">${esc(matchTag)}</span>
              </div>
              ${pl.comment ? `<div class="sp-row-comment">${esc(pl.comment)}</div>` : ''}
              <div class="sp-rule-chips">${chips}</div>
              <div class="sp-row-meta">
                <span>${esc(plural(Number(pl.songCount) || 0, 'track'))}</span>
                <span>${esc(formatDuration(pl.duration))}</span>
                <span>${esc(sortTag)}</span>
                <span>${rulesObj.kept.limitKept ? 'Limit set in the web player' : esc(rulesObj.limit === null ? NO_LIMIT : `Limit ${rulesObj.limit}`)}</span>
                ${pl.owner ? `<span>Owner: ${esc(pl.owner)}</span>` : ''}
              </div>
            </div>
            <div class="sp-row-actions">
              <button type="button" class="btn btn-ghost btn-sm" data-sp-action="edit" data-sp-id="${esc(pl.id)}">Edit</button>
              <button type="button" class="btn btn-danger btn-sm" data-sp-action="delete" data-sp-id="${esc(pl.id)}">Delete</button>
            </div>
          </li>`;
      }).join('');

      rootEl.innerHTML = `<ul class="sp-list">${items}</ul>`;
    }

    function renderCaps() {
      const listEl = $('sp-caps-list');
      if (!listEl) return;
      if (!state.caps.length) {
        listEl.innerHTML = '<div class="sp-caps-empty">No per-player caps configured. Apps receive original files unless they request transcoding or have a user bitrate limit.</div>';
        return;
      }
      const rows = state.caps.map(cap => `
        <li class="sp-cap-row">
          <div class="sp-cap-info">
            <div class="sp-cap-title">
              <span>${esc(cap.clientName)}</span>
              <span class="sp-pill accent">${esc(summarizeCap(cap))}</span>
            </div>
            <div class="sp-cap-meta">User: <code>${esc(cap.username)}</code></div>
          </div>
          <button type="button" class="btn btn-ghost btn-sm" data-cap-delete="1" data-cap-user="${esc(cap.username)}" data-cap-client="${esc(cap.clientName)}">Remove</button>
        </li>`).join('');
      listEl.innerHTML = `<ul class="sp-caps-list">${rows}</ul>`;
    }

    function renderRuleRows() {
      const container = $('sp-rules-rows');
      if (!container || !state.draft) return;
      const rules = state.draft.rules.rules;
      if (!rules.length) {
        container.innerHTML = '<div class="sp-rules-empty">No filter rules added yet. Without rules, this playlist matches your entire library up to the track limit.</div>';
        return;
      }
      container.innerHTML = rules.map((r, idx) => {
        if (r.kept !== undefined) {
          return `
          <div class="sp-rule-row sp-rule-kept" data-rule-row="${idx}">
            <span class="sp-kept-label">Web player rule</span>
            <span class="sp-kept-text">${esc(describeKeptRule(r.kept))}</span>
            <button type="button" class="btn btn-ghost btn-sm" data-rule-remove="${idx}" aria-label="Remove rule ${idx + 1}" title="Remove rule">Remove</button>
          </div>`;
        }
        const def = fieldDef(r.field);
        const fieldOpts = FIELD_DEFS.map(f => (
          `<option value="${esc(f.key)}"${f.key === def.key ? ' selected' : ''}>${esc(f.label)}</option>`
        )).join('');
        const opOpts = opsForField(def.key).map(o => (
          `<option value="${esc(o.key)}"${o.key === r.op ? ' selected' : ''}>${esc(o.label)}</option>`
        )).join('');

        let valueInput;
        if (def.type === 'bool') {
          const isTrue = Boolean(r.value);
          valueInput = `
            <select class="set-input" data-rule-idx="${idx}" data-rule-part="value" aria-label="Rule ${idx + 1} value">
              <option value="true"${isTrue ? ' selected' : ''}>Yes</option>
              <option value="false"${!isTrue ? ' selected' : ''}>No</option>
            </select>`;
        } else if (def.type === 'number') {
          const minAttr = def.min !== undefined ? ` min="${def.min}"` : '';
          const maxAttr = def.max !== undefined ? ` max="${def.max}"` : '';
          valueInput = `<input class="set-input" type="number" step="1"${minAttr}${maxAttr} data-rule-idx="${idx}" data-rule-part="value" value="${esc(r.value)}" placeholder="${esc(def.placeholder || '')}" aria-label="Rule ${idx + 1} value" />`;
        } else {
          valueInput = `<input class="set-input" type="text" data-rule-idx="${idx}" data-rule-part="value" value="${esc(r.value)}" placeholder="${esc(def.placeholder || '')}" aria-label="Rule ${idx + 1} value" />`;
        }

        return `
          <div class="sp-rule-row" data-rule-row="${idx}">
            <select class="set-input" data-rule-idx="${idx}" data-rule-part="field" aria-label="Rule ${idx + 1} field">${fieldOpts}</select>
            <select class="set-input" data-rule-idx="${idx}" data-rule-part="op" aria-label="Rule ${idx + 1} operator">${opOpts}</select>
            ${valueInput}
            <button type="button" class="btn btn-ghost btn-sm" data-rule-remove="${idx}" aria-label="Remove rule ${idx + 1}" title="Remove rule">Remove</button>
          </div>`;
      }).join('');
    }

    function renderPreview() {
      const summary = $('sp-preview-summary');
      const list = $('sp-preview-list');
      if (!summary || !list) return;

      if (state.previewLoading) {
        summary.textContent = 'Checking library…';
        list.innerHTML = '<div class="sp-preview-empty">Evaluating rules against your library…</div>';
        return;
      }

      if (!state.preview) {
        summary.textContent = 'Run preview to check matching tracks';
        list.innerHTML = '<div class="sp-preview-empty">Click "Preview tracks" to see how many songs match and inspect up to 50 sample tracks.</div>';
        return;
      }

      const total = Number(state.preview.total || 0);
      const plays = state.preview.plays === undefined || state.preview.plays === null ? total : Number(state.preview.plays);
      const songs = Array.isArray(state.preview.songs) ? state.preview.songs : [];
      if (total === 0) {
        summary.textContent = 'Matches 0 tracks';
        list.innerHTML = '<div class="sp-preview-empty">No tracks in your library match these rules right now.</div>';
        return;
      }

      const shownNote = Math.min(total, plays) > songs.length ? ` (showing first ${songs.length})` : '';
      const playsNote = plays < total ? `. It plays the first ${fmtCount(plays)}.` : '';
      summary.textContent = `Matches ${plural(total, 'track')}${shownNote}${playsNote}`;
      list.innerHTML = `<ul class="sp-preview-list">${songs.map(s => {
        const sub = [s.artist, s.album].filter(Boolean).join(' · ');
        const fmt = [s.suffix ? String(s.suffix).toUpperCase() : '', s.bitRate ? `${s.bitRate}k` : ''].filter(Boolean).join(' ');
        const rating = Number(s.userRating) > 0 ? `${'★'.repeat(Math.min(5, Number(s.userRating)))}` : '';
        return `
          <li class="sp-preview-track">
            <div class="sp-preview-track-info">
              <span class="sp-preview-track-title">${esc(s.title || 'Untitled')}</span>
              <span class="sp-preview-track-sub">${esc(sub || 'Unknown artist')}</span>
            </div>
            <div class="sp-preview-track-right">
              ${s.starred ? '<span class="sp-pill accent">Loved</span>' : ''}
              ${rating ? `<span>${esc(rating)}</span>` : ''}
              ${fmt ? `<span class="sp-pill">${esc(fmt)}</span>` : ''}
              <span>${esc(formatDuration(s.duration))}</span>
            </div>
          </li>`;
      }).join('')}</ul>`;
    }

    function syncSortOrderControl() {
      const sortEl = $('sp-sort');
      const orderEl = $('sp-order');
      if (sortEl && orderEl) {
        orderEl.disabled = sortEl.value === 'random' || Boolean(sortEl.disabled);
      }
    }

    function openEditor(playlistOrPreset, isExisting) {
      const modal = $('smart-playlist-modal');
      if (!modal) return;
      state.editingId = isExisting ? playlistOrPreset.id : null;
      state.preview = null;
      state.previewLoading = false;

      const base = playlistOrPreset || {
        name: '',
        comment: '',
        public: false,
        rules: {
          matchMode: 'all',
          rules: [{ field: 'loved', op: 'is', value: true }],
          sort: 'title',
          order: 'asc',
          limit: DEFAULT_LIMIT,
        },
      };

      state.draft = {
        name: base.name || '',
        comment: base.comment || '',
        public: Boolean(base.public),
        rules: normalizeRulesPayload(base.rules),
      };

      $('sp-modal-title').textContent = state.editingId ? `Edit ${state.draft.name}` : 'New smart playlist';
      $('sp-submit').textContent = state.editingId ? 'Save changes' : 'Create playlist';
      $('sp-name').value = state.draft.name;
      $('sp-comment').value = state.draft.comment;
      $('sp-public').checked = state.draft.public;
      $('sp-match-mode').value = state.draft.rules.matchMode;
      $('sp-sort').value = state.draft.rules.sort;
      $('sp-order').value = state.draft.rules.order;
      $('sp-limit').value = state.draft.rules.limit === null ? '' : String(state.draft.rules.limit);
      $('sp-error').textContent = '';
      const kept = state.draft.rules.kept;
      const sortEl = $('sp-sort');
      if (sortEl) sortEl.disabled = kept.sortKept;
      const limitEl = $('sp-limit');
      if (limitEl) {
        limitEl.disabled = kept.limitKept;
        if (kept.limitKept) limitEl.value = '';
        limitEl.placeholder = kept.limitKept ? '' : NO_LIMIT;
      }
      const keptNote = $('sp-kept-note');
      if (keptNote) {
        keptNote.hidden = !(kept.sortKept || kept.limitKept
          || hasKeptParts(state.draft.rules.rules) || Object.keys(kept.extra).length > 0);
      }

      syncSortOrderControl();
      renderRuleRows();
      renderPreview();
      modal.hidden = false;
      $('sp-name')?.focus();
    }

    function closeEditor() {
      const modal = $('smart-playlist-modal');
      if (modal) modal.hidden = true;
      state.editingId = null;
      state.draft = null;
      state.preview = null;
      state.previewLoading = false;
    }

    function readDraftFromInputs() {
      if (!state.draft) return null;
      state.draft.name = $('sp-name')?.value || '';
      state.draft.comment = $('sp-comment')?.value || '';
      state.draft.public = Boolean($('sp-public')?.checked);
      state.draft.rules.matchMode = $('sp-match-mode')?.value === 'any' ? 'any' : 'all';
      const kept = state.draft.rules.kept;
      if (!kept?.sortKept) {
        state.draft.rules.sort = $('sp-sort')?.value || 'title';
        state.draft.rules.order = $('sp-order')?.value === 'desc' ? 'desc' : 'asc';
      }
      if (!kept?.limitKept) {
        const typed = String($('sp-limit')?.value ?? '').trim();
        state.draft.rules.limit = typed === '' ? null : Number(typed);
      }
      return state.draft;
    }

    async function runPreview() {
      const draft = readDraftFromInputs();
      if (!draft) return;
      const errEl = $('sp-error');
      const check = validateDraft(draft, { requireName: false });
      if (!check.ok) {
        if (errEl) errEl.textContent = check.error;
        return;
      }
      if (errEl) errEl.textContent = '';
      state.previewLoading = true;
      renderPreview();
      const resp = await api(`${SP_API}/preview`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ rules: serializeRulesForApi(draft.rules) }),
      }).catch(() => null);
      state.previewLoading = false;
      if (!resp || !resp.ok) {
        state.preview = null;
        renderPreview();
        if (errEl) errEl.textContent = await readError(resp);
        return;
      }
      state.preview = await resp.json().catch(() => ({ total: 0, songs: [] }));
      renderPreview();
    }

    async function saveDraft(event) {
      event?.preventDefault();
      const draft = readDraftFromInputs();
      if (!draft) return;
      const errEl = $('sp-error');
      const check = validateDraft(draft, { requireName: true });
      if (!check.ok) {
        if (errEl) errEl.textContent = check.error;
        return;
      }
      if (errEl) errEl.textContent = '';

      const payload = {
        name: draft.name.trim(),
        comment: draft.comment.trim(),
        public: Boolean(draft.public),
        rules: serializeRulesForApi(draft.rules),
      };

      const isEdit = Boolean(state.editingId);
      const url = isEdit ? `${SP_API}/${encodeURIComponent(state.editingId)}` : SP_API;
      const resp = await api(url, {
        method: isEdit ? 'PUT' : 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      }).catch(() => null);

      if (!resp || !resp.ok) {
        if (errEl) errEl.textContent = await readError(resp);
        return;
      }
      closeEditor();
      toast(isEdit ? 'Smart playlist updated.' : 'Smart playlist created.');
      await refresh();
    }

    async function deletePlaylist(id) {
      const pl = state.playlists.find(p => p.id === id);
      if (!pl) return;
      const ok = await askConfirm(
        `Delete smart playlist "${pl.name}"?`,
        'Apps will stop showing this playlist immediately. Your music files are untouched.',
      );
      if (!ok) return;
      const resp = await api(`${SP_API}/${encodeURIComponent(id)}`, { method: 'DELETE' }).catch(() => null);
      if (!resp || !resp.ok) {
        toast(await readError(resp), 'error');
        return;
      }
      toast(`Deleted "${pl.name}".`);
      await refresh();
    }

    async function saveCap(event) {
      event?.preventDefault();
      const errEl = $('sp-cap-error');
      const username = ($('sp-cap-user')?.value || '').trim();
      const clientName = ($('sp-cap-client')?.value || '').trim();
      const maxBitRate = Number($('sp-cap-bitrate')?.value || 0);
      const format = ($('sp-cap-format')?.value || '').trim();

      if (!username || !clientName) {
        if (errEl) {
          errEl.textContent = 'Enter both a username and a player app name.';
          errEl.hidden = false;
        }
        return;
      }
      if (!Number.isFinite(maxBitRate) || maxBitRate < 0) {
        if (errEl) {
          errEl.textContent = 'Max bitrate must be 0 (unlimited) or a positive number.';
          errEl.hidden = false;
        }
        return;
      }
      if (errEl) { errEl.textContent = ''; errEl.hidden = true; }

      const resp = await api(CAPS_API, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          username,
          clientName,
          maxBitRate: Math.trunc(maxBitRate),
          format,
        }),
      }).catch(() => null);

      if (!resp || !resp.ok) {
        if (errEl) {
          errEl.textContent = await readError(resp);
          errEl.hidden = false;
        }
        return;
      }

      if ($('sp-cap-client')) $('sp-cap-client').value = '';
      toast(`Saved cap for ${clientName}.`);
      await refreshCaps();
    }

    async function removeCap(username, clientName) {
      const resp = await api(
        `${CAPS_API}/${encodeURIComponent(username)}/${encodeURIComponent(clientName)}`,
        { method: 'DELETE' },
      ).catch(() => null);
      if (!resp || !resp.ok) {
        toast(await readError(resp), 'error');
        return;
      }
      toast(`Removed cap for ${clientName}.`);
      await refreshCaps();
    }

    // The caps alone, for the Users pane in Octo mode and after a cap changes.
    async function refreshCaps() {
      const capsResp = await api(CAPS_API).catch(() => null);
      if (capsResp?.ok) {
        const body = await capsResp.json().catch(() => ({}));
        state.caps = Array.isArray(body.caps) ? body.caps : [];
        renderStats();
        renderCaps();
      } else {
        const listEl = $('sp-caps-list');
        if (listEl) listEl.innerHTML = `<div class="sp-caps-empty">Player caps could not be read. ${esc(await readError(capsResp))}</div>`;
      }
      return state.caps;
    }

    async function refresh() {
      const [plResp, capsResp] = await Promise.all([
        api(SP_API).catch(() => null),
        api(CAPS_API).catch(() => null),
      ]);

      if (plResp?.ok) {
        const body = await plResp.json().catch(() => ({}));
        state.playlists = Array.isArray(body.playlists) ? body.playlists : [];
      } else {
        const rootEl = $('sp-list-root');
        if (rootEl) {
          rootEl.innerHTML = `<div class="sp-empty"><div class="sp-empty-title">Could not load smart playlists</div><div>${esc(await readError(plResp))}</div></div>`;
        }
      }

      if (capsResp?.ok) {
        const body = await capsResp.json().catch(() => ({}));
        state.caps = Array.isArray(body.caps) ? body.caps : [];
      }

      renderStats();
      if (plResp?.ok) renderPlaylists();
      renderCaps();
      return { playlists: state.playlists, caps: state.caps };
    }

    // Event bindings
    $('sp-add-btn')?.addEventListener('click', () => openEditor(null, false));
    $('sp-refresh')?.addEventListener('click', () => refresh());

    $('sp-list-root')?.addEventListener('click', event => {
      const presetBtn = event.target.closest('[data-sp-preset]');
      if (presetBtn) {
        const preset = STARTER_PRESETS.find(p => p.key === presetBtn.dataset.spPreset);
        if (preset) openEditor(preset, false);
        return;
      }
      const actionBtn = event.target.closest('[data-sp-action]');
      if (!actionBtn) return;
      const id = actionBtn.dataset.spId;
      if (actionBtn.dataset.spAction === 'edit') {
        const pl = state.playlists.find(p => p.id === id);
        if (pl) openEditor(pl, true);
      } else if (actionBtn.dataset.spAction === 'delete') {
        deletePlaylist(id);
      }
    });

    $('sp-caps-list')?.addEventListener('click', event => {
      const btn = event.target.closest('[data-cap-delete]');
      if (!btn) return;
      removeCap(btn.dataset.capUser, btn.dataset.capClient);
    });

    $('sp-cap-form')?.addEventListener('submit', saveCap);

    $('sp-add-rule')?.addEventListener('click', () => {
      if (!state.draft) return;
      state.draft.rules.rules.push({ field: 'genre', op: 'contains', value: '' });
      renderRuleRows();
    });

    $('sp-rules-rows')?.addEventListener('change', event => {
      const el = event.target;
      if (!state.draft || el.dataset.ruleIdx === undefined) return;
      const idx = Number(el.dataset.ruleIdx);
      const rule = state.draft.rules.rules[idx];
      if (!rule || rule.kept !== undefined) return;
      const part = el.dataset.rulePart;
      if (part === 'field') {
        const nextDef = fieldDef(el.value);
        rule.field = nextDef.key;
        rule.op = nextDef.defaultOp;
        rule.value = nextDef.defaultValue;
        renderRuleRows();
      } else if (part === 'op') {
        rule.op = el.value;
      } else if (part === 'value') {
        const def = fieldDef(rule.field);
        if (def.type === 'bool') rule.value = el.value === 'true';
        else if (def.type === 'number') rule.value = el.value === '' ? '' : Math.trunc(Number(el.value));
        else rule.value = el.value;
      }
    });

    $('sp-rules-rows')?.addEventListener('input', event => {
      const el = event.target;
      if (!state.draft || el.dataset.ruleIdx === undefined || el.dataset.rulePart !== 'value') return;
      const idx = Number(el.dataset.ruleIdx);
      const rule = state.draft.rules.rules[idx];
      if (!rule || rule.kept !== undefined) return;
      const def = fieldDef(rule.field);
      if (def.type === 'number') rule.value = el.value === '' ? '' : Number(el.value);
      else if (def.type === 'text') rule.value = el.value;
    });

    $('sp-rules-rows')?.addEventListener('click', event => {
      const btn = event.target.closest('[data-rule-remove]');
      if (!btn || !state.draft) return;
      const idx = Number(btn.dataset.ruleRemove);
      state.draft.rules.rules.splice(idx, 1);
      renderRuleRows();
    });

    $('sp-sort')?.addEventListener('change', syncSortOrderControl);
    $('sp-preview-btn')?.addEventListener('click', () => runPreview());
    $('sp-cancel')?.addEventListener('click', () => closeEditor());
    $('sp-form')?.addEventListener('submit', saveDraft);
    $('smart-playlist-modal')?.addEventListener('click', event => {
      if (event.target === $('smart-playlist-modal')) closeEditor();
    });

    return {
      refresh,
      refreshCaps,
      openEditor,
      closeEditor,
      runPreview,
      getState: () => state,
    };
  }

  root.OctoSmartPlaylists = {
    FIELD_DEFS,
    OPS_BY_TYPE,
    SORT_FIELDS,
    STARTER_PRESETS,
    fieldDef,
    opsForField,
    opLabel,
    sortLabel,
    formatDuration,
    normalizeRule,
    normalizeRulesPayload,
    isEditableRule,
    describeKeptRule,
    validateDraft,
    serializeRulesForApi,
    summarizeRuleChip,
    summarizeCap,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
