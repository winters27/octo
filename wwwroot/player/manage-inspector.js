// Library tools: the inspector (tags, file facts, cover, artist image, versions, history,
// lookup) plus the merge and split dialogs. Docked beside the list at 1100 px and wider, a
// full-height sheet below that. It mounts in its own host outside the app shell.
(function (root) {
  'use strict';

  const DOCK_MIN = 1100;
  const MIXED = { mixed: true };
  const KNOWN_LIMIT = 50;

  const TAG_FIELDS = {
    song: [
      { key: 'title', label: 'Title' },
      { key: 'artist', label: 'Artist', multi: true },
      { key: 'albumartist', label: 'Album artist', multi: true },
      { key: 'album', label: 'Album' },
      { key: 'track', label: 'Track', num: true, half: true },
      { key: 'disc', label: 'Disc', num: true, half: true },
      { key: 'year', label: 'Year', num: true, half: true },
      { key: 'originaldate', label: 'Original date', half: true, date: true },
      { key: 'genre', label: 'Genre', multi: true },
      { key: 'composer', label: 'Composer', multi: true },
      { key: 'lyricist', label: 'Lyricist', multi: true, more: true },
      { key: 'bpm', label: 'BPM', num: true, half: true, more: true },
      { key: 'explicitstatus', label: 'Explicit', half: true, more: true, options: [['', 'Not set'], ['explicit', 'Explicit'], ['clean', 'Clean']] },
      { key: 'compilation', label: 'Part of a compilation', bool: true, more: true },
      { key: 'label', label: 'Label', more: true },
      { key: 'isrc', label: 'ISRC', more: true },
      { key: 'comment', label: 'Comment', area: true, more: true },
    ],
    album: [
      { key: 'album', label: 'Album' },
      { key: 'albumartist', label: 'Album artist', multi: true },
      { key: 'year', label: 'Year', num: true, half: true },
      { key: 'originaldate', label: 'Original date', half: true, date: true },
      { key: 'genre', label: 'Genre', multi: true },
      { key: 'compilation', label: 'Part of a compilation', bool: true },
      { key: 'label', label: 'Label', more: true },
    ],
  };

  const LYRICS_SOURCES = {
    embedded: 'In the file',
    sidecar: 'In a file beside it',
    folder: "In the album's lyrics folder",
  };

  function same(a, b) {
    return JSON.stringify(a) === JSON.stringify(b);
  }

  function tagValue(field, raw) {
    if (field.multi) {
      if (Array.isArray(raw)) return raw.map(v => String(v)).filter(Boolean);
      return raw === undefined || raw === null || raw === '' ? [] : [String(raw)];
    }
    if (field.bool) return raw === true || raw === 'true' || raw === 1 || raw === '1';
    return raw === undefined || raw === null ? '' : String(raw);
  }

  function createInspector(deps) {
    const core = root.OctoManageCore;
    const {
      doc, win, api, host, esc, toast, announce, coverArtUrl, fmtTime,
      openModal, closeModal, onRunStarted, onOpenChange, confirmAsk, isAdmin,
    } = deps;
    const setT = deps.timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const clearT = deps.timers?.clearTimeout || (id => clearTimeout(id));

    let el = null;
    let target = null;
    let items = [];
    let base = {};
    let changes = {};
    let loading = false;
    let loadGen = 0;
    let loadCtl = null;
    let saving = false;
    let message = '';
    let cover = { mode: 'idle', file: null, url: '', width: 0, height: 0, error: '', candidates: [], busy: false };
    let lookup = { state: 'idle', candidates: [], error: '' };
    let lastFocus = null;
    let unloadWired = false;
    // One number per opened target: an answer that lands after the inspector closed or moved
    // to other songs is dropped. Reads started for a target abort when it goes.
    let session = 0;
    let readCtl = null;
    // The part of the inspector the person asked for (Fix cover, Look up), shown once loaded
    let pendingFocus = '';
    let syncFocused = false;

    const docked = () => (win?.innerWidth || 0) >= DOCK_MIN;
    const fields = () => TAG_FIELDS[target?.kind] || [];
    const changeCount = () => Object.keys(changes).length;
    const nounsOf = kind => (kind === 'album' ? ['album', 'albums'] : kind === 'artist' ? ['artist', 'artists'] : ['song', 'songs']);

    function endSession() {
      session += 1;
      if (readCtl) readCtl.abort();
      readCtl = null;
    }

    function readSignal() {
      if (!readCtl && typeof AbortController !== 'undefined') readCtl = new AbortController();
      return readCtl ? readCtl.signal : null;
    }

    function freeCoverUrl() {
      if (cover.url && win?.URL?.revokeObjectURL) win.URL.revokeObjectURL(cover.url);
    }

    function onBeforeUnload(ev) {
      if (!changeCount()) return;
      ev.preventDefault();
      ev.returnValue = '';
    }

    function wireUnload(on) {
      if (!win?.addEventListener) return;
      if (on && !unloadWired) win.addEventListener('beforeunload', onBeforeUnload);
      if (!on && unloadWired) win.removeEventListener('beforeunload', onBeforeUnload);
      unloadWired = on;
    }

    function setLayout() {
      if (!el) return;
      const isDock = docked();
      el.classList.toggle('is-docked', isDock);
      el.classList.toggle('is-sheet', !isDock);
      el.setAttribute('aria-modal', isDock ? 'false' : 'true');
      // As a sheet, the host is the dimmed page behind it: it takes the clicks there
      if (host?.classList) host.classList.toggle('is-sheet-open', !isDock);
      doc.body.classList.toggle('inspector-open', isDock);
      if (onOpenChange) onOpenChange();
    }

    function onResize() {
      if (el) setLayout();
    }

    // A click on the dimmed page behind the sheet closes it (asking first when changed)
    function onHostClick(ev) {
      if (el && ev.target === host && !docked()) close();
    }

    // ── Opening and closing ─────────────────────────────────────────
    function open(next) {
      if (changeCount() && target && !same(next.selection, target.selection)) {
        ask().then(choice => {
          if (choice === 'keep') return;
          if (choice === 'save') save().then(ok => { if (ok) open(next); });
          else {
            changes = {};
            open(next);
          }
        });
        return;
      }
      endSession();
      freeCoverUrl();
      target = { ...next };
      changes = {};
      message = '';
      // The first frame shows the loading lines; load() fills the fields
      loading = true;
      items = [];
      base = {};
      pendingFocus = String(next.focus || '');
      cover = { mode: 'idle', file: null, url: '', width: 0, height: 0, error: '', candidates: [], busy: false };
      lookup = { state: 'idle', candidates: [], error: '' };
      if (!el) {
        lastFocus = doc.activeElement;
        el = doc.createElement('aside');
        el.className = 'm-inspector';
        el.setAttribute('role', 'dialog');
        el.setAttribute('aria-labelledby', 'm-insp-title');
        el.addEventListener('click', onClick);
        el.addEventListener('input', onInput);
        el.addEventListener('change', onChange);
        el.addEventListener('keydown', onKeydown);
        el.addEventListener('paste', onPaste);
        el.addEventListener('dragover', onDragOver);
        el.addEventListener('drop', onDrop);
        host.appendChild(el);
        if (host.addEventListener) host.addEventListener('click', onHostClick);
        if (win?.addEventListener) win.addEventListener('resize', onResize);
      }
      setLayout();
      syncFocused = false;
      render();
      load();
      if (loading || !syncFocused) {
        const first = el.querySelector('[data-m-insp-close]');
        if (first) first.focus();
      }
    }

    // Follows a new selection while nothing is changed; once a field changes, the songs are
    // fixed until the change is saved or discarded.
    function follow(next) {
      if (!el || changeCount()) return;
      open(next);
    }

    async function close() {
      if (!el) return true;
      if (changeCount()) {
        const choice = await ask();
        if (choice === 'keep') return false;
        if (choice === 'save' && !(await save())) return false;
      }
      teardown();
      if (lastFocus && typeof lastFocus.focus === 'function' && doc.contains?.(lastFocus)) {
        try { lastFocus.focus(); } catch { /* ignore */ }
      }
      return true;
    }

    function teardown() {
      loadGen += 1;
      if (loadCtl) loadCtl.abort();
      loadCtl = null;
      endSession();
      freeCoverUrl();
      cover = { mode: 'idle', file: null, url: '', width: 0, height: 0, error: '', candidates: [], busy: false };
      if (el) {
        el.remove();
        el = null;
      }
      if (host?.removeEventListener) host.removeEventListener('click', onHostClick);
      if (host?.classList) host.classList.remove('is-sheet-open');
      if (win?.removeEventListener) win.removeEventListener('resize', onResize);
      target = null;
      items = [];
      changes = {};
      pendingFocus = '';
      wireUnload(false);
      doc.body.classList.remove('inspector-open');
      if (onOpenChange) onOpenChange();
    }

    // Save, Discard or Keep editing
    function ask() {
      const n = changeCount();
      const count = target?.count || 1;
      const [one, many] = nounsOf(target?.kind);
      const body = `You changed ${core.plural(n, 'field', 'fields')} on ${core.plural(count, one, many)}.`;
      return confirmAsk('Save your changes?', body, [
        { id: 'save', label: 'Save', primary: true },
        { id: 'discard', label: 'Discard' },
        { id: 'keep', label: 'Keep editing' },
      ], 'keep');
    }

    // ── Loading ─────────────────────────────────────────────────────
    async function load() {
      const gen = ++loadGen;
      if (loadCtl) loadCtl.abort();
      loadCtl = typeof AbortController !== 'undefined' ? new AbortController() : null;
      const signal = loadCtl ? loadCtl.signal : null;
      if (target.kind === 'artist') {
        loading = false;
        items = Array.isArray(target.items) ? target.items.slice() : [];
        base = {};
        render();
        syncFocused = revealFocus();
        return;
      }
      loading = true;
      items = [];
      base = {};
      render();
      const ids = target.ids.slice(0, KNOWN_LIMIT);
      const out = [];
      let failure = '';
      let next = 0;
      const worker = async () => {
        while (next < ids.length) {
          const id = ids[next];
          next += 1;
          try {
            const item = await api.item(id, target.kind, { signal });
            if (item) out.push(item);
          } catch (err) {
            if (!err?.aborted && !failure) failure = core.errorWords(err);
          }
        }
      };
      await Promise.all([worker(), worker(), worker(), worker()]);
      if (gen !== loadGen || !el) return;
      loading = false;
      items = out;
      if (target.selection?.mode === 'ids') {
        const stamps = { ...(target.selection.stamps || {}) };
        for (const item of items) if (item.stamp) stamps[String(item.id)] = item.stamp;
        target.selection = { ...target.selection, stamps };
      }
      base = computeBase();
      if (!items.length && failure) message = failure;
      render();
      revealFocus();
    }

    // Fix cover, Look up and Edit tags open on their own part: it scrolls into view and its
    // first control takes focus. Once per open.
    function revealFocus() {
      const want = pendingFocus;
      pendingFocus = '';
      if (!want || !el) return false;
      const at = {
        cover: '[data-m-cover-drop]',
        picture: '[data-m-cover-drop]',
        lookup: '[data-m-lookup]',
        edit: '[data-m-field], [data-m-token-in]',
        tags: '[data-m-field], [data-m-token-in]',
      }[want];
      const control = at ? el.querySelector(at) : null;
      if (!control) return false;
      const section = typeof control.closest === 'function' ? (control.closest('.m-insp-group') || control) : control;
      if (typeof section.scrollIntoView === 'function') section.scrollIntoView({ block: 'start' });
      if (typeof control.focus === 'function') control.focus({ preventScroll: true });
      return true;
    }

    function computeBase() {
      const out = {};
      const allKnown = items.length >= (target?.count || 0);
      for (const field of fields()) {
        const values = items.map(item => tagValue(field, item.tags ? item.tags[field.key] : undefined));
        if (!values.length) {
          out[field.key] = MIXED;
          continue;
        }
        const firstValue = values[0];
        out[field.key] = allKnown && values.every(v => same(v, firstValue)) ? firstValue : MIXED;
      }
      return out;
    }

    // A change just ended. The stamps this selection held may be stale, so they go; the songs
    // read again bring new ones, and the rest are sent without one.
    function refresh() {
      if (!el || !target) return;
      if (target.selection?.mode === 'ids') target.selection = { ...target.selection, stamps: {} };
      if (!changeCount()) load();
    }

    // ── Rendering ───────────────────────────────────────────────────
    function titleText() {
      const one = items.length === 1 && target.count === 1 ? items[0] : null;
      const loaded = target.items?.[0];
      if (target.count === 1) return String(one?.tags?.title || one?.title || one?.name || loaded?.title || loaded?.name || '');
      const noun = target.kind === 'album' ? 'albums' : target.kind === 'artist' ? 'artists' : 'songs';
      return `${core.fmtCount(target.count)} ${noun}`;
    }

    function eyebrow() {
      const noun = { song: 'Song', album: 'Album', artist: 'Artist' }[target.kind] || 'Song';
      return target.count === 1 ? noun : `${noun}s selected`;
    }

    function render() {
      if (!el || !target) return;
      const writableBanner = writableHtml();
      const sections = [];
      // While the songs are read there are no values yet, so only the loading lines show
      if (loading) {
        // nothing to draw below the head
      } else if (target.kind === 'artist') {
        sections.push(imageZoneHtml(true));
        if (target.count === 1) sections.push(factsHtml());
      } else {
        sections.push(coverZoneHtml());
        sections.push(tagsHtml());
        if (target.count === 1) {
          sections.push(factsHtml());
          sections.push(versionsHtml());
          sections.push(historyHtml());
        }
        sections.push(lookupHtml());
      }
      const n = changeCount();
      el.innerHTML = `
        <header class="m-insp-head">
          <div class="m-insp-titles">
            <div class="m-insp-eyebrow">${esc(eyebrow())}</div>
            <h2 class="m-insp-title" id="m-insp-title">${esc(titleText())}</h2>
          </div>
          <button type="button" class="icon-btn icon-btn-sm m-insp-close" data-m-insp-close aria-label="Close">
            <svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg>
          </button>
        </header>
        <div class="m-insp-body" data-m-insp-body>
          ${loading ? '<div class="m-insp-loading" role="status"><span class="sk-line"></span><span class="sk-line short"></span><span class="sr-only">Loading</span></div>' : ''}
          ${message ? `<p class="m-insp-error" role="alert">${esc(message)}</p>` : ''}
          ${writableBanner}
          ${loading ? '' : sections.join('')}
        </div>
        <div class="m-more-cue" aria-hidden="true">More below</div>
        ${target.kind === 'artist' ? '' : `
        <footer class="m-insp-foot">
          <span class="m-insp-status" role="status">${saving ? 'Sending your changes...' : (n ? esc(`${core.plural(n, 'change', 'changes')} not saved`) : '')}</span>
          <button type="button" class="btn btn-ghost btn-sm" data-m-insp-discard${n ? '' : ' disabled'}>Discard</button>
          <button type="button" class="btn btn-primary btn-sm" data-m-insp-save${n && !saving ? '' : ' disabled'}>Save</button>
        </footer>`}`;
      fitTitle(el.querySelector('.m-insp-title'));
      const body = el.querySelector('[data-m-insp-body]');
      if (body) {
        body.addEventListener('scroll', syncMoreCue, { passive: true });
        syncMoreCue();
      }
      wireUnload(n > 0);
    }

    function syncMoreCue() {
      const body = el?.querySelector('[data-m-insp-body]');
      if (!body) return;
      el.classList.toggle('has-more', body.scrollTop + body.clientHeight < body.scrollHeight - 8);
    }

    // The title stays whole on one line, stepping down in size, and wraps only at the floor
    function fitTitle(h) {
      if (!h || !h.clientWidth || typeof getComputedStyle !== 'function') return;
      h.style.fontSize = '';
      h.style.whiteSpace = 'nowrap';
      let size = parseFloat(getComputedStyle(h).fontSize) || 22;
      while (h.scrollWidth > h.clientWidth + 1 && size > 16) {
        size -= 1;
        h.style.fontSize = `${size}px`;
      }
      if (h.scrollWidth > h.clientWidth + 1) h.style.whiteSpace = 'normal';
    }

    function writableHtml() {
      const blocked = items.filter(i => i.writable === false);
      if (!blocked.length) return '';
      const why = blocked[0].writableWhy || blocked[0].why || '';
      const text = blocked.length === items.length
        ? why
        : `${core.fmtCount(blocked.length)} of these songs can't be changed. ${why}`;
      return `<p class="m-insp-note is-warn" role="note">${esc(text)}</p>`;
    }

    function allBlocked() {
      return items.length > 0 && items.every(i => i.writable === false);
    }

    // A field not read yet is empty, never undefined
    function current(field) {
      if (Object.prototype.hasOwnProperty.call(changes, field.key)) return changes[field.key];
      return base[field.key] === undefined ? tagValue(field, undefined) : base[field.key];
    }

    function yearOnly(field) {
      return field.key === 'originaldate' && items.some(i => Array.isArray(i.yearOnly) && i.yearOnly.includes('originaldate'));
    }

    function fieldHtml(field) {
      const value = current(field);
      const mixed = value === MIXED;
      const changed = Object.prototype.hasOwnProperty.call(changes, field.key);
      const id = `m-f-${field.key}`;
      const disabled = allBlocked() ? ' disabled' : '';
      const mixedChip = mixed
        ? `<span class="m-mixed">Mixed</span><button type="button" class="m-link" data-m-clear="${field.key}"${disabled}>Clear for all</button>`
        : '';
      const cleared = changed && value === '';
      let control;
      if (field.bool) {
        control = `<input type="checkbox" class="m-check-input" id="${id}" data-m-field="${field.key}"${value === true ? ' checked' : ''}${disabled} />`;
      } else if (field.options) {
        control = `<select class="settings-select m-select" id="${id}" data-m-field="${field.key}"${disabled}>
          ${mixed ? '<option value="" selected>Keep each one as it is</option>' : ''}
          ${field.options.map(([v, label]) => `<option value="${esc(v)}"${!mixed && value === v ? ' selected' : ''}>${esc(label)}</option>`).join('')}
        </select>`;
      } else if (field.multi) {
        const tokens = mixed || cleared ? [] : value;
        control = `<div class="m-tokens" data-m-tokens="${field.key}">
          ${tokens.map((t, i) => `<span class="m-token">${esc(t)}<button type="button" data-m-token-x="${field.key}" data-m-token-i="${i}" aria-label="Remove ${esc(t)}"${disabled}><svg class="ic" aria-hidden="true"><use href="#pi-close"/></svg></button></span>`).join('')}
          <input type="text" id="${id}" data-m-token-in="${field.key}" placeholder="${mixed ? 'Keep each one as it is' : (cleared ? 'Cleared when you save' : 'Add')}" autocomplete="off"${disabled} />
        </div>`;
      } else if (field.area) {
        control = `<textarea id="${id}" data-m-field="${field.key}" rows="3" placeholder="${mixed ? 'Keep each one as it is' : (cleared ? 'Cleared when you save' : '')}"${disabled}>${esc(mixed ? '' : value)}</textarea>`;
      } else {
        const isYear = yearOnly(field);
        const mode = field.num || isYear ? ' inputmode="numeric"' : '';
        control = `<input type="text"${mode} id="${id}" data-m-field="${field.key}" value="${esc(mixed ? '' : value)}" placeholder="${mixed ? 'Keep each one as it is' : (cleared ? 'Cleared when you save' : (isYear ? 'Year' : ''))}" autocomplete="off"${disabled} />`;
      }
      return `
        <div class="m-field${field.half ? ' is-half' : ''}${changed ? ' is-changed' : ''}${field.bool ? ' is-bool' : ''}">
          <div class="m-field-label"><label for="${id}">${esc(field.label)}</label>${mixedChip}</div>
          ${control}
          ${yearOnly(field) ? `<p class="m-field-note">${esc(core.WORDS.yearOnly)}</p>` : ''}
        </div>`;
    }

    function tagsHtml() {
      const all = fields();
      if (!all.length) return '';
      const main = all.filter(f => !f.more);
      const more = all.filter(f => f.more);
      const moreChanged = more.some(f => Object.prototype.hasOwnProperty.call(changes, f.key));
      return `
        <section class="m-insp-group" aria-labelledby="m-insp-tags">
          <h3 class="m-insp-h" id="m-insp-tags">Tags</h3>
          <div class="m-fields">${main.map(fieldHtml).join('')}</div>
          ${more.length ? `
          <details class="m-disclosure"${moreChanged ? ' open' : ''}>
            <summary>More fields</summary>
            <div class="m-fields">${more.map(fieldHtml).join('')}</div>
          </details>` : ''}
        </section>`;
    }

    function coverIdFor() {
      if (target.kind === 'album') return target.count === 1 ? String(target.ids[0]) : '';
      const albumIds = new Set((target.items || []).map(i => i.albumId).filter(Boolean));
      if (albumIds.size === 1 && (target.items || []).length === target.count) return String([...albumIds][0]);
      return '';
    }

    function coverArtFor() {
      const first = target.items?.[0];
      return first?.coverArt || items[0]?.coverArt || '';
    }

    function coverZoneHtml() {
      const id = coverIdFor();
      if (!id) {
        return `<section class="m-insp-group"><h3 class="m-insp-h">Cover</h3><p class="m-insp-note">These songs are on different albums. Open one album to change its cover.</p></section>`;
      }
      return zoneHtml({ title: 'Cover', art: coverArtFor(), canFind: true, removeLabel: 'Remove cover', source: items[0]?.coverSource || '' });
    }

    function imageZoneHtml() {
      if (target.count !== 1) {
        return '<section class="m-insp-group"><h3 class="m-insp-h">Picture</h3><p class="m-insp-note">Choose one artist to change their picture.</p></section>';
      }
      return zoneHtml({ title: 'Picture', art: target.items?.[0]?.coverArt || '', canFind: false, removeLabel: 'Remove picture', source: '' });
    }

    function zoneHtml({ title, art, canFind, removeLabel, source }) {
      const busy = cover.busy ? ' aria-busy="true"' : '';
      let inner;
      if (cover.mode === 'preview') {
        inner = `
          <div class="m-cover-frame"><img src="${esc(cover.url)}" alt="The picture you chose" /></div>
          <p class="m-cover-size">${esc(`${cover.width} × ${cover.height}`)}</p>
          <div class="m-cover-actions">
            <button type="button" class="btn btn-primary btn-sm" data-m-cover-use${cover.busy ? ' disabled' : ''}>Use this picture</button>
            <button type="button" class="btn btn-ghost btn-sm" data-m-cover-cancel>Cancel</button>
          </div>`;
      } else if (cover.mode === 'candidates') {
        inner = `
          <div class="m-cands" role="list">
            ${cover.candidates.length ? cover.candidates.map(c => `
              <button type="button" class="m-cand" role="listitem" data-m-cand="${esc(c.token)}"${cover.busy ? ' disabled' : ''}>
                <img src="${esc(api.candidateUrl(c.token))}" alt="" loading="lazy" />
                <span class="m-cand-cap">${esc([c.source, c.width && c.height ? `${c.width} × ${c.height}` : ''].filter(Boolean).join(' · '))}</span>
              </button>`).join('') : '<p class="m-insp-note">No covers found for this album.</p>'}
          </div>
          <div class="m-cover-actions"><button type="button" class="btn btn-ghost btn-sm" data-m-cover-cancel>Back</button></div>`;
      } else {
        const url = art ? coverArtUrl(art, 600) : '';
        inner = `
          <div class="m-cover-frame" data-m-cover-drop tabindex="0" aria-label="${esc(title)}: drop or paste a picture here">
            ${url ? `<img src="${esc(url)}" alt="" />` : '<svg class="ic" aria-hidden="true"><use href="#pi-image"/></svg>'}
            <span class="m-cover-hint">Drop or paste a picture</span>
          </div>
          ${source ? `<p class="m-cover-size">${esc(source)}</p>` : ''}
          <div class="m-cover-actions">
            <button type="button" class="btn btn-sm" data-m-cover-choose${cover.busy ? ' disabled' : ''}>Choose image</button>
            <input type="file" accept="image/jpeg,image/png,image/webp" data-m-cover-file hidden />
            ${canFind ? `<button type="button" class="btn btn-sm" data-m-cover-find${cover.busy ? ' disabled' : ''}>Find covers</button>` : ''}
            ${art ? `<button type="button" class="btn btn-ghost btn-sm" data-m-cover-remove${cover.busy ? ' disabled' : ''}>${esc(removeLabel)}</button>` : ''}
          </div>`;
      }
      const err = cover.error ? `
        <p class="m-insp-error" role="alert">${esc(cover.error)}</p>
        ${cover.error === core.WORDS.candidateGone ? '<button type="button" class="btn btn-sm" data-m-cover-find>Search again</button>' : ''}` : '';
      return `<section class="m-insp-group m-cover-zone"${busy}><h3 class="m-insp-h">${esc(title)}</h3>${inner}${err}</section>`;
    }

    function factsHtml() {
      const item = items[0];
      if (!item) return '';
      const f = item.facts || {};
      const rows = [];
      const add = (label, value) => { if (value !== undefined && value !== null && value !== '') rows.push([label, value]); };
      add('Format', f.suffix ? String(f.suffix).toUpperCase() : '');
      add('Bitrate', f.bitRate ? `${f.bitRate} kbps` : '');
      add('Sample rate', f.sampleRate ? `${(Number(f.sampleRate) / 1000).toFixed(1).replace(/\.0$/, '')} kHz` : '');
      add('Bit depth', f.bitDepth ? `${f.bitDepth}-bit` : '');
      add('Channels', f.channels);
      add('Length', f.duration ? fmtTime(f.duration) : '');
      add('Size', f.size ? `${(Number(f.size) / 1048576).toFixed(1)} MB` : '');
      add('Library', f.library);
      add('File', f.path);
      add('Links to this file', item.linkCount ? core.fmtCount(item.linkCount) : '');
      if (item.lyrics) add('Lyrics', item.lyrics.present === false ? 'No lyrics yet' : (LYRICS_SOURCES[item.lyrics.source] || 'Yes'));
      if (!rows.length) return '';
      return `
        <section class="m-insp-group" aria-labelledby="m-insp-file">
          <h3 class="m-insp-h" id="m-insp-file">File</h3>
          <dl class="m-facts">${rows.map(([k, v]) => `<dt>${esc(k)}</dt><dd>${esc(v)}</dd>`).join('')}</dl>
        </section>`;
    }

    function versionsHtml() {
      const list = Array.isArray(items[0]?.versions) ? items[0].versions : [];
      if (list.length < 2) return '';
      return `
        <section class="m-insp-group" aria-labelledby="m-insp-versions">
          <h3 class="m-insp-h" id="m-insp-versions">Versions</h3>
          <ul class="m-list-plain">${list.map(v => {
            const detail = [
              v.suffix ? String(v.suffix).toUpperCase() : '',
              v.bitDepth && v.sampleRate ? `${v.bitDepth}-bit ${(Number(v.sampleRate) / 1000).toFixed(1).replace(/\.0$/, '')} kHz` : (v.bitRate ? `${v.bitRate} kbps` : ''),
              v.size ? `${(Number(v.size) / 1048576).toFixed(1)} MB` : '',
              v.library || '',
            ].filter(Boolean).join(' · ');
            return `<li><span>${esc(detail)}</span>${v.current ? '<span class="m-chip-quiet">This one</span>' : ''}</li>`;
          }).join('')}</ul>
        </section>`;
    }

    function historyHtml() {
      const list = Array.isArray(items[0]?.history) ? items[0].history : [];
      if (!list.length) return '';
      const when = at => {
        const d = new Date(Number(at) || at);
        return Number.isNaN(d.getTime()) ? '' : d.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
      };
      return `
        <section class="m-insp-group" aria-labelledby="m-insp-history">
          <h3 class="m-insp-h" id="m-insp-history">History</h3>
          <ul class="m-list-plain">${list.slice(0, 30).map(h => `<li><span>${esc(h.what || '')}</span><span class="m-quiet">${esc([h.who, when(h.at)].filter(Boolean).join(' · '))}</span></li>`).join('')}</ul>
        </section>`;
    }

    function lookupTarget() {
      if (target.kind === 'album') return target.count === 1 ? { id: String(target.ids[0]), kind: 'album' } : null;
      if (target.count === 1) return { id: String(target.ids[0]), kind: 'song' };
      const albumId = coverIdFor();
      return albumId ? { id: albumId, kind: 'album' } : null;
    }

    function lookupHtml() {
      const t = lookupTarget();
      if (!t) return '';
      let inner = '';
      if (lookup.state === 'loading') inner = '<p class="m-insp-note" role="status">Looking on MusicBrainz...</p>';
      else if (lookup.state === 'done' && !lookup.candidates.length) inner = '<p class="m-insp-note">No matches found on MusicBrainz.</p>';
      else if (lookup.state === 'done') {
        inner = `<ul class="m-matches">${lookup.candidates.map(c => `
          <li class="m-match">
            <div class="m-match-text">
              <strong>${esc(c.title || '')}</strong>
              <span>${esc([c.artist, c.date, c.country, c.trackCount ? `${c.trackCount} tracks` : ''].filter(Boolean).join(' · '))}</span>
              ${c.disambiguation ? `<span class="m-quiet">${esc(c.disambiguation)}</span>` : ''}
            </div>
            <button type="button" class="btn btn-sm" data-m-apply="${esc(c.releaseId || c.id || '')}">Use this</button>
          </li>`).join('')}</ul>`;
      }
      if (lookup.error) inner += `<p class="m-insp-error" role="alert">${esc(lookup.error)}</p>`;
      return `
        <section class="m-insp-group" aria-labelledby="m-insp-lookup">
          <div class="m-insp-h-row"><h3 class="m-insp-h" id="m-insp-lookup">Fix match</h3>
          <button type="button" class="btn btn-sm" data-m-lookup${lookup.state === 'loading' ? ' disabled' : ''}>Look up</button></div>
          ${inner}
        </section>`;
    }

    // ── Editing ─────────────────────────────────────────────────────
    function setChange(key, value) {
      const field = fields().find(f => f.key === key);
      if (!field) return;
      const was = base[key];
      if (was === MIXED) {
        // An empty box on a mixed field keeps each song's own value; "Clear for all" clears
        const empty = value === '' || (Array.isArray(value) && !value.length);
        if (empty && !field.bool) delete changes[key];
        else changes[key] = value;
        return;
      }
      if (same(value, was) || (Array.isArray(was) && !was.length && value === '')) delete changes[key];
      else changes[key] = Array.isArray(value) && !value.length ? '' : value;
    }

    function rerenderKeepingFocus() {
      const active = doc.activeElement;
      const key = active?.dataset?.mField || active?.dataset?.mTokenIn || '';
      const pos = typeof active?.selectionStart === 'number' ? active.selectionStart : null;
      const body = el?.querySelector('[data-m-insp-body]');
      const scroll = body ? body.scrollTop : 0;
      render();
      const nextBody = el?.querySelector('[data-m-insp-body]');
      if (nextBody) nextBody.scrollTop = scroll;
      if (key) {
        const again = el.querySelector(`[data-m-field="${key}"], [data-m-token-in="${key}"]`);
        if (again) {
          again.focus();
          if (pos !== null && typeof again.setSelectionRange === 'function') {
            try { again.setSelectionRange(pos, pos); } catch { /* ignore */ }
          }
        }
      }
    }

    // Multi-value boxes holding typed text not yet turned into a value. Save takes that text
    // (`flushTokenText`), so it counts as an unsaved change.
    function pendingTokens() {
      if (!el) return 0;
      return Array.from(el.querySelectorAll('[data-m-token-in]')).filter(input => String(input.value || '').trim()).length;
    }

    function syncFoot() {
      const n = changeCount() + pendingTokens();
      const status = el?.querySelector('.m-insp-status');
      if (status) status.textContent = saving ? 'Sending your changes...' : (n ? `${core.plural(n, 'change', 'changes')} not saved` : '');
      const saveBtn = el?.querySelector('[data-m-insp-save]');
      if (saveBtn) saveBtn.disabled = !n || saving;
      const discard = el?.querySelector('[data-m-insp-discard]');
      if (discard) discard.disabled = !n;
      wireUnload(n > 0);
    }

    function onInput(ev) {
      if (ev.target?.dataset?.mTokenIn !== undefined) {
        syncFoot();
        return;
      }
      const key = ev.target?.dataset?.mField;
      if (!key) return;
      const field = fields().find(f => f.key === key);
      if (!field || field.bool) return;
      setChange(key, String(ev.target.value));
      ev.target.closest('.m-field')?.classList.toggle('is-changed', Object.prototype.hasOwnProperty.call(changes, key));
      syncFoot();
    }

    function onChange(ev) {
      const t = ev.target;
      if (t?.dataset?.mCoverFile !== undefined && t.files && t.files[0]) {
        takeFile(t.files[0]);
        t.value = '';
        return;
      }
      const key = t?.dataset?.mField;
      if (!key) return;
      const field = fields().find(f => f.key === key);
      // Text boxes are kept up to date as they are typed in. Their change event comes on blur,
      // often from the press on Save, Discard or Close, so it must not redraw the inspector
      // under that press: the button would be gone before its click.
      if (!field || !(field.bool || field.options)) return;
      setChange(key, field.bool ? Boolean(t.checked) : String(t.value));
      t.closest?.('.m-field')?.classList.toggle('is-changed', Object.prototype.hasOwnProperty.call(changes, key));
      syncFoot();
    }

    // Adds one value to a multi-value field; answers false when there was nothing to add
    function takeToken(key, text) {
      const field = fields().find(f => f.key === key);
      const value = String(text || '').trim();
      if (!field || !field.multi || !value) return false;
      const now = current(field);
      const list = now === MIXED || now === '' ? [] : now.slice();
      if (!list.includes(value)) list.push(value);
      setChange(key, list);
      return true;
    }

    function addToken(key, text) {
      if (takeToken(key, text)) rerenderKeepingFocus();
    }

    // Text typed into a multi-value field and not yet turned into a value counts when saving
    function flushTokenText() {
      if (!el) return false;
      let took = false;
      for (const input of Array.from(el.querySelectorAll('[data-m-token-in]'))) {
        if (takeToken(input.dataset.mTokenIn, input.value)) {
          input.value = '';
          took = true;
        }
      }
      return took;
    }

    function onKeydown(ev) {
      const tokenKey = ev.target?.dataset?.mTokenIn;
      if (tokenKey && (ev.key === 'Enter' || ev.key === ',')) {
        ev.preventDefault();
        addToken(tokenKey, ev.target.value);
        return;
      }
      if (tokenKey && ev.key === 'Backspace' && !ev.target.value) {
        const field = fields().find(f => f.key === tokenKey);
        const now = current(field);
        if (Array.isArray(now) && now.length) {
          setChange(tokenKey, now.slice(0, -1));
          rerenderKeepingFocus();
        }
        return;
      }
      if (ev.key === 'Tab' && el && !docked()) trapTab(ev);
    }

    function isTabVisible(n) {
      if (n.hidden || n.closest?.('[hidden]')) return false;
      if (n.style?.display === 'none' || n.style?.visibility === 'hidden') return false;
      const closed = n.closest?.('details:not([open])');
      if (closed && !(n.matches?.('summary') && n.parentElement === closed)) return false;
      return true;
    }

    function trapTab(ev) {
      const raw = Array.from(el.querySelectorAll(
        'a[href], button:not([disabled]), input:not([disabled]):not([hidden]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex="0"]'
      )).filter(isTabVisible);
      const hasLayout = raw.some(n => n.offsetParent !== null && n.offsetParent !== undefined);
      const list = hasLayout ? raw.filter(n => n.offsetParent !== null) : raw;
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

    // Escape in a changed field puts that field back; otherwise it closes (asking first when
    // something is changed). Answers true when it used the key.
    function handleEscape(ev) {
      if (!el) return false;
      const t = ev?.target;
      const key = t?.dataset?.mField || t?.dataset?.mTokenIn || '';
      if (key && el.contains(t) && Object.prototype.hasOwnProperty.call(changes, key)) {
        delete changes[key];
        rerenderKeepingFocus();
        return true;
      }
      if (key && t?.dataset?.mTokenIn && t.value) {
        t.value = '';
        return true;
      }
      close();
      return true;
    }

    function discard() {
      changes = {};
      message = '';
      render();
    }

    async function save() {
      if (!target || saving) return false;
      if (flushTokenText()) render();
      if (!changeCount()) return false;
      const mine = session;
      const { kind, count, selection } = target;
      const [one, many] = nounsOf(kind);
      const set = {};
      for (const [key, value] of Object.entries(changes)) set[key] = value;
      if (count > core.CONFIRM_ABOVE) {
        const choice = await confirmAsk(
          `Change ${core.plural(count, one, many)}?`,
          kind === 'song'
            ? `This writes new tags into ${core.plural(count, 'file', 'files')}. You can put them back afterward.`
            : `This writes new tags into the songs of ${core.plural(count, one, many)}. You can put them back afterward.`,
          [{ id: 'go', label: `Change ${core.plural(count, one, many)}`, primary: true }, { id: 'cancel', label: 'Cancel' }],
          'cancel',
        );
        if (choice !== 'go' || mine !== session) return false;
      }
      saving = true;
      message = '';
      syncFoot();
      const plan = core.planSelection(selection);
      try {
        const runId = await core.runWithSelection(
          api,
          plan,
          (fieldsSent, o) => api.edit({ kind, set, ...fieldsSent }, o),
          {
            stagedKey: 'runId',
            onPart: (part, parts) => {
              if (mine !== session) return;
              const status = el?.querySelector('.m-insp-status');
              if (status) status.textContent = `Preparing ${core.plural(count, one, many)}... part ${part} of ${parts}`;
            },
          },
        );
        saving = false;
        // The change is under way even when the inspector closed meanwhile, so its progress
        // still shows; the inspector itself is only redrawn while it holds the same songs
        onRunStarted(runId, { total: kind === 'song' ? count : 0, noun: 'songs' });
        announce?.('Saving your changes.');
        if (mine === session && el) {
          for (const [key, value] of Object.entries(set)) base[key] = value;
          changes = {};
          render();
        }
        return true;
      } catch (err) {
        saving = false;
        if (mine !== session || !el) return false;
        message = core.errorWords(err);
        render();
        return false;
      }
    }

    // ── Covers and pictures ─────────────────────────────────────────
    // The size a picture's first bytes state, read before anything decodes it; null when the
    // bytes do not say (an unusual JPEG layout), and then the decoded size is used
    async function headerSize(file) {
      if (typeof file?.slice !== 'function') return null;
      try {
        const head = await file.slice(0, core.HEADER_BYTES).arrayBuffer();
        return core.imageSizeFromHeader(new Uint8Array(head));
      } catch {
        return null;
      }
    }

    function decodedSize(file) {
      if (typeof root.createImageBitmap === 'function') {
        return root.createImageBitmap(file).then(bitmap => {
          const size = { width: bitmap.width, height: bitmap.height };
          if (typeof bitmap.close === 'function') bitmap.close();
          return size;
        });
      }
      return new Promise((resolve, reject) => {
        const img = new root.Image();
        const url = win.URL.createObjectURL(file);
        img.onload = () => { resolve({ width: img.naturalWidth, height: img.naturalHeight }); win.URL.revokeObjectURL(url); };
        img.onerror = () => { reject(new Error('unreadable')); win.URL.revokeObjectURL(url); };
        img.src = url;
      });
    }

    async function takeFile(file) {
      const mine = session;
      const problem = core.checkImageFile(file);
      if (problem) {
        cover = { ...cover, mode: 'idle', error: problem };
        render();
        return;
      }
      // A picture whose first bytes already say it is over 64 megapixels is refused here, so
      // the browser never decodes it
      const stated = await headerSize(file);
      if (mine !== session || !el) return;
      const statedProblem = stated ? core.checkImagePixels(stated.width, stated.height) : '';
      if (statedProblem) {
        cover = { ...cover, mode: 'idle', error: statedProblem };
        render();
        return;
      }
      let size;
      try {
        size = await decodedSize(file);
      } catch {
        if (mine !== session || !el) return;
        cover = { ...cover, mode: 'idle', error: core.WORDS.heic };
        render();
        return;
      }
      // A picture chosen for songs that are no longer open is let go, never shown or kept
      if (mine !== session || !el) return;
      const pixels = core.checkImagePixels(size.width, size.height);
      if (pixels) {
        cover = { ...cover, mode: 'idle', error: pixels };
        render();
        return;
      }
      freeCoverUrl();
      cover = { ...cover, mode: 'preview', file, url: win.URL.createObjectURL(file), width: size.width, height: size.height, error: '' };
      render();
    }

    function onPaste(ev) {
      const zone = el?.querySelector('.m-cover-zone');
      if (!zone || !zone.contains(doc.activeElement)) return;
      const files = Array.from(ev.clipboardData?.files || []);
      if (!files.length) return;
      ev.preventDefault();
      takeFile(files[0]);
    }

    function onDragOver(ev) {
      if (ev.target?.closest?.('[data-m-cover-drop]')) ev.preventDefault();
    }

    function onDrop(ev) {
      if (!ev.target?.closest?.('[data-m-cover-drop]')) return;
      ev.preventDefault();
      const file = ev.dataTransfer?.files?.[0];
      if (file) takeFile(file);
    }

    // A change that went through shows its progress (or its words) even when the inspector
    // closed meanwhile. The run counts songs; the server's count arrives with its first answer.
    function startedOrSaved(runId, words) {
      if (runId) onRunStarted(runId, { total: 0, noun: 'songs' });
      else toast(words);
    }

    const idleCover = () => ({ mode: 'idle', file: null, url: '', width: 0, height: 0, error: '', candidates: [], busy: false });

    // Every await below checks that the same songs are still open before it touches the
    // inspector. Reads abort when they go; changes already sent are never aborted.
    async function useFile() {
      if (!target) return;
      const mine = session;
      const isArtist = target.kind === 'artist';
      const id = isArtist ? String(target.ids[0]) : coverIdFor();
      const file = cover.file;
      if (!id || !file) return;
      cover = { ...cover, busy: true, error: '' };
      render();
      try {
        const runId = isArtist ? await api.setArtistImage(id, file) : await api.setCoverFile(id, file);
        if (mine === session && el) {
          freeCoverUrl();
          cover = idleCover();
          render();
        }
        startedOrSaved(runId, isArtist ? 'Picture saved.' : 'Cover saved.');
      } catch (err) {
        if (mine !== session || !el) return;
        cover = { ...cover, busy: false, error: core.errorWords(err) };
        render();
      }
    }

    async function findCovers() {
      if (!target) return;
      const mine = session;
      const id = coverIdFor();
      if (!id) return;
      cover = { ...cover, mode: 'candidates', candidates: [], busy: true, error: '' };
      render();
      try {
        const list = await api.findCovers(id, { signal: readSignal() });
        if (mine !== session || !el) return;
        cover = { ...cover, candidates: list, busy: false };
      } catch (err) {
        if (mine !== session || !el || err?.aborted) return;
        cover = { ...cover, mode: 'idle', busy: false, error: core.errorWords(err) };
      }
      render();
    }

    async function chooseCandidate(token) {
      if (!target) return;
      const mine = session;
      const id = coverIdFor();
      if (!id || !token) return;
      cover = { ...cover, busy: true, error: '' };
      render();
      try {
        const runId = await api.setCoverCandidate(id, token);
        if (mine === session && el) {
          cover = idleCover();
          render();
        }
        startedOrSaved(runId, 'Cover saved.');
      } catch (err) {
        if (mine !== session || !el) return;
        const words = core.errorWords(err);
        cover = { ...cover, mode: 'idle', busy: false, error: err?.code === 70 ? core.WORDS.candidateGone : words };
        render();
      }
    }

    async function removePicture() {
      if (!target || cover.busy) return;
      const mine = session;
      const isArtist = target.kind === 'artist';
      const id = isArtist ? String(target.ids[0]) : coverIdFor();
      if (!id) return;
      const choice = await confirmAsk(
        isArtist ? 'Remove this picture?' : 'Remove this cover?',
        isArtist ? 'The artist shows no picture until you add one.' : 'Songs on this album show no cover until you add one. You can put it back with Undo.',
        [{ id: 'go', label: 'Remove', danger: true }, { id: 'cancel', label: 'Cancel' }],
        'cancel',
      );
      if (choice !== 'go' || mine !== session || !el || cover.busy) return;
      cover = { ...cover, busy: true, error: '' };
      render();
      try {
        const runId = isArtist ? await api.removeArtistImage(id) : await api.removeCover(id);
        if (mine === session && el) {
          cover = idleCover();
          render();
        }
        startedOrSaved(runId, isArtist ? 'Picture removed.' : 'Cover removed.');
      } catch (err) {
        if (mine !== session || !el) return;
        cover = { ...cover, busy: false, error: core.errorWords(err) };
        render();
      }
    }

    // ── Lookup ──────────────────────────────────────────────────────
    async function runLookup() {
      if (!target) return;
      const mine = session;
      const t = lookupTarget();
      if (!t) return;
      lookup = { state: 'loading', candidates: [], error: '' };
      render();
      try {
        const candidates = await api.lookup(t.id, t.kind, { signal: readSignal() });
        if (mine !== session || !el) return;
        lookup = { state: 'done', candidates, error: '' };
      } catch (err) {
        if (mine !== session || !el || err?.aborted) return;
        lookup = { state: 'idle', candidates: [], error: core.errorWords(err) };
      }
      render();
    }

    async function applyMatch(releaseId) {
      if (!target) return;
      const mine = session;
      const t = lookupTarget();
      if (!t || !releaseId) return;
      try {
        const runId = await api.applyMatch(t.id, t.kind, releaseId);
        if (mine === session && el) {
          lookup = { state: 'idle', candidates: [], error: '' };
          render();
        }
        startedOrSaved(runId, 'Match saved.');
      } catch (err) {
        if (mine !== session || !el) return;
        lookup = { ...lookup, error: core.errorWords(err) };
        render();
      }
    }

    function onClick(ev) {
      const t = ev.target;
      if (t.closest('[data-m-insp-close]')) { close(); return; }
      if (t.closest('[data-m-insp-save]')) { save(); return; }
      if (t.closest('[data-m-insp-discard]')) { discard(); return; }
      const clear = t.closest('[data-m-clear]');
      if (clear) {
        changes[clear.dataset.mClear] = '';
        rerenderKeepingFocus();
        return;
      }
      const tokenX = t.closest('[data-m-token-x]');
      if (tokenX) {
        const key = tokenX.dataset.mTokenX;
        const field = fields().find(f => f.key === key);
        const now = current(field);
        if (Array.isArray(now)) {
          const list = now.slice();
          list.splice(Number(tokenX.dataset.mTokenI), 1);
          setChange(key, list.length ? list : '');
          rerenderKeepingFocus();
        }
        return;
      }
      if (t.closest('[data-m-tokens]') && !t.closest('button')) {
        t.closest('[data-m-tokens]').querySelector('input')?.focus();
        return;
      }
      if (t.closest('[data-m-cover-choose]')) {
        el.querySelector('[data-m-cover-file]')?.click();
        return;
      }
      if (t.closest('[data-m-cover-use]')) { useFile(); return; }
      if (t.closest('[data-m-cover-cancel]')) {
        if (cover.url && win?.URL?.revokeObjectURL) win.URL.revokeObjectURL(cover.url);
        cover = { mode: 'idle', file: null, url: '', width: 0, height: 0, error: '', candidates: [], busy: false };
        render();
        return;
      }
      if (t.closest('[data-m-cover-find]')) { findCovers(); return; }
      if (t.closest('[data-m-cover-remove]')) { removePicture(); return; }
      const cand = t.closest('[data-m-cand]');
      if (cand) { chooseCandidate(cand.dataset.mCand); return; }
      if (t.closest('[data-m-lookup]')) { runLookup(); return; }
      const apply = t.closest('[data-m-apply]');
      if (apply) applyMatch(apply.dataset.mApply);
    }

    // ── Merge and split ─────────────────────────────────────────────
    function rolesText(roles) {
      const names = { artist: 'artist', albumartist: 'album artist', composer: 'composer', lyricist: 'lyricist', producer: 'producer', conductor: 'conductor', arranger: 'arranger', remixer: 'remixer', performer: 'performer', djmixer: 'DJ mixer', mixer: 'mixer' };
      return Object.entries(roles || {})
        .filter(([, n]) => Number(n) > 0)
        .map(([role, n]) => `as ${names[role] || role} ${core.fmtCount(n)}`)
        .join(', ');
    }

    function openMerge(artists) {
      const list = (artists || []).map(a => ({ id: String(a.id), name: String(a.name || ''), songCount: Number(a.songCount) || 0, mbid: a.musicBrainzId || a.mbid || '' }));
      if (list.length < 2) return;
      let into = core.mergeTargetDefault(list);
      let seq = 0;
      const nameOf = id => list.find(a => a.id === id)?.name || '';
      const html = `
        <p class="m-modal-lead">Pick the name to keep. The others are merged into it.</p>
        <div class="m-merge-choices" role="radiogroup" aria-label="Name to keep">
          ${list.map(a => `
            <label class="m-merge-choice">
              <input type="radio" name="m-merge-into" value="${esc(a.id)}"${a.id === into ? ' checked' : ''} />
              <span class="m-merge-name">${esc(a.name)}</span>
              <span class="m-quiet">${esc(core.plural(a.songCount, 'song', 'songs'))}</span>
              ${a.mbid ? '<span class="m-chip-quiet">MusicBrainz</span>' : ''}
            </label>`).join('')}
        </div>
        <div class="m-merge-preview" data-m-merge-preview aria-live="polite"><p class="m-insp-note">Checking these names...</p></div>
        <div class="m-modal-actions">
          <button type="button" class="btn btn-ghost" data-close-modal>Cancel</button>
          <button type="button" class="btn btn-primary" data-m-merge-go disabled>Merge into ${esc(nameOf(into))}</button>
        </div>`;
      openModal('Merge artists', html, body => {
        const go = body.querySelector('[data-m-merge-go]');
        const box = body.querySelector('[data-m-merge-preview]');
        const preview = async () => {
          const mine = ++seq;
          const from = list.filter(a => a.id !== into).map(a => a.id);
          go.disabled = true;
          go.textContent = `Merge into ${nameOf(into)}`;
          box.innerHTML = '<p class="m-insp-note">Checking these names...</p>';
          try {
            const p = await api.previewMerge(from, into);
            if (mine !== seq) return;
            const lines = [];
            for (const n of Array.isArray(p.names) ? p.names : []) {
              const roles = rolesText(n.roles);
              lines.push(`<li><strong>${esc(n.name || '')}</strong> <span class="m-quiet">${esc(core.plural(n.visibleSongs || 0, 'song', 'songs'))}${roles ? ` (${esc(roles)})` : ''}</span></li>`);
            }
            const notes = [];
            const keep = p.into || {};
            if (keep.starred || keep.hasImage) {
              notes.push(`${keep.name || nameOf(into)} keeps ${[keep.starred ? 'its heart' : '', keep.hasImage ? 'its picture' : ''].filter(Boolean).join(' and ')}.`);
            }
            for (const n of Array.isArray(p.names) ? p.names : []) {
              const line = core.hiddenCreditLine(n.name || '', n.hiddenSongs || 0);
              if (line) notes.push(line);
            }
            const unwritable = Number(p.unwritable) || 0;
            const linked = Number(p.linked) || 0;
            if (linked) notes.push(`${core.plural(linked, 'song is a link', 'songs are links')} to files outside your libraries, so Octo can't change ${linked === 1 ? 'it' : 'them'}.`);
            if (unwritable) notes.push(`${core.plural(unwritable, 'song is', 'songs are')} in a read-only library, so Octo can't merge these names.`);
            box.innerHTML = `<ul class="m-list-plain">${lines.join('')}</ul>${notes.map(t => `<p class="m-insp-note">${esc(t)}</p>`).join('')}`;
            go.disabled = unwritable > 0;
          } catch (err) {
            if (mine !== seq) return;
            box.innerHTML = `<p class="m-insp-error" role="alert">${esc(core.errorWords(err))}</p>`;
          }
        };
        // On the radio group itself: the modal body is shared by every modal
        body.querySelector('.m-merge-choices').addEventListener('change', ev => {
          if (ev.target?.name === 'm-merge-into') {
            into = String(ev.target.value);
            preview();
          }
        });
        go.addEventListener('click', async () => {
          go.disabled = true;
          try {
            const runId = await api.merge(list.filter(a => a.id !== into).map(a => a.id), into);
            closeModal();
            onRunStarted(runId, { total: list.reduce((n, a) => n + a.songCount, 0), noun: 'songs' });
          } catch (err) {
            go.disabled = false;
            box.insertAdjacentHTML('beforeend', `<p class="m-insp-error" role="alert">${esc(core.errorWords(err))}</p>`);
          }
        });
        preview();
      }, { wide: true });
    }

    function openSplit(songIds) {
      const ids = (songIds || []).map(String);
      if (!ids.length) return;
      let timer = null;
      let seq = 0;
      const html = `
        <form class="m-split-form" data-m-split-form>
          <label class="field">
            <span>Move ${esc(core.plural(ids.length, 'song', 'songs'))} to an artist named</span>
            <input type="text" data-m-split-name autocomplete="off" required />
          </label>
          <p class="m-insp-note" data-m-split-note aria-live="polite"></p>
          <div class="m-modal-actions">
            <button type="button" class="btn btn-ghost" data-close-modal>Cancel</button>
            <button type="submit" class="btn btn-primary" data-m-split-go disabled>Split</button>
          </div>
        </form>`;
      openModal('Split artist', html, body => {
        const input = body.querySelector('[data-m-split-name]');
        const note = body.querySelector('[data-m-split-note]');
        const go = body.querySelector('[data-m-split-go]');
        const check = async name => {
          const mine = ++seq;
          try {
            const page = await api.list({ kind: 'artist', rules: { matchMode: 'all', rules: [{ field: 'artist', op: 'is', value: name }] }, size: 1 });
            if (mine !== seq) return;
            note.textContent = page.items.length || page.total ? `${name} is already an artist here, so these songs will join that artist.` : '';
          } catch {
            if (mine === seq) note.textContent = '';
          }
        };
        input.addEventListener('input', () => {
          const name = input.value.trim();
          go.disabled = !name;
          note.textContent = '';
          if (timer !== null) clearT(timer);
          if (name) timer = setT(() => check(name), 300);
        });
        body.querySelector('[data-m-split-form]').addEventListener('submit', async ev => {
          ev.preventDefault();
          const name = input.value.trim();
          if (!name) return;
          go.disabled = true;
          try {
            const runId = await api.split(ids, name);
            closeModal();
            onRunStarted(runId, { total: ids.length, noun: 'songs' });
          } catch (err) {
            go.disabled = false;
            note.textContent = core.errorWords(err);
          }
        });
        input.focus();
      });
    }

    return {
      open,
      follow,
      close,
      refresh,
      isOpen: () => Boolean(el),
      isSheetOpen: () => Boolean(el) && !docked(),
      hasUnsaved: () => changeCount() + pendingTokens() > 0,
      ask,
      save,
      discard,
      handleEscape,
      contains: node => Boolean(el && node && el.contains(node)),
      openMerge,
      openSplit,
      destroy: () => {
        changes = {};
        teardown();
      },
    };
  }

  root.OctoManageInspector = { createInspector, TAG_FIELDS };
})(typeof window !== 'undefined' ? window : globalThis);
