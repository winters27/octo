// Library tools: the smart playlist builder. A sheet with a sticky footer (Save, Cancel):
// name, rule rows with nested groups, sort and limit, and a preview that follows the rules.
(function (root) {
  'use strict';

  const SORT_FIELDS = [
    ['title', 'Title'], ['artist', 'Artist'], ['albumartist', 'Album artist'], ['album', 'Album'],
    ['year', 'Year'], ['added', 'Added'], ['duration', 'Length'], ['rating', 'Rating'],
    ['playcount', 'Plays'], ['lastplayed', 'Last played'], ['loved', 'Loved'],
  ];
  const DEBOUNCE_MS = 400;

  function clone(v) {
    return v === undefined ? undefined : JSON.parse(JSON.stringify(v));
  }

  function createSmartBuilder(deps) {
    const core = root.OctoManageCore;
    const { doc, win, api, host, esc, toast, isAdmin, playlists, onClose, onOpenChange, confirmAsk } = deps;
    const setT = deps.timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const clearT = deps.timers?.clearTimeout || (id => clearTimeout(id));

    let el = null;
    let s = null;
    let previewTimer = null;
    let previewCtl = null;
    let previewSeq = 0;
    let lastFocus = null;

    function fresh() {
      return {
        id: '',
        name: '',
        rules: { matchMode: 'all', rules: [core.newRule()], sort: [{ field: 'title', order: 'asc' }] },
        loading: false,
        error: '',
        saveError: '',
        saving: false,
        dirty: false,
        total: null,
        plays: null,
        items: [],
        previewError: '',
        unfinished: null,
        nameMissing: false,
        previewBusy: false,
        seeing: false,
      };
    }

    // ── Opening and closing ─────────────────────────────────────────
    async function open({ id = 'new', draft = null } = {}) {
      if (!el) {
        lastFocus = doc.activeElement;
        el = doc.createElement('div');
        el.className = 'm-sheet-backdrop';
        el.addEventListener('click', onClick);
        el.addEventListener('input', onInput);
        el.addEventListener('change', onChange);
        el.addEventListener('keydown', onKeydown);
        el.addEventListener('submit', ev => { ev.preventDefault(); save(); });
        host.appendChild(el);
      }
      s = fresh();
      if (draft) {
        s.rules = { ...s.rules, ...clone(draft), sort: clone(draft.sort) || s.rules.sort };
        s.dirty = true;
      }
      if (onOpenChange) onOpenChange();
      if (id && id !== 'new') {
        // An answer for a builder that was closed or opened again since is dropped
        const mine = s;
        s.id = String(id);
        s.loading = true;
        render();
        el.querySelector('[data-m-smart-cancel]')?.focus();
        try {
          const pl = await api.getSmart(s.id);
          if (!el || s !== mine) return;
          s.name = String(pl?.name || '');
          const rules = pl?.rules && typeof pl.rules === 'object' ? pl.rules : { matchMode: 'all', rules: [] };
          if (!Array.isArray(rules.rules)) rules.rules = [];
          s.rules = rules;
          s.loading = false;
        } catch (err) {
          if (!el || s !== mine) return;
          s.loading = false;
          s.error = err?.code === 70 ? 'This smart playlist is gone.' : core.errorWords(err);
        }
      }
      render();
      schedulePreview(0);
      (el.querySelector('[data-m-smart-name]') || el.querySelector('[data-m-smart-cancel]'))?.focus();
    }

    async function close({ saved = false, ask = true } = {}) {
      if (!el) return true;
      if (ask && s?.dirty && !saved) {
        const choice = await confirmAsk('Save this smart playlist?', 'Your rules are not saved yet.', [
          { id: 'save', label: 'Save', primary: true },
          { id: 'discard', label: 'Discard' },
          { id: 'keep', label: 'Keep editing' },
        ], 'keep');
        if (choice === 'keep') return false;
        if (choice === 'save') return save();
      }
      teardown();
      if (onClose) onClose({ saved });
      return true;
    }

    function teardown() {
      if (previewTimer !== null) clearT(previewTimer);
      previewTimer = null;
      if (previewCtl) previewCtl.abort();
      previewCtl = null;
      previewSeq += 1;
      if (el) el.remove();
      el = null;
      s = null;
      if (onOpenChange) onOpenChange();
      if (lastFocus && typeof lastFocus.focus === 'function' && doc.contains?.(lastFocus)) {
        try { lastFocus.focus(); } catch { /* ignore */ }
      }
    }

    // ── Tree helpers ────────────────────────────────────────────────
    function nodeAt(path) {
      let node = s.rules;
      for (const i of path) node = node.rules[i];
      return node;
    }

    function parsePath(text) {
      return String(text || '').split('.').filter(Boolean).map(Number);
    }

    function parentOf(path) {
      return { group: nodeAt(path.slice(0, -1)), index: path[path.length - 1] };
    }

    // ── Rendering ───────────────────────────────────────────────────
    function fieldOptions(selected) {
      const admin = isAdmin();
      const current = String(selected || '');
      const tagSelected = current.startsWith('tag:');
      return core.FIELDS.filter(f => !f.admin || admin).map(f => {
        const on = f.custom ? tagSelected : f.field === current;
        return `<option value="${esc(f.field)}"${on ? ' selected' : ''}>${esc(f.label)}</option>`;
      }).join('');
    }

    function valueHtml(rule, type, pathText) {
      const op = rule.op;
      if (core.NO_VALUE_OPS.has(op)) return '';
      const attr = `data-m-rule-value="${pathText}"`;
      if (type === 'bool') {
        return `<select class="settings-select m-rule-input" ${attr} aria-label="Value"><option value="true"${rule.value !== false ? ' selected' : ''}>Yes</option><option value="false"${rule.value === false ? ' selected' : ''}>No</option></select>`;
      }
      if (type === 'playlist') {
        const own = (playlists() || []).filter(p => String(p.id) !== s.id);
        return `<select class="settings-select m-rule-input" ${attr} aria-label="Playlist">
          <option value="">Choose a playlist</option>
          ${own.map(p => `<option value="${esc(p.id)}"${String(rule.value) === String(p.id) ? ' selected' : ''}>${esc(p.name)}</option>`).join('')}
        </select>`;
      }
      const inputType = type === 'date' && (op === 'before' || op === 'after' || op === 'between') ? 'date' : (type === 'number' || op === 'inthelast' || op === 'notinthelast' ? 'number' : 'text');
      if (op === 'between') {
        const pair = Array.isArray(rule.value) ? rule.value : ['', ''];
        return `<span class="m-rule-pair">
          <input type="${inputType}" class="m-rule-input" ${attr} data-m-rule-pos="0" value="${esc(pair[0] ?? '')}" aria-label="From" />
          <span class="m-quiet">and</span>
          <input type="${inputType}" class="m-rule-input" ${attr} data-m-rule-pos="1" value="${esc(pair[1] ?? '')}" aria-label="To" />
        </span>`;
      }
      return `<input type="${inputType}" class="m-rule-input" ${attr} value="${esc(rule.value ?? '')}" aria-label="Value" />`;
    }

    function ruleHtml(rule, path) {
      const pathText = path.join('.');
      if (!core.isEditableRule(rule, isAdmin())) {
        return `<div class="m-rule is-fixed" data-m-node="${pathText}">
          <code class="m-rule-fixed">${esc(JSON.stringify(rule))}</code>
          <p class="m-field-note">${esc(core.WORDS.unknownRule)}</p>
          <button type="button" class="icon-btn icon-btn-sm" data-m-rule-remove="${pathText}" aria-label="Remove this rule"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button>
        </div>`;
      }
      const info = core.fieldInfo(rule.field, isAdmin());
      const ops = core.OPS[info.type];
      const tagName = String(rule.field).startsWith('tag:') ? String(rule.field).slice(4) : '';
      return `<div class="m-rule" data-m-node="${pathText}">
        <select class="settings-select m-rule-input" data-m-rule-field="${pathText}" aria-label="Field">${fieldOptions(rule.field)}</select>
        ${info.custom ? `<input type="text" class="m-rule-input m-rule-tag" data-m-rule-tag="${pathText}" value="${esc(tagName)}" placeholder="tag name" aria-label="Tag name" pattern="[a-z0-9_]+" />` : ''}
        <select class="settings-select m-rule-input" data-m-rule-op="${pathText}" aria-label="Condition">${ops.map(op => `<option value="${op}"${op === rule.op ? ' selected' : ''}>${esc(core.OP_LABELS[op])}</option>`).join('')}</select>
        ${valueHtml(rule, info.type, pathText)}
        <button type="button" class="icon-btn icon-btn-sm m-rule-x" data-m-rule-remove="${pathText}" aria-label="Remove this rule"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button>
      </div>`;
    }

    // The top group is depth 0; "Add a group" stops at the deepest level the server keeps
    function groupHtml(group, path, depth) {
      const pathText = path.join('.');
      const children = (group.rules || []).map((child, i) => (core.isGroup(child)
        ? groupHtml(child, path.concat(i), depth + 1)
        : ruleHtml(child, path.concat(i)))).join('');
      const mode = group.matchMode === 'any' ? 'any' : 'all';
      const head = depth === 0
        ? `<div class="m-group-head">Songs that match <select class="settings-select m-inline-select" data-m-group-mode="${pathText}" aria-label="Match"><option value="all"${mode === 'all' ? ' selected' : ''}>all</option><option value="any"${mode === 'any' ? ' selected' : ''}>any</option></select> of these rules</div>`
        : `<div class="m-group-head">Match <select class="settings-select m-inline-select" data-m-group-mode="${pathText}" aria-label="Match"><option value="all"${mode === 'all' ? ' selected' : ''}>all</option><option value="any"${mode === 'any' ? ' selected' : ''}>any</option></select> of these
            <button type="button" class="icon-btn icon-btn-sm m-rule-x" data-m-rule-remove="${pathText}" aria-label="Remove this group"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button></div>`;
      return `<div class="m-group${depth > 0 ? ' is-nested' : ''}" data-m-node="${pathText}">
        ${head}
        <div class="m-group-rules">${children}</div>
        <div class="m-group-adds">
          <button type="button" class="btn btn-sm" data-m-add-rule="${pathText}"><svg class="ic" aria-hidden="true"><use href="#pi-plus"/></svg>Add a rule</button>
          ${depth < core.RULES_MAX_DEPTH ? `<button type="button" class="btn btn-ghost btn-sm" data-m-add-group="${pathText}">Add a group</button>` : ''}
        </div>
      </div>`;
    }

    function sortHtml() {
      const sorts = Array.isArray(s.rules.sort) ? s.rules.sort : [];
      const known = new Set(SORT_FIELDS.map(([f]) => f));
      const rows = sorts.map((entry, i) => {
        if (!known.has(entry.field)) {
          return `<div class="m-sort-row is-fixed"><code class="m-rule-fixed">${esc(JSON.stringify(entry))}</code><button type="button" class="icon-btn icon-btn-sm" data-m-sort-remove="${i}" aria-label="Remove this sort"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button></div>`;
        }
        return `<div class="m-sort-row">
          <select class="settings-select m-rule-input" data-m-sort-field="${i}" aria-label="Sort by">${SORT_FIELDS.map(([f, label]) => `<option value="${f}"${f === entry.field ? ' selected' : ''}>${esc(label)}</option>`).join('')}</select>
          <select class="settings-select m-rule-input" data-m-sort-order="${i}" aria-label="Order"><option value="asc"${entry.order !== 'desc' ? ' selected' : ''}>Ascending</option><option value="desc"${entry.order === 'desc' ? ' selected' : ''}>Descending</option></select>
          ${sorts.length > 1 ? `<button type="button" class="icon-btn icon-btn-sm m-rule-x" data-m-sort-remove="${i}" aria-label="Remove this sort"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button>` : ''}
        </div>`;
      }).join('');
      const limitOn = Number(s.rules.limit) > 0 || Number(s.rules.limitPercent) > 0;
      const unit = Number(s.rules.limitPercent) > 0 ? 'percent' : 'songs';
      const amount = unit === 'percent' ? s.rules.limitPercent : s.rules.limit;
      return `
        <section class="m-smart-group" aria-labelledby="m-smart-sort-h">
          <h3 class="m-insp-h" id="m-smart-sort-h">Order and size</h3>
          ${rows}
          ${sorts.length < 3 ? '<button type="button" class="btn btn-ghost btn-sm" data-m-sort-add>Add another sort</button>' : ''}
          <div class="m-limit-row">
            <label class="m-limit-toggle"><input type="checkbox" data-m-limit-on${limitOn ? ' checked' : ''} /> Limit to</label>
            <input type="number" min="1" class="m-rule-input m-limit-amount" data-m-limit-amount value="${esc(limitOn ? amount : '')}"${limitOn ? '' : ' disabled'} aria-label="Limit" />
            <select class="settings-select m-rule-input" data-m-limit-unit${limitOn ? '' : ' disabled'} aria-label="Limit unit"><option value="songs"${unit === 'songs' ? ' selected' : ''}>songs</option><option value="percent"${unit === 'percent' ? ' selected' : ''}>percent</option></select>
          </div>
          <p class="m-field-note" data-m-limit-line>${s.total === null ? '' : esc(core.smartLimitLine(s.total, s.plays))}</p>
        </section>`;
    }

    function previewHtml() {
      if (s.unfinished) return `<p class="m-insp-note">${esc(typeWords(s.unfinished))}</p>`;
      if (s.previewError) return `<p class="m-insp-error" role="alert">${esc(s.previewError)}</p>`;
      if (s.total === null) return '<div class="m-preview-loading" role="status"><span class="sk-line"></span><span class="sk-line short"></span><span class="sk-line"></span><span class="sr-only">Loading</span></div>';
      if (!s.items.length) return '<p class="m-insp-note">No songs match these rules yet.</p>';
      return `<ol class="m-preview-list">${s.items.map(item => `<li><span class="m-preview-title">${esc(item.title || item.name || '')}</span><span class="m-quiet">${esc(item.artist || '')}</span></li>`).join('')}</ol>`;
    }

    function typeWords(path) {
      const info = core.fieldInfo(nodeAt(path)?.field, isAdmin());
      return info?.type === 'playlist' ? 'Choose a playlist to see its songs.' : 'Type a value to see the songs.';
    }

    function phoneCountHtml() {
      if (s.unfinished) return `<span>${esc(typeWords(s.unfinished))}</span>`;
      if (s.total === null) return '<span></span>';
      return `<span>${esc(core.smartCountShort(s.total))}</span><button type="button" class="m-link" data-m-smart-see>See them</button>`;
    }

    function render() {
      if (!el || !s) return;
      if (s.unfinished) s.unfinished = core.unfinishedRule(s.rules);
      const editing = Boolean(s.id);
      const title = editing ? 'Edit smart playlist' : 'New smart playlist';
      const countShort = s.total === null ? '' : core.smartCountShort(s.total);
      el.innerHTML = `
        <form class="m-sheet m-smart${s.seeing ? ' is-seeing' : ''}" role="dialog" aria-modal="true" aria-labelledby="m-smart-title" novalidate>
          <header class="m-sheet-head">
            <h2 class="m-sheet-title" id="m-smart-title">${esc(title)}</h2>
            <button type="button" class="icon-btn icon-btn-sm" data-m-smart-cancel aria-label="Close"><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button>
          </header>
          ${s.loading ? '<div class="m-sheet-body"><div class="m-preview-loading" role="status"><span class="sk-line"></span><span class="sk-line short"></span><span class="sr-only">Loading</span></div></div>' : s.error ? `<div class="m-sheet-body"><p class="m-insp-error" role="alert">${esc(s.error)}</p></div>` : `
          <div class="m-sheet-body">
            <div class="m-smart-rules" data-m-smart-rules>
              <label class="field m-smart-name"><span>Name</span><input type="text" data-m-smart-name value="${esc(s.name)}" maxlength="200" autocomplete="off"${s.nameMissing ? ' aria-invalid="true" aria-describedby="m-smart-status"' : ''} /></label>
              ${groupHtml(s.rules, [], 0)}
              ${sortHtml()}
              <div class="m-phone-count">${phoneCountHtml()}</div>
            </div>
            <aside class="m-smart-preview" aria-label="Songs that match" aria-live="polite"${s.previewBusy ? ' aria-busy="true"' : ''}>
              <div class="m-smart-preview-head">
                <button type="button" class="icon-btn icon-btn-sm m-phone-only" data-m-smart-back aria-label="Back to the rules"><svg class="ic" aria-hidden="true"><use href="#pi-back"/></svg></button>
                <span class="m-smart-count">${esc(countShort)}</span>
              </div>
              ${previewHtml()}
            </aside>
          </div>
          <div class="m-more-cue" aria-hidden="true">More below</div>`}
          <footer class="m-sheet-foot">
            ${editing && !s.loading && !s.error ? '<button type="button" class="btn btn-danger btn-sm" data-m-smart-delete>Delete</button>' : ''}
            <span class="m-sheet-status" id="m-smart-status" role="status">${esc(s.saveError)}</span>
            <button type="button" class="btn btn-ghost" data-m-smart-cancel>Cancel</button>
            <button type="submit" class="btn btn-primary"${s.saving || s.loading || s.error ? ' disabled' : ''}>Save</button>
          </footer>
        </form>`;
      const body = el.querySelector('.m-smart-rules');
      if (body) {
        body.addEventListener('scroll', syncCue, { passive: true });
        syncCue();
      }
    }

    function syncCue() {
      const body = el?.querySelector('.m-smart-rules');
      const sheet = el?.querySelector('.m-sheet');
      if (!body || !sheet) return;
      sheet.classList.toggle('has-more', body.scrollTop + body.clientHeight < body.scrollHeight - 8);
    }

    function rerender() {
      const active = doc.activeElement;
      const sel = active?.getAttribute ? ['data-m-rule-value', 'data-m-rule-field', 'data-m-rule-op', 'data-m-rule-tag', 'data-m-smart-name', 'data-m-limit-amount']
        .map(a => (active.hasAttribute(a) ? `[${a}="${active.getAttribute(a)}"]${active.dataset.mRulePos ? `[data-m-rule-pos="${active.dataset.mRulePos}"]` : ''}` : '')).find(Boolean) : '';
      const body = el?.querySelector('.m-smart-rules');
      const scroll = body ? body.scrollTop : 0;
      render();
      const nextBody = el?.querySelector('.m-smart-rules');
      if (nextBody) nextBody.scrollTop = scroll;
      if (sel) el.querySelector(sel)?.focus();
    }

    function seeSongs(on) {
      s.seeing = on;
      rerender();
      el.querySelector(on ? '[data-m-smart-back]' : '[data-m-smart-see]')?.focus();
      if (onOpenChange) onOpenChange();
    }

    // ── Preview ─────────────────────────────────────────────────────
    function setPreviewBusy(busy) {
      if (!s) return;
      s.previewBusy = Boolean(busy);
      const box = el?.querySelector('.m-smart-preview');
      if (!box) return;
      if (s.previewBusy) box.setAttribute?.('aria-busy', 'true');
      else box.removeAttribute?.('aria-busy');
    }

    function schedulePreview(delay = DEBOUNCE_MS) {
      if (previewTimer !== null) clearT(previewTimer);
      previewSeq += 1;
      if (previewCtl) {
        previewCtl.abort();
        previewCtl = null;
      }
      setPreviewBusy(true);
      previewTimer = setT(runPreview, delay);
    }

    async function runPreview() {
      previewTimer = null;
      if (!s || s.loading || s.error) {
        setPreviewBusy(false);
        return;
      }
      s.unfinished = core.unfinishedRule(s.rules);
      const problem = s.unfinished ? '' : core.validateRules(s.rules);
      if (problem || s.unfinished) {
        s.previewError = problem;
        s.total = null;
        setPreviewBusy(false);
        refreshPreview();
        return;
      }
      const mine = ++previewSeq;
      if (previewCtl) previewCtl.abort();
      previewCtl = typeof AbortController !== 'undefined' ? new AbortController() : null;
      setPreviewBusy(true);
      try {
        const page = await api.previewSmart({ rules: s.rules }, { signal: previewCtl ? previewCtl.signal : null });
        if (!s || mine !== previewSeq) return;
        s.total = page.total === null ? page.items.length : page.total;
        s.plays = page.plays === null ? s.total : page.plays;
        s.items = page.items.slice(0, 100);
        s.previewError = '';
      } catch (err) {
        if (!s || mine !== previewSeq) return;
        if (err?.aborted) {
          setPreviewBusy(false);
          return;
        }
        s.previewError = core.errorWords(err);
      }
      setPreviewBusy(false);
      refreshPreview();
    }

    function refreshPreview() {
      if (!el || !s) return;
      const box = el.querySelector('.m-smart-preview');
      const countShort = s.total === null ? '' : core.smartCountShort(s.total);
      if (box) {
        const back = box.querySelector('[data-m-smart-back]')?.outerHTML || '';
        box.innerHTML = `<div class="m-smart-preview-head">${back}<span class="m-smart-count">${esc(countShort)}</span></div>${previewHtml()}`;
      }
      const line = el.querySelector('[data-m-limit-line]');
      if (line) line.textContent = s.total === null ? '' : core.smartLimitLine(s.total, s.plays);
      const phone = el.querySelector('.m-phone-count');
      if (phone) phone.innerHTML = phoneCountHtml();
    }

    function changed(structural) {
      s.dirty = true;
      s.saveError = '';
      if (structural) rerender();
      schedulePreview();
    }

    // ── Events ──────────────────────────────────────────────────────
    function setRuleValue(t) {
      const path = parsePath(t.dataset.mRuleValue);
      const rule = nodeAt(path);
      const info = core.fieldInfo(rule.field, isAdmin());
      let v = t.value;
      if (info.type === 'bool') v = v === 'true';
      else if (info.type === 'number' || rule.op === 'inthelast' || rule.op === 'notinthelast') v = v === '' ? '' : Number(v);
      if (rule.op === 'between') {
        const pair = Array.isArray(rule.value) ? rule.value.slice() : ['', ''];
        pair[Number(t.dataset.mRulePos) || 0] = v;
        rule.value = pair;
      } else {
        rule.value = v;
      }
    }

    function onInput(ev) {
      const t = ev.target;
      if (t.dataset.mSmartName !== undefined) {
        s.name = t.value;
        s.dirty = true;
        if (s.saveError && s.name.trim()) {
          s.saveError = '';
          s.nameMissing = false;
          t.removeAttribute('aria-invalid');
          const status = el.querySelector('.m-sheet-status');
          if (status) status.textContent = '';
        }
        return;
      }
      if (t.dataset.mRuleValue !== undefined) {
        setRuleValue(t);
        changed(false);
        return;
      }
      if (t.dataset.mRuleTag !== undefined) {
        const rule = nodeAt(parsePath(t.dataset.mRuleTag));
        const name = t.value.toLowerCase().replace(/[^a-z0-9_]/g, '');
        if (name !== t.value) t.value = name;
        rule.field = `tag:${name}`;
        if (name) changed(false);
        return;
      }
      if (t.dataset.mLimitAmount !== undefined) {
        const unit = el.querySelector('[data-m-limit-unit]')?.value || 'songs';
        applyLimit(true, unit, t.value);
        changed(false);
      }
    }

    function applyLimit(on, unit, amount) {
      core.setSmartLimit(s.rules, on, unit, amount);
    }

    function onChange(ev) {
      const t = ev.target;
      if (t.dataset.mRuleField !== undefined) {
        const rule = nodeAt(parsePath(t.dataset.mRuleField));
        rule.field = t.value;
        const info = core.fieldInfo(rule.field, isAdmin());
        rule.op = core.OPS[info.type][0];
        const v = core.defaultValueFor(info.type, rule.op);
        if (v === undefined) delete rule.value; else rule.value = v;
        changed(true);
        return;
      }
      if (t.dataset.mRuleOp !== undefined) {
        const rule = nodeAt(parsePath(t.dataset.mRuleOp));
        const info = core.fieldInfo(rule.field, isAdmin());
        // A count of days never carries over to a date, and a date never to a count of days
        const days = op => op === 'inthelast' || op === 'notinthelast';
        const before = rule.op;
        rule.op = t.value;
        const v = core.defaultValueFor(info.type, rule.op);
        if (v === undefined) delete rule.value;
        else if (rule.op === 'between' || !Object.prototype.hasOwnProperty.call(rule, 'value') || Array.isArray(rule.value) || days(rule.op) || days(before)) rule.value = v;
        changed(true);
        return;
      }
      if (t.dataset.mRuleValue !== undefined) {
        setRuleValue(t);
        changed(false);
        return;
      }
      if (t.dataset.mGroupMode !== undefined) {
        nodeAt(parsePath(t.dataset.mGroupMode)).matchMode = t.value === 'any' ? 'any' : 'all';
        changed(false);
        return;
      }
      if (t.dataset.mSortField !== undefined) {
        s.rules.sort[Number(t.dataset.mSortField)].field = t.value;
        changed(false);
        return;
      }
      if (t.dataset.mSortOrder !== undefined) {
        s.rules.sort[Number(t.dataset.mSortOrder)].order = t.value === 'desc' ? 'desc' : 'asc';
        changed(false);
        return;
      }
      if (t.dataset.mLimitOn !== undefined || t.dataset.mLimitUnit !== undefined) {
        const on = el.querySelector('[data-m-limit-on]')?.checked;
        const unit = el.querySelector('[data-m-limit-unit]')?.value || 'songs';
        const amount = el.querySelector('[data-m-limit-amount]')?.value || (on ? '100' : '');
        applyLimit(Boolean(on), unit, amount);
        changed(true);
      }
    }

    async function onClick(ev) {
      const t = ev.target;
      if (t === el) { close(); return; }
      if (t.closest('[data-m-smart-cancel]')) { close(); return; }
      if (t.closest('[data-m-smart-see]')) { seeSongs(true); return; }
      if (t.closest('[data-m-smart-back]')) { seeSongs(false); return; }
      if (t.closest('[data-m-smart-delete]')) { remove(); return; }
      const addRule = t.closest('[data-m-add-rule]');
      if (addRule) {
        nodeAt(parsePath(addRule.dataset.mAddRule)).rules.push(core.newRule());
        changed(true);
        const rows = el.querySelectorAll(`[data-m-node="${addRule.dataset.mAddRule}"] > .m-group-rules > .m-rule`);
        rows[rows.length - 1]?.querySelector('select')?.focus();
        return;
      }
      const addGroup = t.closest('[data-m-add-group]');
      if (addGroup) {
        nodeAt(parsePath(addGroup.dataset.mAddGroup)).rules.push({ matchMode: 'any', rules: [core.newRule()] });
        changed(true);
        return;
      }
      const rm = t.closest('[data-m-rule-remove]');
      if (rm) {
        const { group, index } = parentOf(parsePath(rm.dataset.mRuleRemove));
        group.rules.splice(index, 1);
        changed(true);
        return;
      }
      if (t.closest('[data-m-sort-add]')) {
        if (!Array.isArray(s.rules.sort)) s.rules.sort = [];
        s.rules.sort.push({ field: 'artist', order: 'asc' });
        changed(true);
        return;
      }
      const sortRm = t.closest('[data-m-sort-remove]');
      if (sortRm) {
        s.rules.sort.splice(Number(sortRm.dataset.mSortRemove), 1);
        changed(true);
      }
    }

    function onKeydown(ev) {
      if (ev.key !== 'Tab' || !el) return;
      const list = Array.from(el.querySelectorAll('button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled])'))
        .filter(n => n.offsetParent !== null);
      if (!list.length) return;
      const first = list[0];
      const last = list[list.length - 1];
      if (ev.shiftKey && doc.activeElement === first) {
        ev.preventDefault();
        last.focus();
      } else if (!ev.shiftKey && doc.activeElement === last) {
        ev.preventDefault();
        first.focus();
      }
    }

    // ── Save and delete ─────────────────────────────────────────────
    async function save() {
      if (!s || s.saving || s.loading || s.error) return false;
      const name = String(s.name || '').trim();
      if (!name) {
        s.saveError = 'Give this playlist a name.';
        s.nameMissing = true;
        rerender();
        el.querySelector('[data-m-smart-name]')?.focus();
        return false;
      }
      const unfinished = core.unfinishedRule(s.rules);
      if (unfinished) {
        s.saveError = 'One rule has no value yet. Fill it in or remove it.';
        rerender();
        el.querySelector(`[data-m-rule-value="${unfinished.join('.')}"]`)?.focus();
        return false;
      }
      const problem = core.validateRules(s.rules);
      if (problem) {
        s.saveError = problem;
        rerender();
        return false;
      }
      s.saving = true;
      s.saveError = '';
      rerender();
      try {
        const params = { name, rules: s.rules };
        if (s.id) params.id = s.id;
        await api.saveSmart(params);
        toast(`Saved ${name}.`);
        teardown();
        if (onClose) onClose({ saved: true });
        return true;
      } catch (err) {
        if (!s) return false;
        s.saving = false;
        s.saveError = core.errorWords(err);
        rerender();
        return false;
      }
    }

    async function remove() {
      if (!s?.id) return;
      const name = String(s.name || '').trim() || 'this smart playlist';
      const choice = await confirmAsk(`Delete ${name}?`, 'It goes away for everyone who can see it.', [
        { id: 'go', label: 'Delete', danger: true },
        { id: 'cancel', label: 'Cancel' },
      ], 'cancel');
      if (choice !== 'go' || !s) return;
      try {
        await api.deleteSmart(s.id);
        toast(`Deleted ${name}.`);
        teardown();
        if (onClose) onClose({ saved: true });
      } catch (err) {
        if (!s) return;
        s.saveError = core.errorWords(err);
        rerender();
      }
    }

    return {
      open,
      close,
      isOpen: () => Boolean(el),
      hasUnsaved: () => Boolean(s?.dirty),
      handleEscape: () => {
        if (!el) return false;
        if (s?.seeing) {
          seeSongs(false);
          return true;
        }
        close();
        return true;
      },
      isSeeing: () => Boolean(el && s?.seeing),
      contains: node => Boolean(el && node && el.contains(node)),
      destroy: () => teardown(),
    };
  }

  root.OctoManageSmart = { createSmartBuilder };
})(typeof window !== 'undefined' ? window : globalThis);
