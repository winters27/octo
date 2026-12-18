// Library tools in the web player: the Songs, Albums and Artists lists in Octo mode (table
// and grid, filters, sort, columns), selection with the action bar, runs with Stop and Undo,
// and the mount points other Library views register into. Everything it shows outside the
// stage mounts in hosts that sit directly under <body>.
(function (root) {
  'use strict';

  // Views other parts of the player add (Needs attention, Trash, Wanted). Registered once at
  // load and shared by every session.
  const REGISTRY = new Map();

  function registerView(name, view) {
    if (!name || !view || typeof view.render !== 'function') return;
    REGISTRY.set(String(name), view);
  }

  const NOUNS = {
    song: ['song', 'songs'],
    album: ['album', 'albums'],
    artist: ['artist', 'artists'],
  };
  const LIST_LABELS = { song: 'Songs', album: 'Albums', artist: 'Artists' };
  const SKELETON_ROWS = 12;
  const GRID_MIN = 172;
  const GRID_GAP_X = 22;
  const GRID_TEXT = 64;
  const GRID_GAP_Y = 26;
  const TEXT_DEBOUNCE_MS = 300;

  function fmtDate(v) {
    if (!v) return '';
    const d = new Date(v);
    return Number.isNaN(d.getTime()) ? '' : d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  }

  function ratingText(r) {
    const n = Math.max(0, Math.min(5, Math.round(Number(r) || 0)));
    return n ? '★'.repeat(n) : '';
  }

  function formatText(item) {
    const suffix = String(item.suffix || '').toUpperCase();
    if (item.bitDepth && item.samplingRate) return `${suffix} ${item.bitDepth}/${Math.round(Number(item.samplingRate) / 1000)}`;
    return [suffix, item.bitRate ? `${item.bitRate}k` : ''].filter(Boolean).join(' ');
  }

  function sortToRules(sort) {
    return String(sort || '').split(',').filter(Boolean).map(part => (
      part.startsWith('-') ? { field: part.slice(1), order: 'desc' } : { field: part, order: 'asc' }
    ));
  }

  function computeRangeSelectionIds(orderedIds, anchorId, targetId) {
    if (!Array.isArray(orderedIds) || !orderedIds.length) return [];
    const target = String(targetId ?? '');
    const targetIdx = orderedIds.findIndex(id => String(id) === target);
    if (targetIdx < 0) return [];
    if (anchorId === null || anchorId === undefined || anchorId === '') {
      return [String(orderedIds[targetIdx])];
    }
    const anchor = String(anchorId);
    const anchorIdx = orderedIds.findIndex(id => String(id) === anchor);
    if (anchorIdx < 0) {
      return [String(orderedIds[targetIdx])];
    }
    const start = Math.min(anchorIdx, targetIdx);
    const end = Math.max(anchorIdx, targetIdx);
    const out = [];
    for (let k = start; k <= end; k += 1) {
      out.push(String(orderedIds[k]));
    }
    return out;
  }

  function createManage(deps) {
    const core = root.OctoManageCore;
    const { doc, win, client, esc, fmtTime, toast, announce, openModal, closeModal } = deps;
    const hosts = deps.hosts || {};
    const setT = deps.timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const clearT = deps.timers?.clearTimeout || (id => clearTimeout(id));
    const api = core.createManageApi(client);

    let caps = core.noCapabilities();
    let destroyed = false;
    let wired = false;
    let list = null;
    let mounted = null;
    let inspector = null;
    let smart = null;
    let pop = null;
    let barEl = null;
    let preparing = '';
    let pendingDraft = null;
    let frame = 0;
    const runs = new Map();
    const myRuns = [];
    const perHash = new Map();
    const tabCounts = new Map();
    const MAX_MY_RUNS = 20;
    const MAX_PER_HASH = 16;

    function rememberHash(key, memory) {
      if (perHash.has(key)) perHash.delete(key);
      while (perHash.size >= MAX_PER_HASH) {
        const oldest = perHash.keys().next().value;
        if (oldest === undefined) break;
        perHash.delete(oldest);
      }
      perHash.set(key, memory);
    }
    const phoneMq = win && typeof win.matchMedia === 'function' ? win.matchMedia('(max-width: 768px)') : null;
    const isPhone = () => Boolean(phoneMq && phoneMq.matches);

    function tableStorage() {
      if (deps.storage) return deps.storage;
      try { return win?.localStorage || null; } catch { return null; }
    }

    // ── Shared helpers ──────────────────────────────────────────────
    function confirmAsk(title, body, buttons, fallback) {
      return new Promise(resolve => {
        let settled = false;
        const finish = id => {
          if (settled) return;
          settled = true;
          resolve(id);
        };
        // Listeners go on this modal's own wrapper: the modal body element is shared by every
        // modal, so a listener on it would answer clicks in the next one too
        const html = `<div class="m-modal">
          <p class="m-modal-lead">${esc(body)}</p>
          <div class="m-modal-actions">
            ${buttons.slice().reverse().map(b => `<button type="button" class="btn${b.primary ? ' btn-primary' : b.danger ? ' btn-danger' : ' btn-ghost'}" data-m-ask="${esc(b.id)}">${esc(b.label)}</button>`).join('')}
          </div></div>`;
        openModal(title, html, bodyEl => {
          bodyEl.querySelector('.m-modal').addEventListener('click', ev => {
            const b = ev.target.closest('[data-m-ask]');
            if (!b) return;
            finish(b.dataset.mAsk);
            closeModal();
          });
          const preferCancel = fallback === 'cancel' || buttons.some(b => b.danger);
          const target = (preferCancel && bodyEl.querySelector('[data-m-ask="cancel"]'))
            || bodyEl.querySelector('[data-m-ask].btn-primary, [data-m-ask].btn-danger')
            || bodyEl.querySelector('[data-m-ask]');
          if (target) target.focus();
        }, { onClose: () => finish(fallback) });
      });
    }

    function getInspector() {
      if (!inspector && root.OctoManageInspector) {
        inspector = root.OctoManageInspector.createInspector({
          doc,
          win,
          api,
          host: hosts.inspector,
          esc,
          toast,
          announce,
          fmtTime,
          coverArtUrl: deps.coverArtUrl,
          openModal,
          closeModal,
          confirmAsk,
          timers: deps.timers,
          isAdmin: () => caps.canManage,
          onRunStarted: (runId, o) => startRun(runId, { ...o, mine: true }),
          onOpenChange: () => { if (deps.onOverlayChange) deps.onOverlayChange(); },
        });
      }
      return inspector;
    }

    function buildSingleTarget(kind, item) {
      if (!item || item.id === undefined || item.id === null) return null;
      const id = String(item.id);
      return {
        kind,
        ids: [id],
        items: [item],
        count: 1,
        selection: { mode: 'ids', ids: [id], stamps: item?.stamp ? { [id]: item.stamp } : {} },
      };
    }

    function openInspectorFor(target, focus) {
      if (destroyed || !caps.canManage || !target) return false;
      wire();
      const i = getInspector();
      if (!i) return false;
      const next = focus ? { ...target, focus } : { ...target };
      i.open(next);
      return true;
    }

    function splitTarget(target) {
      if (destroyed || !caps.canManage || !target) return false;
      wire();
      const ids = Array.isArray(target.ids) && target.ids.length
        ? target.ids.map(String)
        : (Array.isArray(target.selection?.ids) ? target.selection.ids.map(String) : []);
      if (!ids.length) return false;
      const i = getInspector();
      if (!i) return false;
      i.openSplit(ids);
      return true;
    }

    async function removeTarget(target, { onPart = null, onDone = null } = {}) {
      if (destroyed || !caps.canManage || !target || !target.selection) return false;
      const k = target.kind === 'album' ? 'album' : 'song';
      const targetNouns = NOUNS[k] || NOUNS.song;
      const count = Number(target.count) || (Array.isArray(target.ids) ? target.ids.length : 1);
      const atLeast = Boolean(target.atLeast);
      const choice = await confirmAsk(
        `Move ${core.countWords(count, atLeast, targetNouns[0], targetNouns[1])} to the library's trash?`,
        'You can put them back from Needs attention, Trash.',
        [{ id: 'go', label: 'Move to trash', danger: true }, { id: 'cancel', label: 'Cancel' }],
        'cancel',
      );
      if (choice !== 'go' || destroyed) return false;
      const plan = core.planSelection(target.selection);
      try {
        const opts = onPart ? { stagedKey: 'runId', onPart } : { stagedKey: 'runId' };
        const runId = await core.runWithSelection(api, plan, (f, o) => api.remove({ kind: k, ...f }, o), opts);
        if (onDone) onDone();
        startRun(runId, { total: k === 'song' ? count : 0, noun: 'songs', mine: true });
        return true;
      } catch (err) {
        toast(core.errorWords(err), 'error');
        return false;
      }
    }

    function getSmart() {
      if (!smart && root.OctoManageSmart) {
        smart = root.OctoManageSmart.createSmartBuilder({
          doc,
          win,
          api,
          host: hosts.sheet,
          esc,
          toast,
          confirmAsk,
          timers: deps.timers,
          isAdmin: () => caps.canManage,
          playlists: () => deps.playlists() || [],
          onOpenChange: () => { if (deps.onOverlayChange) deps.onOverlayChange(); },
          onClose: ({ saved }) => {
            // Closing from inside the builder lands on Playlists; a close caused by going
            // somewhere else leaves that address alone
            if (deps.leaveSmartAddress) {
              deps.leaveSmartAddress();
            } else if (win?.history?.replaceState && String(win.location?.hash || '').startsWith('#/smart')) {
              win.history.replaceState(win.history.state, '', '#/playlists');
            }
            if (saved) {
              if (deps.refreshPlaylists) deps.refreshPlaylists();
              if (deps.showPlaylists) deps.showPlaylists({ updateHash: false });
            }
          },
        });
      }
      return smart;
    }

    function setTabCount(name, n) {
      const value = Math.max(0, Number(n) || 0);
      tabCounts.set(String(name), value);
      if (!doc.querySelectorAll) return;
      doc.querySelectorAll(`[data-lib-view="${name}"] .lib-tab-count`).forEach(span => {
        span.textContent = value ? core.fmtCount(value) : '';
      });
    }

    function headHtml(active, controls) {
      return `
        <header class="page-head m-head">
          <h1>Library</h1>
          <div class="m-control-line">
            ${deps.libraryTabs(active)}
            ${controls}
          </div>
        </header>`;
    }

    // ── Wiring ──────────────────────────────────────────────────────
    function onScroll() {
      if (frame || !list) return;
      frame = (win.requestAnimationFrame || (fn => setT(fn, 16)))(() => {
        frame = 0;
        if (list) list.paint(false);
      });
    }

    function onResize() {
      if (list) list.relayout();
      if (pop) closePop();
    }

    function onPhoneChange() {
      placeBar();
      if (list) list.relayout();
    }

    function onToastClick(ev) {
      const btn = ev.target.closest('[data-m-run-act]');
      if (!btn) return;
      const entry = runs.get(btn.closest('[data-m-run]')?.dataset.mRun || '');
      if (entry) runAction(entry, btn.dataset.mRunAct);
    }

    function onDocPointer(ev) {
      if (!pop) return;
      if (pop.el.contains(ev.target) || pop.anchor?.contains?.(ev.target)) return;
      const restoreFocus = Boolean(pop.el.contains?.(doc.activeElement))
        && !ev.target?.closest?.('a[href], button, input, select, textarea, summary, label, [tabindex], [role="button"], [role="option"], [data-m-index]');
      closePop(restoreFocus);
    }

    function wire() {
      if (wired || destroyed) return;
      wired = true;
      if (win?.addEventListener) {
        win.addEventListener('scroll', onScroll, { passive: true });
        win.addEventListener('resize', onResize);
      }
      if (phoneMq?.addEventListener) phoneMq.addEventListener('change', onPhoneChange);
      if (hosts.toast?.addEventListener) hosts.toast.addEventListener('click', onToastClick);
      if (doc.addEventListener) doc.addEventListener('pointerdown', onDocPointer, true);
    }

    function unwire() {
      if (!wired) return;
      wired = false;
      if (win?.removeEventListener) {
        win.removeEventListener('scroll', onScroll);
        win.removeEventListener('resize', onResize);
      }
      if (phoneMq?.removeEventListener) phoneMq.removeEventListener('change', onPhoneChange);
      if (hosts.toast?.removeEventListener) hosts.toast.removeEventListener('click', onToastClick);
      if (doc.removeEventListener) doc.removeEventListener('pointerdown', onDocPointer, true);
    }

    // ── Routes ──────────────────────────────────────────────────────
    function renderRoute(route) {
      if (destroyed || !route) return false;
      wire();
      if (route.name === 'smart') {
        const builder = getSmart();
        if (!builder) return false;
        const draft = route.id === 'new' ? pendingDraft : null;
        pendingDraft = null;
        builder.open({ id: route.id || 'new', draft });
        return true;
      }
      leaveList();
      leaveMounted();
      // A clean inspector belongs to the list it came from; unsaved edits keep it open
      if (inspector?.isOpen() && !inspector.hasUnsaved()) inspector.close();
      if (caps.canManage) loadRuns();
      if (route.name === 'attention' || route.name === 'trash' || route.name === 'wanted') return renderMounted(route);
      const kind = core.ROUTE_KIND[route.name];
      if (!kind) return false;
      list = createListView(kind, route);
      return true;
    }

    function renderMounted(route) {
      const stage = deps.stageEl();
      if (!stage) return false;
      const name = route.name;
      const view = REGISTRY.get(name) || (name === 'trash' ? REGISTRY.get('attention') : null);
      stage.innerHTML = `${headHtml(name === 'trash' ? 'attention' : name, '')}<div class="m-mount" data-m-mount="${esc(name)}"></div>`;
      const box = stage.querySelector('[data-m-mount]');
      if (!view) {
        box.innerHTML = '<div class="state-card"><h3>This part of the library is on its way</h3><p>It opens here in a coming update.</p></div>';
        mounted = { name, teardown: () => {} };
        return true;
      }
      const ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
      let teardown = null;
      try {
        teardown = view.render({
          el: box,
          route,
          caps: { ...caps },
          client,
          api,
          core,
          esc,
          toast,
          announce,
          confirmAsk,
          setTabCount,
          navigate: deps.navigate,
          openInspector: target => { const i = getInspector(); if (i) i.open(target); },
          startRun: (runId, o) => startRun(runId, { ...o, mine: true }),
          signal: ctl ? ctl.signal : null,
        });
      } catch (err) {
        box.innerHTML = `<div class="state-card is-error"><h3>Couldn't open this view</h3><p>${esc(core.errorWords(err))}</p></div>`;
      }
      mounted = {
        name,
        teardown: () => {
          if (ctl) ctl.abort();
          if (typeof teardown === 'function') teardown();
        },
      };
      return true;
    }

    function leaveMounted() {
      if (!mounted) return;
      const m = mounted;
      mounted = null;
      try { m.teardown(); } catch { /* a view's own cleanup failing never blocks navigation */ }
    }

    function leaveList() {
      if (!list) return;
      const l = list;
      list = null;
      rememberHash(l.key(), l.memory());
      l.teardown();
      closePop();
      clearBar();
    }

    function backSheets() {
      const sheets = [];
      if (inspector?.isSheetOpen()) {
        sheets.push({
          key: 'manage-inspector',
          close: reason => {
            if (reason === 'page') return false;
            inspector.close();
            return !inspector.isOpen();
          },
        });
      }
      if (smart?.isSeeing?.()) {
        sheets.push({ key: 'manage-smart-see', close: () => smart.handleEscape() });
      }
      return sheets;
    }

    function isListRoute(route) {
      return Boolean(route && core.ROUTE_KIND[route.name]);
    }

    function routeChanged(route) {
      if (destroyed) return;
      if (route?.name !== 'smart' && smart?.isOpen()) smart.close({ ask: false });
      if (!isListRoute(route) && list) leaveList();
      if (mounted && route?.name !== mounted.name) leaveMounted();
      if (inspector?.isOpen() && !inspector.hasUnsaved() && !isListRoute(route)) inspector.close();
    }

    // Leaving with unsaved changes asks first. Answers true when it is asking: the page then
    // changes only through `proceed` (by default, opening the route), and Keep editing puts the
    // address back to oldURL's. A click asks before the address moves, Back after it moved.
    function holdsRoute(route, oldURL, proceed = null) {
      if (destroyed) return false;
      const text = String(oldURL || '');
      const oldHash = text.includes('#') ? text.slice(text.indexOf('#')) : '';
      const go = typeof proceed === 'function' ? proceed : () => deps.openRoute(route);
      const restore = () => {
        if (deps.restoreAddress) {
          deps.restoreAddress(oldHash);
        } else if (oldHash && win?.history?.replaceState && win.location?.hash !== oldHash) {
          win.history.replaceState(win.history.state, '', oldHash);
        }
      };
      if (smart?.isOpen() && smart.hasUnsaved() && route?.name !== 'smart') {
        smart.close().then(closed => {
          if (closed) go();
          else restore();
        });
        return true;
      }
      if (!inspector?.hasUnsaved() || isListRoute(route)) return false;
      inspector.ask().then(choice => {
        if (choice === 'keep') {
          restore();
          return;
        }
        if (choice === 'save') {
          inspector.save().then(ok => {
            if (ok) go();
            else restore();
          });
          return;
        }
        inspector.discard();
        go();
      });
      return true;
    }

    // Ask before a selection change that would drop unsaved edits
    function guardSelection(apply) {
      const i = inspector;
      if (!i || !i.hasUnsaved()) {
        apply();
        return;
      }
      i.ask().then(choice => {
        if (choice === 'keep') return;
        if (choice === 'save') {
          i.save().then(ok => { if (ok) apply(); });
          return;
        }
        i.discard();
        apply();
      });
    }

    // ── Popovers ────────────────────────────────────────────────────
    // onMount may answer a cleanup, run once when the popover closes (a pending timer, say)
    function isFocusableVisible(n) {
      if (n.hidden || n.closest?.('[hidden]')) return false;
      if (n.style?.display === 'none' || n.style?.visibility === 'hidden') return false;
      const closed = n.closest?.('details:not([open])');
      if (closed && !(n.matches?.('summary') && n.parentElement === closed)) return false;
      return true;
    }

    function focusablesIn(container) {
      const raw = Array.from(container.querySelectorAll(
        'a[href], button:not([disabled]), input:not([disabled]):not([hidden]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]:not([tabindex="-1"])'
      )).filter(isFocusableVisible);
      const hasLayout = raw.some(n => n.offsetParent !== null && n.offsetParent !== undefined);
      return hasLayout ? raw.filter(n => n.offsetParent !== null) : raw;
    }

    function openPop(kind, anchor, html, onMount) {
      closePop();
      if (!hosts.pop) return;
      const el = doc.createElement('div');
      el.className = `m-pop m-pop-${kind}`;
      el.setAttribute('role', 'dialog');
      el.setAttribute('aria-label', { filters: 'Filters', columns: 'Columns', more: 'More', bar: 'More actions' }[kind] || 'Options');
      el.innerHTML = html;
      el.addEventListener('keydown', ev => {
        if (ev.key !== 'Tab') return;
        const nodes = focusablesIn(el);
        if (!nodes.length) return;
        const first = nodes[0];
        const last = nodes[nodes.length - 1];
        const inside = el.contains(doc.activeElement);
        if (ev.shiftKey && (doc.activeElement === first || !inside)) {
          ev.preventDefault();
          last.focus();
        } else if (!ev.shiftKey && (doc.activeElement === last || !inside)) {
          ev.preventDefault();
          first.focus();
        }
      });
      hosts.pop.appendChild(el);
      pop = { el, kind, anchor };
      if (anchor?.setAttribute) anchor.setAttribute('aria-expanded', 'true');
      deps.keeper?.hold('manage-pop', {
        trigger: anchor,
        steady: false,
        moved: again => {
          pop.anchor = again;
          again.setAttribute('aria-expanded', 'true');
        },
        lost: () => closePop(),
      });
      if (!isPhone() && anchor?.getBoundingClientRect) {
        const r = anchor.getBoundingClientRect();
        const width = el.offsetWidth || 320;
        const winW = win.innerWidth || 1280;
        const winH = win.innerHeight || 800;
        const left = Math.max(12, Math.min(r.left, winW - width - 12));
        const below = r.bottom + 8;
        const dockEl = doc.querySelector?.('.dock');
        const dockRect = dockEl && typeof dockEl.getBoundingClientRect === 'function' ? dockEl.getBoundingClientRect() : null;
        const bottomReserve = dockRect && dockRect.height > 0 && dockRect.top > 0 && dockRect.top < winH
          ? Math.max(12, Math.ceil(winH - dockRect.top + 12))
          : 12;
        const room = winH - below - bottomReserve;
        const openUp = kind === 'bar' || room < 220;
        const alignRight = r.left + width > winW - 12;
        const avail = Math.max(80, Math.floor(openUp ? r.top - 20 : room));
        const maxH = Math.min(620, avail);
        el.style.maxHeight = `${maxH}px`;
        el.style.left = `${Math.round(left)}px`;
        if (openUp) {
          el.style.bottom = `${Math.round(winH - r.top + 8)}px`;
          el.classList.add('is-up');
        } else {
          el.style.top = `${Math.round(below)}px`;
        }
        el.style.transformOrigin = `${openUp ? 'bottom' : 'top'} ${alignRight ? 'right' : 'left'}`;
      }
      const cleanup = onMount ? onMount(el) : null;
      if (typeof cleanup === 'function') pop.cleanup = cleanup;
      const first = focusablesIn(el)[0] || el.querySelector('input, button');
      if (first) first.focus();
    }

    function closePop(restoreFocus = false) {
      if (!pop) return;
      const p = pop;
      pop = null;
      deps.keeper?.release('manage-pop');
      if (typeof p.cleanup === 'function') p.cleanup();
      if (p.anchor?.setAttribute) p.anchor.setAttribute('aria-expanded', 'false');
      p.el.remove();
      if (restoreFocus && p.anchor?.focus && p.anchor.isConnected !== false) p.anchor.focus({ preventScroll: true });
    }

    // ── Action bar ──────────────────────────────────────────────────
    function placeBar() {
      if (!barEl) return;
      const target = isPhone() ? hosts.slab : hosts.bar;
      if (target && barEl.parentNode !== target) target.appendChild(barEl);
    }

    function clearBar() {
      if (barEl) {
        barEl.remove();
        barEl = null;
      }
      preparing = '';
      if (doc.body?.classList) doc.body.classList.remove('is-selecting');
      syncRunSurfaces();
    }

    function barStatus(text) {
      preparing = text || '';
      const status = barEl?.querySelector('[data-m-bar-status]');
      if (status) status.textContent = preparing;
      if (!preparing) syncRunSurfaces();
    }

    function busyMineRun() {
      for (let i = myRuns.length - 1; i >= 0; i -= 1) {
        const entry = runs.get(myRuns[i]);
        if (entry && core.runView(entry.state).busy) return entry;
      }
      return null;
    }

    // A run started from the bar shows its progress and Stop in the bar while the bar is
    // open; otherwise in its own pinned toast.
    function syncRunSurfaces() {
      const barRun = barEl ? busyMineRun() : null;
      for (const entry of runs.values()) if (entry.toastEl) entry.toastEl.hidden = entry === barRun;
      const status = barEl?.querySelector('[data-m-bar-status]');
      if (!status || preparing) return;
      if (!barRun) {
        status.textContent = '';
        return;
      }
      const view = core.runView(barRun.state);
      status.innerHTML = `<span>${esc(view.text)}</span>${view.actions.map(a => `<button type="button" class="m-link" data-m-bar-run="${esc(a.id)}" data-m-run-id="${esc(barRun.state.runId)}">${esc(a.label)}</button>`).join('')}`;
    }

    // ── Runs ────────────────────────────────────────────────────────
    function startRun(runId, { total = 0, noun = 'songs', mine = true } = {}) {
      const id = String(runId || '');
      if (!id || destroyed) return;
      if (runs.has(id)) return;
      wire();
      const entry = {
        state: core.initialRun(id, { total, noun, mine }),
        timer: null,
        ctl: null,
        toastEl: null,
        endTimer: null,
        endRemaining: 10000,
        endStartedAt: 0,
        hovered: false,
        focused: false,
        misses: 0,
      };
      runs.set(id, entry);
      if (mine) {
        const existingIdx = myRuns.indexOf(id);
        if (existingIdx !== -1) myRuns.splice(existingIdx, 1);
        myRuns.push(id);
        while (myRuns.length > MAX_MY_RUNS) {
          const evictedId = myRuns.shift();
          const evicted = runs.get(evictedId);
          if (evicted && !evicted.toastEl && core.isTerminal(evicted.state.phase)) {
            if (evicted.timer !== null) clearT(evicted.timer);
            evicted.timer = null;
            if (evicted.ctl) { try { evicted.ctl.abort(); } catch {} evicted.ctl = null; }
            runs.delete(evictedId);
          }
        }
      }
      renderRunToast(entry);
      syncRunSurfaces();
      schedulePoll(entry, 0);
    }

    function schedulePoll(entry, delay) {
      if (entry.timer !== null) clearT(entry.timer);
      entry.timer = setT(() => poll(entry), delay);
    }

    async function poll(entry) {
      entry.timer = null;
      if (destroyed || runs.get(entry.state.runId) !== entry) return;
      const undoing = entry.state.phase === 'undoing';
      const id = undoing ? entry.state.undoRunId : entry.state.runId;
      const ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
      entry.ctl = ctl;
      try {
        const run = await api.run(id, { signal: ctl ? ctl.signal : null });
        if (destroyed || entry.ctl !== ctl) return;
        entry.misses = 0;
        update(entry, { type: undoing ? 'undoPolled' : 'polled', run });
      } catch (err) {
        if (destroyed || err?.aborted || entry.ctl !== ctl) return;
        entry.misses += 1;
        if (entry.misses >= 10) {
          update(entry, { type: 'failed', message: core.errorWords(err) });
          return;
        }
      }
      if (!core.isTerminal(entry.state.phase)) schedulePoll(entry, core.POLL_MS);
    }

    function update(entry, ev) {
      const before = entry.state;
      entry.state = core.runReducer(entry.state, ev);
      renderRunToast(entry);
      syncRunSurfaces();
      if (entry.state.toastSeq !== before.toastSeq) {
        if (inspector) inspector.refresh();
        const cleared = list ? list.reload() : false;
        deps.onRunCompleted?.({ hasList: Boolean(list), state: entry.state });
        const said = core.runView(entry.state).text;
        announce(cleared ? `${said} The list changed, so the selection was cleared.` : said);
      } else if (entry.state.waiting && entry.state.waiting !== before.waiting) {
        // A change that starts waiting says so once, not on every poll.
        announce(core.runView(entry.state).text);
      }
    }

    const TOAST_DISMISS_MS = 10000;
    const TOAST_GRACE_MS = 3000;

    function clearRunEndTimer(entry) {
      if (entry.endTimer !== null && entry.endTimer !== undefined) clearT(entry.endTimer);
      entry.endTimer = null;
    }

    function armRunEndTimer(entry, ms) {
      clearRunEndTimer(entry);
      if (destroyed || !entry.toastEl || core.runView(entry.state).busy) return;
      entry.endRemaining = ms;
      entry.endStartedAt = Date.now();
      entry.endTimer = setT(() => dropRunToast(entry), ms);
    }

    function pauseRunEndTimer(entry) {
      if (entry.endTimer === null || entry.endTimer === undefined) return;
      const elapsed = Math.max(0, Date.now() - entry.endStartedAt);
      entry.endRemaining = Math.max(TOAST_GRACE_MS, entry.endRemaining - elapsed);
      clearRunEndTimer(entry);
    }

    function resumeRunEndTimer(entry) {
      if (entry.hovered || entry.focused || entry.endTimer !== null) return;
      if (destroyed || !entry.toastEl || core.runView(entry.state).busy) return;
      armRunEndTimer(entry, Math.max(TOAST_GRACE_MS, entry.endRemaining));
    }

    function renderRunToast(entry) {
      const host = hosts.toast;
      if (!host || destroyed) return;
      const view = core.runView(entry.state);
      if (!entry.toastEl) {
        const el = doc.createElement('div');
        el.className = 'toast m-run-toast';
        el.dataset.pinned = 'true';
        el.dataset.mRun = entry.state.runId;
        el.addEventListener('pointerenter', () => {
          entry.hovered = true;
          pauseRunEndTimer(entry);
        });
        el.addEventListener('pointerleave', () => {
          entry.hovered = false;
          resumeRunEndTimer(entry);
        });
        el.addEventListener('focusin', () => {
          entry.focused = true;
          pauseRunEndTimer(entry);
        });
        el.addEventListener('focusout', ev => {
          if (ev?.relatedTarget && el.contains?.(ev.relatedTarget)) return;
          entry.focused = false;
          resumeRunEndTimer(entry);
        });
        entry.toastEl = el;
        host.appendChild(el);
      }
      const el = entry.toastEl;
      el.classList.toggle('error', Boolean(view.error));
      el.innerHTML = `<span class="toast-msg">${esc(view.text)}</span>${view.actions.map(a => `<button type="button" class="toast-action" data-m-run-act="${esc(a.id)}">${esc(a.label)}</button>`).join('')}`;
      entry.focused = Boolean(el.contains?.(doc.activeElement));
      clearRunEndTimer(entry);
      if (!view.busy) {
        entry.endRemaining = TOAST_DISMISS_MS;
        if (!entry.hovered && !entry.focused) armRunEndTimer(entry, TOAST_DISMISS_MS);
      }
    }

    function dropRunToast(entry) {
      clearRunEndTimer(entry);
      entry.hovered = false;
      entry.focused = false;
      if (entry.toastEl) entry.toastEl.remove();
      entry.toastEl = null;
      if (core.isTerminal(entry.state.phase)) {
        const id = entry.state.runId;
        if (runs.get(id) === entry) {
          if (entry.timer !== null) clearT(entry.timer);
          entry.timer = null;
          if (entry.ctl) { try { entry.ctl.abort(); } catch {} entry.ctl = null; }
        }
        const s = entry.state;
        const keepForUndo = Boolean(
          s.mine
          && s.undoable
          && s.changed > 0
          && ['done', 'cancelled', 'partial', 'interrupted'].includes(s.phase)
          && myRuns.includes(id),
        );
        if (!keepForUndo) {
          if (runs.get(id) === entry) runs.delete(id);
          const idx = myRuns.indexOf(id);
          if (idx !== -1) myRuns.splice(idx, 1);
        }
      }
    }

    async function stopRun(entry) {
      update(entry, { type: 'stopRequested' });
      try {
        const answer = await api.cancel(entry.state.runId);
        if (answer.unchanged) update(entry, { type: 'stopUnchanged' });
      } catch (err) {
        update(entry, { type: 'stopUnchanged' });
        toast(core.errorWords(err), 'error');
      }
      if (!core.isTerminal(entry.state.phase) && entry.timer === null) schedulePoll(entry, core.POLL_MS);
    }

    async function undoRun(entry) {
      const n = entry.state.changed;
      if (n > core.CONFIRM_ABOVE) {
        const choice = await confirmAsk(
          `Put back changes to ${core.plural(n, 'song', 'songs')}?`,
          `This puts back what that change did to ${core.plural(n, 'song', 'songs')}.`,
          [{ id: 'go', label: 'Put back', primary: true }, { id: 'cancel', label: 'Cancel' }],
          'cancel',
        );
        if (choice !== 'go') return;
      }
      try {
        const undoId = await api.undo(entry.state.runId);
        update(entry, { type: 'undoStarted', undoRunId: undoId || entry.state.runId });
        schedulePoll(entry, 0);
      } catch (err) {
        toast(core.errorWords(err), 'error');
      }
    }

    async function finishRun(entry) {
      try {
        await api.finish(entry.state.runId);
        update(entry, { type: 'resumeStarted' });
        schedulePoll(entry, 0);
      } catch (err) {
        toast(core.errorWords(err), 'error');
      }
    }

    function showDetails(entry) {
      const s = entry.state;
      const row = item => `<li><strong>${esc(item.title || item.path || item.id || '')}</strong><span class="m-quiet">${esc(item.message || '')}</span></li>`;
      const parts = [];
      if (s.failed.length) parts.push(`<h3 class="m-insp-h">Couldn't be changed (${esc(core.fmtCount(s.failedCount))})</h3><ul class="m-list-plain">${s.failed.map(row).join('')}</ul>`);
      if (s.skipped.length) parts.push(`<h3 class="m-insp-h">Left as they were (${esc(core.fmtCount(s.skippedCount))})</h3><ul class="m-list-plain">${s.skipped.map(row).join('')}</ul>`);
      if (s.changedSince.length) parts.push(`<h3 class="m-insp-h">Changed since (${esc(core.fmtCount(s.changedSinceCount))})</h3><ul class="m-list-plain">${s.changedSince.map(row).join('')}</ul>`);
      openModal('Details', parts.join('') || '<p class="m-modal-lead">Nothing more to show.</p>', null, { wide: true });
    }

    function runAction(entry, id) {
      if (id === 'stop') stopRun(entry);
      else if (id === 'undo' || id === 'putBack') undoRun(entry);
      else if (id === 'resume' || id === 'finish') finishRun(entry);
      else if (id === 'details') showDetails(entry);
    }

    function trackSummary(run) {
      const id = String(run?.runId || '');
      if (!id) return null;
      if (!runs.has(id)) {
        startRun(id, { total: Number(run.total) || 0, noun: 'songs', mine: false });
        const entry = runs.get(id);
        if (entry) update(entry, { type: 'polled', run });
      }
      return runs.get(id) || null;
    }

    async function loadRuns() {
      try {
        const r = await api.runs();
        if (destroyed) return;
        for (const run of [r.active, ...r.queued].filter(Boolean)) trackSummary(run);
      } catch {
        // The lists work without the run list; Changes reads it again when opened
      }
    }

    async function showChanges() {
      let r;
      try {
        r = await api.runs();
      } catch (err) {
        toast(core.errorWords(err), 'error');
        return;
      }
      const all = [...[r.active, ...r.queued].filter(Boolean), ...r.recent];
      const rowHtml = run => {
        const state = core.runReducer(core.initialRun(String(run.runId), { total: Number(run.total) || 0 }), { type: 'polled', run });
        const view = core.runView(state);
        const when = fmtDate(run.finishedAt || run.startedAt);
        return `<li class="m-run-row">
          <div class="m-run-text"><strong>${esc(run.label || `Change to ${core.plural(Number(run.total) || 0, 'song', 'songs')}`)}</strong>
          <span class="m-quiet">${esc([view.text, run.startedBy, when].filter(Boolean).join(' · '))}</span></div>
          <div class="m-run-acts">${view.actions.filter(a => a.id !== 'details').map(a => `<button type="button" class="btn btn-sm" data-m-runlist="${esc(a.id)}" data-m-run-id="${esc(run.runId)}">${esc(a.label)}</button>`).join('')}</div>
        </li>`;
      };
      openModal('Changes', `<div class="m-modal">${all.length
        ? `<ul class="m-run-list">${all.map(rowHtml).join('')}</ul>`
        : '<p class="m-modal-lead">No library changes in the last 30 days.</p>'}</div>`, bodyEl => {
        bodyEl.querySelector('.m-modal').addEventListener('click', ev => {
          const btn = ev.target.closest('[data-m-runlist]');
          if (!btn) return;
          const run = all.find(x => String(x.runId) === btn.dataset.mRunId);
          const entry = trackSummary(run);
          closeModal();
          if (entry) runAction(entry, btn.dataset.mRunlist);
        });
      }, { wide: true });
    }

    function handleUndoKey(ev) {
      if (destroyed) return false;
      const t = ev?.target;
      const inManage = Boolean(t?.closest && t.closest('[data-m-grid], .m-list, .m-bar, .m-inspector, .m-run-toast'));
      if (!core.undoKeyAllowed(ev, { inManage })) return false;
      for (let i = myRuns.length - 1; i >= 0; i -= 1) {
        const entry = runs.get(myRuns[i]);
        const s = entry?.state;
        if (s && ['done', 'cancelled', 'partial', 'interrupted'].includes(s.phase) && s.undoable && s.changed > 0) {
          undoRun(entry);
          return true;
        }
      }
      return false;
    }

    // ── The list view ───────────────────────────────────────────────
    function createSelection() {
      let all = null;
      const ids = new Map();
      return {
        has: id => (all ? !all.exclude.has(String(id)) : ids.has(String(id))),
        count: () => (all ? Math.max(0, all.total - all.exclude.size) : ids.size),
        add(item) {
          const id = String(item.id);
          if (all) all.exclude.delete(id);
          else ids.set(id, item);
        },
        remove(item) {
          const id = String(item.id);
          if (all) all.exclude.add(id);
          else ids.delete(id);
        },
        // atLeast: the server counted only up to its ceiling, so total is a floor ("10,000+")
        selectAll(rules, total, atLeast = false) {
          ids.clear();
          all = { rules: JSON.parse(JSON.stringify(rules)), total: Number(total) || 0, atLeast: Boolean(atLeast), exclude: new Set() };
        },
        clear() {
          ids.clear();
          all = null;
        },
        isAll: () => Boolean(all),
        atLeast: () => Boolean(all && all.atLeast),
        items: () => [...ids.values()],
        // Rows read again replace the selected ones they match, so a later change sends the
        // files' new stamps
        refresh(fresh) {
          if (all) return;
          for (const item of fresh || []) {
            const id = String(item?.id ?? '');
            if (id && ids.has(id)) ids.set(id, item);
          }
        },
        // A change just ended, so every stamp held may be stale: they are dropped until the
        // rows come back
        clearStamps() {
          for (const [id, item] of ids) {
            if (item && item.stamp) {
              const copy = { ...item };
              delete copy.stamp;
              ids.set(id, copy);
            }
          }
        },
        snapshot() {
          if (all) return { mode: 'all', rules: all.rules, excludeIds: [...all.exclude], total: all.total };
          const stamps = {};
          for (const [id, item] of ids) if (item && item.stamp) stamps[id] = item.stamp;
          return { mode: 'ids', ids: [...ids.keys()], stamps };
        },
        restore(saved) {
          this.clear();
          if (!saved) return;
          if (saved.all) all = { rules: saved.all.rules, total: saved.all.total, atLeast: Boolean(saved.all.atLeast), exclude: new Set(saved.all.exclude) };
          else for (const item of saved.items || []) ids.set(String(item.id), item);
        },
        save: () => (all
          ? { all: { rules: all.rules, total: all.total, atLeast: all.atLeast, exclude: [...all.exclude] } }
          : { items: [...ids.values()] }),
      };
    }

    function createListView(kind, route) {
      const stage = deps.stageEl();
      const isAdmin = caps.canManage;
      const nouns = NOUNS[kind];
      let banner = '';
      let raw = {};
      if (route.state) {
        const decoded = core.decodeState(route.state);
        if (decoded.ok) raw = decoded.value;
        else banner = decoded.message;
      }
      const state = core.normalizeListState(raw, kind, isAdmin);
      const defaults = JSON.stringify(core.normalizeListState({}, kind, isAdmin));
      const model = core.createListModel();
      const sel = createSelection();
      let key = '';
      let gen = 0;
      let ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
      let loading = false;
      let restoring = false;
      let error = '';
      let version = 0;
      let painted = { first: -1, last: -1, version: -1 };
      // The height a row not drawn yet is given; drawn rows keep their measured height
      let rowH = 44;
      let layoutKey = '';
      const heights = core.createRowHeights(rowH);
      let perRow = 1;
      let active = 0;
      let anchor = null;
      let lastAnchorId = null;
      let offerAll = false;
      let selectMode = false;
      let textTimer = null;
      let pendingScroll = null;
      let comingBack = false;
      let alive = true;
      const initialTablePrefs = core.readTablePrefs(tableStorage());
      let showArt = core.showArtFor(initialTablePrefs, kind);
      let colWidths = core.sanitizeColumnWidths(kind, initialTablePrefs.widths?.[kind], isAdmin);
      let activeResize = null;
      let suppressSortClick = false;
      let suppressSortTimer = null;

      function saveTablePrefs() {
        const storage = tableStorage();
        const current = core.readTablePrefs(storage);
        const next = core.setShowArt(current, kind, showArt);
        next.widths[kind] = { ...colWidths };
        core.writeTablePrefs(storage, next);
      }

      function widthsSignature() {
        const keys = Object.keys(colWidths).sort();
        return keys.map(k => `${k}:${colWidths[k]}`).join(',');
      }

      function clearSuppressSortTimer() {
        if (suppressSortTimer !== null) clearT(suppressSortTimer);
        suppressSortTimer = null;
      }

      function armSuppressSortClick() {
        suppressSortClick = true;
        clearSuppressSortTimer();
        suppressSortTimer = setT(() => {
          suppressSortTimer = null;
          suppressSortClick = false;
        }, 0);
      }

      function consumeResizeClick(ev) {
        if (ev.target?.closest?.('[data-m-resize]')) return true;
        if (suppressSortClick) {
          suppressSortClick = false;
          clearSuppressSortTimer();
          return true;
        }
        return false;
      }

      function detachResizeListeners(drag) {
        if (win?.removeEventListener) {
          win.removeEventListener('pointermove', onResizeMove);
          win.removeEventListener('pointerup', onResizeUp);
          win.removeEventListener('pointercancel', onResizeCancel);
          win.removeEventListener('blur', onResizeCancel);
        }
        if (drag?.handle) {
          drag.handle.classList?.remove?.('is-active-resize');
          if (drag.pointerId !== undefined && typeof drag.handle.releasePointerCapture === 'function') {
            try { drag.handle.releasePointerCapture(drag.pointerId); } catch { }
          }
        }
        listEl.classList.remove('is-resizing');
        if (doc.body?.classList) doc.body.classList.remove('is-resizing');
      }

      function tableInnerWidth() {
        const gw = gridEl?.clientWidth || 0;
        if (gw > 12) return gw - 12;
        return headRow?.clientWidth || gw;
      }

      function applyColumnTrackTemplate() {
        listEl.style.setProperty('--m-cols', core.gridTemplateForColumns(columns(), colWidths, kind, tableInnerWidth()));
      }

      function measuredColWidth(colKey) {
        const cell = headRow?.querySelector?.(`[data-m-col-cell="${colKey}"]`);
        const rectW = typeof cell?.getBoundingClientRect === 'function' ? cell.getBoundingClientRect().width : 0;
        if (rectW > 0) return rectW;
        return colWidths[colKey] || core.columnBounds(kind, colKey).min;
      }

      function onResizeMove(ev) {
        if (!activeResize) return;
        const dx = (Number(ev.clientX) || 0) - activeResize.startX;
        if (!activeResize.moved) {
          if (Math.abs(dx) < 2) return;
          activeResize.moved = true;
        }
        const pair = core.resizePairWidths(kind, activeResize.colKey, activeResize.nextKey, activeResize.startLeft, activeResize.startRight, dx);
        if (!pair) return;
        if (pair.left === colWidths[activeResize.colKey] && pair.right === colWidths[activeResize.nextKey]) return;
        colWidths[activeResize.colKey] = pair.left;
        colWidths[activeResize.nextKey] = pair.right;
        activeResize.handle?.setAttribute?.('aria-valuenow', String(pair.left));
        applyColumnTrackTemplate();
      }

      function finishResize(commit) {
        if (!activeResize) return false;
        const drag = activeResize;
        activeResize = null;
        detachResizeListeners(drag);
        if (!commit || !drag.moved) {
          if (drag.prevLeft === undefined) delete colWidths[drag.colKey];
          else colWidths[drag.colKey] = drag.prevLeft;
          if (drag.prevRight === undefined) delete colWidths[drag.nextKey];
          else colWidths[drag.nextKey] = drag.prevRight;
          applyColumnTrackTemplate();
          return true;
        }
        saveTablePrefs();
        readRowHeight();
        version += 1;
        paint(true);
        armSuppressSortClick();
        return true;
      }

      function onResizeUp() { finishResize(true); }
      function onResizeCancel() { finishResize(false); }
      function cancelResize() { return finishResize(false); }

      function onGridPointerDown(ev) {
        if (isPhone() || state.view !== 'table') return;
        const handle = ev.target?.closest?.('[data-m-resize]');
        if (!handle) return;
        if (ev.button !== undefined && ev.button !== 0) return;
        const colKey = handle.dataset.mResize;
        const cols = columns();
        const idx = cols.findIndex(c => c.key === colKey);
        const nextCol = idx >= 0 ? cols[idx + 1] : null;
        if (!colKey || !nextCol) return;
        ev.preventDefault();
        ev.stopPropagation();
        if (activeResize) finishResize(false);
        const startLeft = measuredColWidth(colKey);
        const startRight = measuredColWidth(nextCol.key);
        activeResize = {
          colKey,
          nextKey: nextCol.key,
          handle,
          pointerId: ev.pointerId,
          startX: Number(ev.clientX) || 0,
          startLeft,
          startRight,
          prevLeft: colWidths[colKey],
          prevRight: colWidths[nextCol.key],
          moved: false,
        };
        handle.classList?.add?.('is-active-resize');
        if (ev.pointerId !== undefined && typeof handle.setPointerCapture === 'function') {
          try { handle.setPointerCapture(ev.pointerId); } catch { }
        }
        listEl.classList.add('is-resizing');
        if (doc.body?.classList) doc.body.classList.add('is-resizing');
        if (win?.addEventListener) {
          win.addEventListener('pointermove', onResizeMove);
          win.addEventListener('pointerup', onResizeUp);
          win.addEventListener('pointercancel', onResizeCancel);
          win.addEventListener('blur', onResizeCancel);
        }
      }

      function stepColumnResize(colKey, delta) {
        const cols = columns();
        const idx = cols.findIndex(c => c.key === colKey);
        const col = idx >= 0 ? cols[idx] : null;
        const nextCol = idx >= 0 ? cols[idx + 1] : null;
        if (!col || !nextCol) return;
        const pair = core.resizePairWidths(kind, col.key, nextCol.key, measuredColWidth(col.key), measuredColWidth(nextCol.key), delta);
        if (!pair || pair.dx === 0) return;
        colWidths[col.key] = pair.left;
        colWidths[nextCol.key] = pair.right;
        saveTablePrefs();
        applyLayout();
        renderHeadRow();
        version += 1;
        paint(true);
        announce(`${col.label} column ${pair.left} pixels`);
      }

      function resetColumnWidth(colKey) {
        if (!colKey || colWidths[colKey] === undefined) return;
        const col = columns().find(c => c.key === colKey);
        delete colWidths[colKey];
        saveTablePrefs();
        applyLayout();
        renderHeadRow();
        version += 1;
        paint(true);
        if (col) announce(`${col.label} column reset to default width`);
      }

      function resetAllWidths(withUndo = false) {
        if (!Object.keys(colWidths).length) return;
        const prev = { ...colWidths };
        colWidths = {};
        saveTablePrefs();
        applyLayout();
        renderHeadRow();
        version += 1;
        paint(true);
        announce('Column widths reset to default');
        if (withUndo) {
          deps.toast?.('Column widths reset.', 'info', {
            showArt: false,
            actionLabel: 'Undo',
            onAction: () => {
              if (!alive) return;
              colWidths = { ...prev };
              saveTablePrefs();
              applyLayout();
              renderHeadRow();
              version += 1;
              paint(true);
            },
          });
        }
      }

      function onGridDblClick(ev) {
        if (isPhone() || state.view !== 'table') return;
        const handle = ev.target?.closest?.('[data-m-resize]');
        if (!handle) return;
        ev.preventDefault();
        ev.stopPropagation();
        armSuppressSortClick();
        resetColumnWidth(handle.dataset.mResize);
      }

      stage.innerHTML = `
        ${headHtml(route.name, '<div class="m-controls" data-m-controls></div>')}
        ${banner ? `<p class="m-banner" role="alert">${esc(banner)}</p>` : ''}
        <div class="m-list-status" data-m-status></div>
        <section class="m-list" data-m-list data-m-kind="${kind}">
          <div class="m-grid" role="grid" tabindex="0" aria-multiselectable="true" aria-rowcount="1" aria-label="${esc(LIST_LABELS[kind])}" data-m-grid>
            <div class="m-headrow" role="row" aria-rowindex="1" data-m-headrow></div>
            <div class="m-spacer" role="rowgroup" data-m-spacer></div>
          </div>
          <div class="m-empty" data-m-empty hidden></div>
        </section>`;
      const listEl = stage.querySelector('[data-m-list]');
      const gridEl = stage.querySelector('[data-m-grid]');
      const headRow = stage.querySelector('[data-m-headrow]');
      const spacer = stage.querySelector('[data-m-spacer]');
      const statusEl = stage.querySelector('[data-m-status]');
      const emptyEl = stage.querySelector('[data-m-empty]');
      const controlsEl = stage.querySelector('[data-m-controls]');

      function columns() {
        const all = core.columnsFor(kind, isAdmin);
        return state.cols.map(k => all.find(c => c.key === k)).filter(Boolean);
      }

      function currentRules() {
        return core.rulesFromState(state, kind, isAdmin);
      }

      function listParams(cursor) {
        const rules = currentRules();
        const params = { kind, sort: state.sort, size: core.PAGE_SIZE };
        if (rules.rules.length) params.rules = rules;
        if (cursor !== null && cursor !== undefined) params.cursor = cursor;
        return params;
      }

      function writeHash() {
        const plain = JSON.stringify(state) === defaults;
        const hash = plain ? `#/${route.name}` : `#/${route.name}?s=${core.encodeState(state)}`;
        key = hash;
        if (win?.history?.replaceState && win.location && win.location.hash !== hash) {
          win.history.replaceState(win.history.state, '', hash);
        }
      }

      // ── Header controls ───────────────────────────────────────────
      function renderControls() {
        const n = core.filterCount(state);
        const chips = core.chipsFor(kind, isAdmin).filter(c => state.chips.includes(c.id));
        const sorts = core.SORTS[kind] || [];
        const sortKnown = sorts.some(s => s.value === state.sort);
        controlsEl.innerHTML = `
          <label class="m-search m-desk-only">
            <svg class="ic" aria-hidden="true"><use href="#pi-search"/></svg>
            <span class="sr-only">Filter ${esc(nouns[1])}</span>
            <input type="search" data-m-text value="${esc(state.text)}" placeholder="Filter ${esc(nouns[1])}" autocomplete="off" />
          </label>
          <span class="m-active-chips m-desk-only">${chips.map(c => `<button type="button" class="pill active m-chip-on" data-m-chip-off="${c.id}" aria-label="Remove filter: ${esc(c.label)}"><svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>${esc(c.label)}</button>`).join('')}${state.rules ? '<button type="button" class="pill active m-chip-on" data-m-rules-off aria-label="Remove the custom rules"><svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>Custom rules</button>' : ''}</span>
          <button type="button" class="m-ctl" data-m-open="filters" aria-haspopup="dialog" aria-expanded="false"><svg class="ic" aria-hidden="true"><use href="#pi-filter"/></svg>${n ? `Filters (${n})` : 'Filters'}</button>
          <label class="m-sort"><span class="sr-only">Sort</span>
            <select class="sort-select" data-m-sort>
              ${sortKnown ? '' : `<option value="${esc(state.sort)}" selected>Custom order</option>`}
              ${sorts.map(s => `<option value="${esc(s.value)}"${s.value === state.sort ? ' selected' : ''}>${esc(s.label)}</option>`).join('')}
            </select>
          </label>
          ${state.view === 'table' ? '<button type="button" class="m-ctl m-desk-only" data-m-open="columns" aria-haspopup="dialog" aria-expanded="false"><svg class="ic" aria-hidden="true"><use href="#pi-columns"/></svg>Columns</button>' : ''}
          ${caps.canManage ? `<button type="button" class="m-ctl${selectMode || sel.count() > 0 ? ' is-active' : ''}" data-m-toggle-select aria-pressed="${selectMode || sel.count() > 0}"><svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>Select</button>` : ''}
          <button type="button" class="icon-btn icon-btn-sm m-ctl-more" data-m-open="more" aria-haspopup="dialog" aria-expanded="false" aria-label="More"><svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg></button>
          <div class="m-switch" role="radiogroup" aria-label="View">
            ${['grid', 'table'].map(v => `<button type="button" role="radio" class="m-switch-opt${state.view === v ? ' is-on' : ''}" aria-checked="${state.view === v}" data-m-view="${v}" aria-label="${v === 'grid' ? 'Grid' : 'Table'}"><svg class="ic m-switch-check" aria-hidden="true"><use href="#pi-check"/></svg><svg class="ic" aria-hidden="true"><use href="#${v === 'grid' ? 'pi-grid' : 'pi-rows'}"/></svg></button>`).join('')}
          </div>`;
      }

      function syncStickyHead() {
        if (!headRow || state.view !== 'table' || headRow.hidden) {
          headRow?.classList?.remove?.('is-stuck');
          return;
        }
        const scrollY = Number(win?.scrollY) || 0;
        if (scrollY <= 4) {
          headRow.classList?.remove?.('is-stuck');
          return;
        }
        const headRect = typeof headRow.getBoundingClientRect === 'function' ? headRow.getBoundingClientRect() : null;
        const gridRect = typeof gridEl.getBoundingClientRect === 'function' ? gridEl.getBoundingClientRect() : null;
        const stickyTop = typeof getComputedStyle === 'function' ? parseFloat(getComputedStyle(headRow).top) : NaN;
        const threshold = Number.isFinite(stickyTop) ? stickyTop : 44;
        const stuck = Boolean(headRect && gridRect && gridRect.top < threshold - 1 && headRect.top <= threshold + 2);
        if (stuck) headRow.classList?.add?.('is-stuck');
        else headRow.classList?.remove?.('is-stuck');
      }

      function renderHeadRow() {
        if (state.view !== 'table') {
          headRow.hidden = true;
          syncStickyHead();
          return;
        }
        let restoreSel = '';
        const ae = doc.activeElement;
        if (ae && typeof headRow.contains === 'function' && headRow.contains(ae)) {
          if (ae.dataset?.mHeadcheck !== undefined) restoreSel = '[data-m-headcheck]';
          else if (ae.dataset?.mSortcol) restoreSel = `[data-m-sortcol="${ae.dataset.mSortcol}"]`;
          else if (ae.dataset?.mResize) restoreSel = `[data-m-resize="${ae.dataset.mResize}"]`;
        }
        headRow.hidden = false;
        const loaded = model.loadedItems();
        const allOn = loaded.length > 0 && loaded.every(i => sel.has(i.id));
        const someOn = !allOn && loaded.some(i => sel.has(i.id));
        const checkedState = allOn ? 'true' : someOn ? 'mixed' : 'false';
        const sortKey = state.sort.split(',')[0] || '';
        const cols = columns();
        headRow.innerHTML = `
          <div class="m-cell m-c-check" role="columnheader"><button type="button" role="checkbox" aria-checked="${checkedState}" class="m-check${allOn ? ' is-on' : someOn ? ' is-some' : ''}" data-m-headcheck aria-label="${allOn ? 'Clear the selection' : `Select the loaded ${esc(nouns[1])}`}"><svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg></button></div>
          ${cols.map((col, idx) => {
            const sorted = col.sort && (sortKey === col.sort || sortKey === `-${col.sort}`);
            const dir = sorted ? (sortKey.startsWith('-') ? 'descending' : 'ascending') : 'none';
            const label = col.sort ? `<button type="button" class="m-colhead" data-m-sortcol="${col.key}">${esc(col.label)}${sorted ? `<svg class="ic m-sort-dir${dir === 'descending' ? ' is-down' : ''}" aria-hidden="true"><use href="#pi-chev-up"/></svg>` : ''}</button>` : `<span class="m-colhead">${esc(col.label)}</span>`;
            const bounds = core.columnBounds(kind, col.key);
            const curW = colWidths[col.key] || bounds.min;
            const resizer = idx < cols.length - 1
              ? `<span class="m-col-resize" role="separator" aria-orientation="vertical" aria-label="Resize ${esc(col.label)} column" aria-valuemin="${bounds.min}" aria-valuemax="${bounds.max}" aria-valuenow="${curW}" tabindex="0" data-m-resize="${col.key}" title="Drag to resize · Double-click to reset"></span>`
              : '';
            return `<div class="m-cell m-c-${col.key}${col.num ? ' is-num' : ''}" role="columnheader" data-m-col-cell="${col.key}" aria-sort="${dir}">${label}${resizer}</div>`;
          }).join('')}
          <div class="m-cell m-c-act" role="columnheader"><span class="sr-only">Play</span></div>`;
        if (restoreSel) headRow.querySelector?.(restoreSel)?.focus?.({ preventScroll: true });
        syncStickyHead();
      }

      function renderStatus() {
        const total = model.total();
        const parts = [];
        if (model.started() && !error) parts.push(`<span class="page-count">${esc(core.countWords(total, model.totalAtLeast(), nouns[0], nouns[1]))}</span>`);
        if (state.view === 'grid' && model.loadedCount() && !sel.count()) parts.push('<button type="button" class="m-link" data-m-select-mode>Select</button>');
        if (error) parts.push(`<span class="m-status-error" role="alert">${esc(error)}</span><button type="button" class="btn btn-sm" data-m-retry>Try again</button>`);
        statusEl.innerHTML = parts.join('');
        const empty = model.started() && !loading && !error && model.loadedCount() === 0 && !model.hasMore();
        emptyEl.hidden = !empty;
        if (empty) {
          const filtered = core.filterCount(state) > 0;
          emptyEl.innerHTML = `<div class="state-card">
            <h3>${filtered ? 'No results' : `No ${esc(nouns[1])} yet`}</h3>
            <p>${filtered ? `No ${esc(nouns[1])} match these filters.` : `${esc(LIST_LABELS[kind])} appear once a library scan finds music.`}</p>
            ${filtered ? '<button type="button" class="btn" data-m-clear-filters>Clear filters</button>' : ''}
          </div>`;
        }
      }

      // ── Rows and cards ────────────────────────────────────────────
      function cellText(colKey, item) {
        if (kind === 'song') {
          switch (colKey) {
            case 'title': return item.title || '';
            case 'artist': return item.artist || '';
            case 'album': return item.album || '';
            case 'albumartist': return item.albumArtist || item.displayAlbumArtist || '';
            case 'genre': return item.genre || (Array.isArray(item.genres) ? item.genres.map(g => g.name).join(', ') : '');
            case 'year': return item.year ? String(item.year) : '';
            case 'track': return item.track ? (Number(item.discNumber) > 1 ? `${item.discNumber}-${item.track}` : String(item.track)) : '';
            case 'duration': return item.duration ? fmtTime(item.duration) : '';
            case 'playcount': return item.playCount ? core.fmtCount(item.playCount) : '';
            case 'rating': return ratingText(item.userRating);
            case 'added': return fmtDate(item.created);
            case 'format': return formatText(item);
            case 'path': return item.path || '';
            default: return '';
          }
        }
        if (kind === 'album') {
          switch (colKey) {
            case 'title': return item.name || item.album || '';
            case 'artist': return item.artist || '';
            case 'year': return item.year ? String(item.year) : '';
            case 'genre': return item.genre || '';
            case 'songs': return item.songCount ? core.fmtCount(item.songCount) : '';
            case 'duration': return item.duration ? fmtTime(item.duration) : '';
            case 'rating': return ratingText(item.userRating);
            case 'added': return fmtDate(item.created);
            default: return '';
          }
        }
        switch (colKey) {
          case 'title': return item.name || '';
          case 'albums': return item.albumCount ? core.fmtCount(item.albumCount) : '';
          case 'rating': return ratingText(item.userRating);
          case 'added': return fmtDate(item.created);
          default: return '';
        }
      }

      function flagsHtml(item) {
        const flags = [];
        if (item.missing) flags.push('<span class="m-flag">Missing</span>');
        if (item.readError) flags.push('<span class="m-flag">Can\'t be read</span>');
        return flags.join('');
      }

      function subText(item) {
        if (kind === 'song') return [item.artist, item.album].filter(Boolean).join(' · ');
        if (kind === 'album') return [item.artist, item.year].filter(Boolean).join(' · ');
        return item.albumCount ? core.plural(item.albumCount, 'album', 'albums') : '';
      }

      function thumbHtml(item, size) {
        const url = item.coverArt ? deps.coverArtUrl(item.coverArt, size) : '';
        const icon = kind === 'artist' ? 'pi-users' : 'pi-note';
        const fallback = `<span class="art-fallback" aria-hidden="true"><svg class="ic"><use href="#${icon}"/></svg></span>`;
        return `${fallback}${url ? `<img src="${esc(url)}" alt="" data-art-img="1" loading="lazy" decoding="async" />` : ''}`;
      }

      function rowArtHtml(item, i) {
        const url = item.coverArt ? deps.coverArtUrl(item.coverArt, 80) : '';
        const icon = kind === 'artist' ? 'pi-users' : 'pi-note';
        const fallback = `<span class="art-fallback" aria-hidden="true"><svg class="ic"><use href="#${icon}"/></svg></span>`;
        const img = url ? `<img src="${esc(url)}" alt="" data-art-img="1" loading="lazy" decoding="async" />` : '';
        const songFx = kind === 'song'
          ? `<span class="m-row-now" aria-hidden="true"><span class="eq-bars"><i></i><i></i><i></i></span></span><span class="m-art-play" data-m-art-play="${i}" aria-hidden="true"><svg class="ic ic-play"><use href="#pi-play"/></svg><svg class="ic ic-pause"><use href="#pi-pause"/></svg></span>`
          : '';
        return `<span class="m-row-art${kind === 'artist' ? ' is-round' : ''}">${fallback}${img}${songFx}</span>`;
      }

      const rowId = i => `m-row-${i}`;

      // A row that holds its item is measured once drawn (data-m-measure); placeholders are not
      function rowHtml(i) {
        const item = model.itemAt(i);
        const top = heights.topOf(i);
        if (!item) {
          return `<div class="m-row is-skeleton" role="row" aria-hidden="true" style="transform:translateY(${top}px)"><div class="m-cell m-c-check"></div><div class="m-cell m-sk"><span class="sk-line"></span></div></div>`;
        }
        const id = String(item.id);
        const on = sel.has(id);
        const title = cellText('title', item);
        const cls = `m-row${on ? ' is-selected' : ''}${i === active ? ' is-active' : ''}${item.missing ? ' is-missing' : ''}`;
        const check = `<div class="m-cell m-c-check" role="gridcell" data-m-check><span class="m-check${on ? ' is-on' : ''}" aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span></div>`;
        const menuBtn = `<button type="button" class="icon-btn icon-btn-sm m-row-menu" data-m-row-menu="${i}" tabindex="-1" aria-label="More actions for ${esc(title)}" title="More actions"><svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg></button>`;
        const play = `<div class="m-cell m-c-act" role="gridcell"><button type="button" class="icon-btn icon-btn-sm m-play" data-m-play="${i}" tabindex="-1" aria-label="Play ${esc(title)}"><svg class="ic" aria-hidden="true"><use href="#pi-play"/></svg></button>${menuBtn}</div>`;
        if (isPhone()) {
          const isSong = kind === 'song';
          const now = isSong ? deps.nowPlaying?.() : null;
          const playing = now && String(now.id) === id ? ` is-playing${now.playing ? '' : ' is-paused'}` : '';
          const loved = item.starred ? '<svg class="ic track-loved is-on" role="img" aria-label="Favorite"><use href="#pi-heart-fill"/></svg>' : '';
          const bars = isSong ? '<span class="m-now" aria-hidden="true"><span class="eq-bars"><i></i><i></i><i></i></span></span>' : '';
          const end = isSong ? `<div class="m-cell m-c-len" role="gridcell">${esc(cellText('duration', item))}</div><div class="m-cell m-c-act" role="gridcell">${menuBtn}</div>` : play;
          return `<div class="${cls} is-two${playing}" role="row" id="${rowId(i)}" aria-rowindex="${i + 2}" aria-selected="${on}" data-m-index="${i}" data-m-id="${esc(id)}" data-m-measure style="transform:translateY(${top}px)">
            ${check}
            <div class="m-cell m-c-two" role="gridcell">
              <span class="m-thumb${kind === 'artist' ? ' is-round' : ''}">${thumbHtml(item, 80)}${bars}</span>
              <span class="m-two"><span class="m-two-title" title="${esc(title)}">${esc(title)}${flagsHtml(item)}</span><span class="m-two-sub">${loved}${esc(subText(item))}</span></span>
            </div>
            ${end}
          </div>`;
        }
        const now = kind === 'song' ? deps.nowPlaying?.() : null;
        const playingCls = now && String(now.id) === id ? ` is-playing${now.playing ? '' : ' is-paused'}` : '';
        const cells = columns().map(col => {
          const text = cellText(col.key, item);
          const extra = col.key === 'title' ? flagsHtml(item) : '';
          if (col.key === 'title' && showArt) {
            return `<div class="m-cell m-c-${col.key}" role="gridcell" title="${esc(text)}"><span class="m-title-wrap">${rowArtHtml(item, i)}<span class="m-title-text">${esc(text)}${extra}</span></span></div>`;
          }
          if (col.key === 'title' && kind === 'song') {
            return `<div class="m-cell m-c-${col.key}" role="gridcell" title="${esc(text)}"><span class="m-title-wrap"><span class="m-row-now-inline" aria-hidden="true"><span class="eq-bars"><i></i><i></i><i></i></span></span><span class="m-title-text">${esc(text)}${extra}</span></span></div>`;
          }
          return `<div class="m-cell m-c-${col.key}${col.num ? ' is-num' : ''}" role="gridcell" title="${esc(text)}">${esc(text)}${extra}</div>`;
        }).join('');
        return `<div class="${cls}${playingCls}" role="row" id="${rowId(i)}" aria-rowindex="${i + 2}" aria-selected="${on}" data-m-index="${i}" data-m-id="${esc(id)}" data-m-measure style="transform:translateY(${top}px)">${check}${cells}${play}</div>`;
      }

      function cardHtml(i) {
        const item = model.itemAt(i);
        if (!item) return '<div class="m-card is-skeleton" role="gridcell" aria-hidden="true"><div class="m-card-art"></div><span class="sk-line"></span></div>';
        const id = String(item.id);
        const on = sel.has(id);
        const title = cellText('title', item);
        return `<div class="m-card${on ? ' is-selected' : ''}${i === active ? ' is-active' : ''}" role="gridcell" id="${rowId(i)}" aria-selected="${on}" data-m-index="${i}" data-m-id="${esc(id)}">
          <div class="m-card-art${kind === 'artist' ? ' is-round' : ''}">${thumbHtml(item, 320)}
            <span class="m-check${on ? ' is-on' : ''}" data-m-check aria-hidden="true"><svg class="ic"><use href="#pi-check"/></svg></span>
            <button type="button" class="m-card-menu" data-m-row-menu="${i}" tabindex="-1" aria-label="More actions for ${esc(title)}" title="More actions"><svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg></button>
            <button type="button" class="m-card-play" data-m-play="${i}" tabindex="-1" aria-label="Play ${esc(title)}"><svg class="ic" aria-hidden="true"><use href="#pi-play"/></svg></button>
          </div>
          <div class="m-card-title">${esc(title)}${flagsHtml(item)}</div>
          <div class="m-card-sub">${esc(subText(item))}</div>
        </div>`;
      }

      function gridRowHtml(r) {
        let cards = '';
        let whole = true;
        for (let c = 0; c < perRow; c += 1) {
          const i = r * perRow + c;
          if (i >= itemCount()) break;
          if (!model.itemAt(i)) whole = false;
          cards += cardHtml(i);
        }
        return `<div class="m-gridrow" role="row" aria-rowindex="${r + 1}"${whole ? ' data-m-measure' : ''} style="transform:translateY(${heights.topOf(r)}px);grid-template-columns:repeat(${perRow}, minmax(0, 1fr))">${cards}</div>`;
      }

      // Loaded rows plus a short run of placeholders while more can come
      function itemCount() {
        const loaded = model.loadedCount();
        if (error) return loaded;
        if (!model.started()) return SKELETON_ROWS * perRow;
        if (!model.hasMore()) return loaded;
        return loaded + Math.min(SKELETON_ROWS * perRow, Math.max(perRow, model.total() - loaded));
      }

      function rowCount() {
        return Math.ceil(itemCount() / perRow);
      }

      // The estimate for rows not drawn yet. A change of view, width, phone layout or columns
      // rewraps every row, so the measured heights are forgotten then.
      function readRowHeight() {
        const width = gridEl.clientWidth || 900;
        if (state.view === 'grid') {
          perRow = Math.max(1, Math.floor((width + GRID_GAP_X) / (GRID_MIN + GRID_GAP_X)));
          const cardW = (width - GRID_GAP_X * (perRow - 1)) / perRow;
          rowH = Math.round(cardW + GRID_TEXT + GRID_GAP_Y);
        } else {
          perRow = 1;
          const value = typeof getComputedStyle === 'function' ? parseFloat(getComputedStyle(listEl).getPropertyValue('--m-row-h')) : NaN;
          rowH = Number.isFinite(value) && value > 0 ? value : 44;
        }
        const next = `${state.view}:${perRow}:${Math.round(width)}:${isPhone()}:${showArt ? 1 : 0}:${state.cols.join(',')}:${widthsSignature()}`;
        if (next !== layoutKey) {
          layoutKey = next;
          heights.reset(rowH);
        }
      }

      function applyLayout() {
        listEl.dataset.mView = state.view;
        listEl.dataset.mArt = showArt ? 'on' : 'off';
        listEl.classList.toggle('is-select-mode', selectMode || sel.count() > 0);
        applyColumnTrackTemplate();
        readRowHeight();
        syncStickyHead();
      }

      // Drawn rows are measured. When one is taller or shorter than its estimate, the rows below
      // it move, and the page scrolls by the same amount so the row at the top of the view stays
      // where the person was reading.
      function measurePainted(first, top) {
        const anchorRow = heights.anchorAt(top);
        const drawn = spacer.children || [];
        let moved = false;
        for (let k = 0; k < drawn.length; k += 1) {
          const el = drawn[k];
          if (!el.hasAttribute('data-m-measure')) continue;
          if (heights.measure(first + k, el.offsetHeight || el.getBoundingClientRect().height)) moved = true;
        }
        if (!moved) return;
        for (let k = 0; k < drawn.length; k += 1) {
          drawn[k].style.transform = `translateY(${heights.topOf(first + k)}px)`;
        }
        spacer.style.height = `${heights.total()}px`;
        const shift = heights.topOf(anchorRow.index) + anchorRow.offset - top;
        if (top > 0 && Math.abs(shift) >= 0.5 && typeof win.scrollBy === 'function') win.scrollBy(0, shift);
      }

      function paint(force) {
        if (!alive) return;
        syncStickyHead();
        const rows = rowCount();
        heights.setCount(rows);
        spacer.style.height = `${heights.total()}px`;
        gridEl.setAttribute('aria-rowcount', String(state.view === 'table' ? model.total() + 1 : rows));
        const rect = spacer.getBoundingClientRect();
        const viewH = win.innerHeight || 800;
        const top = Math.max(0, -rect.top);
        const first = Math.max(0, heights.indexAt(top) - 8);
        const last = Math.min(rows - 1, heights.indexAt(top + viewH) + 8);
        if (!force && first === painted.first && last === painted.last && painted.version === version) return;
        painted = { first, last, version };
        let html = '';
        for (let r = first; r <= last; r += 1) {
          html += state.view === 'grid' ? gridRowHtml(r) : rowHtml(r);
        }
        spacer.innerHTML = html;
        measurePainted(first, top);
        if (model.loadedCount()) gridEl.setAttribute('aria-activedescendant', rowId(active));
        else gridEl.removeAttribute('aria-activedescendant');
        const firstIndex = first * perRow;
        const lastIndex = Math.min(model.loadedCount() - 1, (last + 1) * perRow - 1);
        if (model.hasMore() && !loading && !error && lastIndex >= model.loadedCount() - perRow * 20) loadMore();
        if (model.loadedCount()) {
          model.dropFar(firstIndex);
          const missing = model.missingPages(firstIndex, Math.max(firstIndex, lastIndex));
          if (missing.length && !restoring) restorePages(missing);
        }
      }

      // ── Loading ───────────────────────────────────────────────────
      function fetchPage(cursor, signal) {
        return api.list(listParams(cursor), { signal });
      }

      async function loadMore() {
        if (loading || !alive || (model.started() && !model.hasMore())) return;
        loading = true;
        error = '';
        const mine = gen;
        const cursor = model.started() ? model.nextCursor() : null;
        try {
          const page = await core.fetchFilledPage(fetchPage, cursor, { signal: ctl ? ctl.signal : null, isCurrent: () => alive && mine === gen });
          if (!page || mine !== gen) return;
          model.addPage(cursor, page.items, page.next, page.total, page.atLeast);
          sel.refresh(page.items);
          version += 1;
        } catch (err) {
          if (mine !== gen || err?.aborted) return;
          error = core.errorWords(err);
        } finally {
          if (mine === gen && alive) {
            loading = false;
            renderStatus();
            renderHeadRow();
            paint(true);
            continueScroll();
          }
        }
      }

      // Pages dropped while far away are read again when they come near. Only pages that came
      // back repaint: a failed read leaves its placeholders until the next scroll asks again,
      // so a server that keeps failing is never asked in a tight loop.
      async function restorePages(pages) {
        restoring = true;
        const mine = gen;
        let restored = 0;
        try {
          for (const p of pages) {
            const page = await core.fetchFilledPage(fetchPage, model.cursorOf(p), { signal: ctl ? ctl.signal : null, isCurrent: () => alive && mine === gen });
            if (!page || mine !== gen) return;
            model.restorePage(p, page.items);
            sel.refresh(page.items);
            restored += 1;
            version += 1;
          }
        } catch {
          // a page that fails to come back shows its placeholders until the next scroll
        } finally {
          if (mine === gen) {
            restoring = false;
            if (restored > 0) paint(true);
          }
        }
      }

      function bringTo(id, top) {
        const at = findIndexById(id);
        if (at < 0) return false;
        win.scrollBy({ top: spacer.getBoundingClientRect().top + heights.topOf(Math.floor(at / perRow)) - top, left: 0, behavior: 'instant' });
        paint(true);
        return true;
      }

      function continueScroll() {
        if (pendingScroll === null) return;
        const returnTo = deps.returnScroll?.();
        if (returnTo === 0 && comingBack) {
          pendingScroll = null;
          return;
        }
        const maxScroll = (doc.documentElement?.scrollHeight || 0) - (win.innerHeight || 0);
        if (pendingScroll <= maxScroll || !model.hasMore() || (!comingBack && model.pageCount() >= core.PAGES_KEPT)) {
          const y = pendingScroll;
          pendingScroll = null;
          comingBack = false;
          if (typeof win.scrollTo === 'function') win.scrollTo(0, y);
          return;
        }
        loadMore();
      }

      function restart() {
        gen += 1;
        if (ctl) ctl.abort();
        ctl = typeof AbortController !== 'undefined' ? new AbortController() : null;
        model.reset();
        heights.setCount(0);
        loading = false;
        restoring = false;
        error = '';
        active = 0;
        anchor = null;
        lastAnchorId = null;
        version += 1;
        writeHash();
        renderControls();
        renderHeadRow();
        renderStatus();
        applyLayout();
        paint(true);
        loadMore();
      }

      function reload() {
        const y = win.scrollY || 0;
        sel.clearStamps();
        const cleared = sel.isAll();
        if (cleared) {
          sel.clear();
          anchor = null;
          lastAnchorId = null;
          offerAll = false;
          selectMode = false;
          syncBar();
        }
        restart();
        pendingScroll = y;
        return cleared;
      }

      // ── Selection ─────────────────────────────────────────────────
      function announceCount() {
        const n = sel.count();
        announce(n ? `${core.fmtCount(n)} selected` : 'Selection cleared');
      }

      function syncSelectButton() {
        const btn = controlsEl.querySelector('[data-m-toggle-select]');
        if (!btn) return;
        const activeSelect = selectMode || sel.count() > 0;
        btn.classList.toggle('is-active', activeSelect);
        btn.setAttribute('aria-pressed', String(activeSelect));
      }

      function selectionChanged() {
        version += 1;
        listEl.classList.toggle('is-select-mode', selectMode || sel.count() > 0);
        syncSelectButton();
        renderHeadRow();
        renderStatus();
        paint(true);
        syncBar();
        announceCount();
        const i = inspector;
        if (i?.isOpen() && sel.count()) i.follow(selectionTarget());
      }

      function findIndexById(id) {
        if (id === null || id === undefined || id === '') return -1;
        const target = String(id);
        const count = model.loadedCount();
        for (let k = 0; k < count; k += 1) {
          const it = model.itemAt(k);
          if (it && String(it.id) === target) return k;
        }
        return -1;
      }

      function pick(i, { toggle = false, range = false } = {}) {
        const item = model.itemAt(i);
        if (!item) return;
        guardSelection(() => {
          if (range) {
            const anchorById = findIndexById(lastAnchorId);
            let from;
            if (lastAnchorId !== null) {
              if (anchorById >= 0) {
                from = anchorById;
                anchor = anchorById;
              } else {
                from = i;
                anchor = i;
                lastAnchorId = String(item.id);
              }
            } else {
              const candidate = anchor === null ? active : anchor;
              const anchorItem = model.itemAt(candidate);
              if (anchorItem) {
                from = candidate;
                anchor = candidate;
                lastAnchorId = String(anchorItem.id);
              } else {
                from = i;
                anchor = i;
                lastAnchorId = String(item.id);
              }
            }
            const [a, b] = from <= i ? [from, i] : [i, from];
            for (let k = a; k <= b; k += 1) {
              const it = model.itemAt(k);
              if (it) sel.add(it);
            }
          } else if (toggle) {
            if (sel.has(item.id)) sel.remove(item);
            else sel.add(item);
            anchor = i;
            lastAnchorId = String(item.id);
          }
          active = i;
          offerAll = false;
          selectionChanged();
        });
      }

      function allLoadedSelected() {
        const loaded = model.loadedItems();
        return loaded.length > 0 && loaded.every(it => sel.has(it.id));
      }

      function toggleLoaded() {
        guardSelection(() => {
          if (allLoadedSelected()) {
            sel.clear();
            anchor = null;
            lastAnchorId = null;
            offerAll = false;
            selectMode = false;
          } else {
            for (const it of model.loadedItems()) sel.add(it);
            offerAll = !sel.isAll() && (model.hasMore() || model.total() > model.loadedCount());
          }
          selectionChanged();
        });
      }

      function selectAllMatches() {
        guardSelection(() => {
          sel.selectAll(currentRules(), model.total(), model.totalAtLeast());
          offerAll = false;
          selectionChanged();
        });
      }

      function clearSelection() {
        guardSelection(() => {
          sel.clear();
          anchor = null;
          lastAnchorId = null;
          offerAll = false;
          selectMode = false;
          selectionChanged();
        });
      }

      function selectedLoaded() {
        if (!sel.isAll()) return sel.items();
        return model.loadedItems().filter(it => sel.has(it.id));
      }

      function selectionTarget() {
        if (!sel.count()) {
          const item = model.itemAt(active);
          if (!item) return null;
          const id = String(item.id);
          return { kind, ids: [id], items: [item], count: 1, selection: { mode: 'ids', ids: [id], stamps: item.stamp ? { [id]: item.stamp } : {} } };
        }
        const snap = sel.snapshot();
        if (snap.mode === 'ids') return { kind, ids: snap.ids, items: sel.items(), count: snap.ids.length, selection: snap };
        const loaded = selectedLoaded();
        return { kind, ids: loaded.map(it => String(it.id)), items: loaded, count: sel.count(), selection: snap };
      }

      // ── The bar ───────────────────────────────────────────────────
      function allHearted() {
        const items = selectedLoaded();
        return items.length > 0 && items.every(it => it.starred);
      }

      function barActions() {
        const n = sel.count();
        const out = [{ id: 'play', label: 'Play', icon: 'pi-play' }];
        if (kind !== 'artist') out.push({ id: 'playlist', label: 'Add to playlist', icon: 'pi-plus' });
        const hearted = allHearted();
        out.push({ id: 'heart', label: hearted ? 'Remove heart' : 'Heart', icon: hearted ? 'pi-heart-fill' : 'pi-heart' });
        if (caps.canManage) {
          if (kind !== 'artist') {
            out.push({ id: 'edit', label: 'Edit tags', icon: 'pi-pencil' });
            out.push({ id: 'cover', label: 'Fix cover', icon: 'pi-image' });
            out.push({ id: 'lookup', label: 'Look up', icon: 'pi-search' });
          }
          if (kind === 'artist' && n === 1) out.push({ id: 'picture', label: 'Picture', icon: 'pi-image' });
          if (kind === 'artist' && !sel.isAll() && n >= 2 && n <= 50) out.push({ id: 'merge', label: 'Merge', icon: 'pi-merge' });
          if (kind === 'song' && !sel.isAll() && n <= core.MAX_ENTRIES) out.push({ id: 'split', label: 'Split artist', icon: 'pi-merge' });
          if (kind !== 'artist') out.push({ id: 'remove', label: 'Remove', icon: 'pi-trash' });
        }
        return out;
      }

      function syncBar() {
        const n = sel.count();
        if (doc.body?.classList) doc.body.classList.toggle('is-selecting', n > 0);
        if (!n) {
          if (barEl) {
            barEl.remove();
            barEl = null;
          }
          syncRunSurfaces();
          return;
        }
        if (!barEl) {
          barEl = doc.createElement('div');
          barEl.className = 'm-bar';
          barEl.setAttribute('role', 'toolbar');
          barEl.setAttribute('aria-label', 'Selected items');
          barEl.addEventListener('click', onBarClick);
        }
        const actions = barActions();
        const total = model.total();
        barEl.innerHTML = `
          <span class="m-bar-count">${esc(`${core.fmtCount(n)}${sel.atLeast() ? '+' : ''} selected`)}</span>
          ${offerAll && !sel.isAll() ? `<button type="button" class="m-link m-bar-all" data-m-bar="all">Select all ${esc(core.fmtCount(total))}${model.totalAtLeast() ? '+' : ''} matches</button>` : ''}
          <span class="m-bar-status" data-m-bar-status role="status">${esc(preparing)}</span>
          <div class="m-bar-actions">
            ${actions.map((a, i) => `<button type="button" class="m-bar-btn${i >= 3 ? ' m-bar-extra' : ''}" data-m-bar="${a.id}"><svg class="ic" aria-hidden="true"><use href="#${a.icon}"/></svg><span>${esc(a.label)}</span></button>`).join('')}
            ${actions.length > 3 ? '<button type="button" class="m-bar-btn m-bar-more" data-m-bar="more" aria-label="More actions" aria-haspopup="dialog" aria-expanded="false"><svg class="ic" aria-hidden="true"><use href="#pi-dots"/></svg></button>' : ''}
          </div>
          <button type="button" class="btn btn-sm m-bar-done" data-m-bar="done">Done</button>`;
        placeBar();
        syncRunSurfaces();
      }

      function onBarClick(ev) {
        const runBtn = ev.target.closest('[data-m-bar-run]');
        if (runBtn) {
          const entry = runs.get(runBtn.dataset.mRunId);
          if (entry) runAction(entry, runBtn.dataset.mBarRun);
          return;
        }
        const btn = ev.target.closest('[data-m-bar]');
        if (!btn || !list) return;
        list.barAction(btn.dataset.mBar, btn);
      }

      function barAction(id, btn) {
        if (id === 'done') clearSelection();
        else if (id === 'all') selectAllMatches();
        else if (id === 'play') playSelection();
        else if (id === 'playlist') addToPlaylist();
        else if (id === 'heart') heartSelection();
        else if (id === 'edit' || id === 'cover' || id === 'lookup' || id === 'picture') openInspector(id);
        else if (id === 'merge') { const i = getInspector(); if (i) i.openMerge(sel.items()); }
        else if (id === 'split') { const i = getInspector(); if (i) i.openSplit(sel.snapshot().ids); }
        else if (id === 'remove') removeSelection();
        else if (id === 'more') openBarMore(btn);
      }

      function openBarMore(anchorBtn) {
        const extra = barActions().slice(3);
        openPop('bar', anchorBtn, `<div class="m-pop-list">${extra.map(a => `<button type="button" class="m-pop-item" data-m-bar-pop="${a.id}"><svg class="ic" aria-hidden="true"><use href="#${a.icon}"/></svg>${esc(a.label)}</button>`).join('')}</div>`, el => {
          el.addEventListener('click', ev => {
            const b = ev.target.closest('[data-m-bar-pop]');
            if (!b) return;
            closePop();
            barAction(b.dataset.mBarPop, null);
          });
        });
      }

      function openInspector(focus) {
        const target = selectionTarget();
        const i = getInspector();
        if (target && i) i.open({ ...target, focus });
      }

      // Play queues the selection in list order, up to the queue cap. With every match selected,
      // the matches are read from the server page by page, so songs past the loaded rows play
      // too; when the cap leaves some out, a note says how many are playing.
      async function playSelection() {
        if (kind === 'song' && sel.isAll()) {
          const snap = sel.snapshot();
          const atLeast = sel.atLeast();
          const matched = sel.count();
          const mine = gen;
          const params = cursor => {
            const p = { kind, sort: state.sort, size: core.PAGE_SIZE };
            if (snap.rules?.rules?.length) p.rules = snap.rules;
            if (cursor !== null && cursor !== undefined) p.cursor = cursor;
            return p;
          };
          barStatus(`Getting ${core.countWords(matched, atLeast, nouns[0], nouns[1])} ready to play...`);
          try {
            const items = await core.collectForQueue((cursor, signal) => api.list(params(cursor), { signal }), {
              exclude: snap.excludeIds,
              cap: core.QUEUE_CAP,
              signal: ctl ? ctl.signal : null,
              isCurrent: () => alive && mine === gen,
            });
            if (!items || !items.length) return;
            deps.playTracks(items, 0);
            const note = core.queueNote(matched, items.length, atLeast);
            if (note) toast(note, 'info', { showArt: false });
          } catch (err) {
            if (!err?.aborted) toast(core.errorWords(err), 'error');
          } finally {
            barStatus('');
          }
          return;
        }
        const items = selectedLoaded();
        if (!items.length) return;
        if (kind === 'song') {
          deps.playTracks(items.slice(0, core.QUEUE_CAP), 0);
          const note = core.queueNote(items.length, Math.min(items.length, core.QUEUE_CAP));
          if (note) toast(note, 'info', { showArt: false });
        } else if (deps.playItems) deps.playItems(kind, items.slice(0, 50));
      }

      function playAt(i) {
        const item = model.itemAt(i);
        if (!item) return;
        if (kind !== 'song') {
          if (deps.playItems) deps.playItems(kind, [item]);
          return;
        }
        const loaded = model.loadedItems();
        const at = loaded.indexOf(item);
        deps.playTracks(loaded.slice(at, at + 500), 0);
      }

      function openAt(i) {
        const item = model.itemAt(i);
        if (!item) return;
        if (kind === 'album') deps.openAlbum(String(item.id));
        else if (kind === 'artist') deps.openArtist(String(item.id));
        else playAt(i);
      }

      function preparingWords(part, parts) {
        barStatus(`Preparing ${core.countWords(sel.count(), sel.atLeast(), nouns[0], nouns[1])}... part ${part} of ${parts}`);
      }

      function bulkWords(res, verb) {
        const done = Number(res?.done ?? 0);
        const failed = Array.isArray(res?.failed) ? res.failed.length : Number(res?.failed || 0);
        return { done, failed, text: `${verb(done)}${failed ? ` ${core.fmtCount(failed)} couldn't be changed.` : ''}` };
      }

      async function heartSelection() {
        const action = allHearted() ? 'unstar' : 'star';
        const plan = core.planSelection(sel.snapshot());
        try {
          const res = await core.runWithSelection(api, plan, (f, o) => api.bulk({ kind, action, ...f }, o), { stagedKey: 'stage', onPart: preparingWords });
          const stamp = action === 'star' ? new Date().toISOString() : undefined;
          for (const it of selectedLoaded()) it.starred = stamp;
          const words = bulkWords(res, done => (action === 'star'
            ? `Added ${core.plural(done, nouns[0], nouns[1])} to Favorites.`
            : `Removed ${core.plural(done, nouns[0], nouns[1])} from Favorites.`));
          toast(words.text, words.failed && !words.done ? 'error' : 'info', { showArt: false });
          version += 1;
          paint(true);
          syncBar();
        } catch (err) {
          toast(core.errorWords(err), 'error');
        } finally {
          barStatus('');
        }
      }

      function addToPlaylist() {
        const user = deps.username();
        // A smart playlist fills itself from its rules, so songs can't be added to it by hand
        const mine = (deps.playlists() || []).filter(p => (!p.owner || p.owner === user) && p.octoSmart !== true);
        const html = `<div class="m-modal">
          ${mine.length ? `<div class="modal-list">${mine.map(p => `<button type="button" class="modal-option" data-m-pl="${esc(p.id)}" data-m-pl-name="${esc(p.name)}"><span>${esc(p.name)}</span><span class="m-quiet">${esc(core.plural(Number(p.songCount) || 0, 'song', 'songs'))}</span></button>`).join('')}</div>` : '<p class="m-modal-lead">You have no playlist of your own yet. Make one here.</p>'}
          <form class="m-new-pl" data-m-new-pl>
            <label class="field"><span>New playlist</span><input type="text" data-m-new-pl-name autocomplete="off" placeholder="Name" /></label>
            <button type="submit" class="btn btn-primary">Make it and add</button>
          </form></div>`;
        openModal('Add to playlist', html, bodyEl => {
          bodyEl.querySelector('.m-modal').addEventListener('click', ev => {
            const b = ev.target.closest('[data-m-pl]');
            if (!b) return;
            closeModal();
            sendToPlaylist(b.dataset.mPl, b.dataset.mPlName);
          });
          bodyEl.querySelector('[data-m-new-pl]').addEventListener('submit', async ev => {
            ev.preventDefault();
            const name = bodyEl.querySelector('[data-m-new-pl-name]').value.trim();
            if (!name) return;
            try {
              const pl = await client.createPlaylist(name, []);
              closeModal();
              if (pl?.id) sendToPlaylist(String(pl.id), pl.name || name);
            } catch (err) {
              toast(core.errorWords(err), 'error');
            }
          });
        });
      }

      async function sendToPlaylist(playlistId, name) {
        const plan = core.planSelection(sel.snapshot());
        try {
          const res = await core.runWithSelection(api, plan, (f, o) => api.bulk({ kind, action: 'addToPlaylist', playlistId, ...f }, o), { stagedKey: 'stage', onPart: preparingWords });
          const words = bulkWords(res, done => `Added ${core.plural(done, 'song', 'songs')} to ${name}.`);
          toast(words.text, words.failed && !words.done ? 'error' : 'info', { showArt: false });
          if (deps.refreshPlaylists) deps.refreshPlaylists();
        } catch (err) {
          toast(core.errorWords(err), 'error');
        } finally {
          barStatus('');
        }
      }

      async function removeSelection() {
        const target = { ...selectionTarget(), atLeast: sel.atLeast() };
        try {
          await removeTarget(target, {
            onPart: preparingWords,
            onDone: () => {
              barStatus('');
              clearSelection();
            },
          });
        } finally {
          barStatus('');
        }
      }

      function openContextMenuForIndex(i, anchor, triggerEl = null) {
        const item = model.itemAt(i);
        if (!item || typeof deps.openItemMenu !== 'function') return;
        const id = String(item.id);
        const isMultiSelection = sel.count() > 1 && sel.has(id);
        const target = isMultiSelection
          ? { ...selectionTarget(), atLeast: sel.atLeast() }
          : buildSingleTarget(kind, item);
        if (!target) return;
        const menuItems = target.items && target.items.length ? target.items : [item];
        const removeOpts = isMultiSelection
          ? {
            onPart: preparingWords,
            onDone: () => {
              barStatus('');
              clearSelection();
            },
          }
          : {};
        deps.openItemMenu({
          kind,
          item,
          items: menuItems,
          ids: target.ids,
          selection: target.selection,
          count: target.count,
          isMultiSelection,
          anchor,
          triggerEl,
          canSelectMultiple: true,
          onSelectRow: () => pick(findIndexById(id), { toggle: true }),
          onPlay: () => (isMultiSelection ? playSelection() : playAt(findIndexById(id))),
          onPlayNext: () => deps.playNextItems?.(kind, isMultiSelection ? menuItems : [item]),
          onAddToQueue: () => deps.enqueueItems?.(kind, isMultiSelection ? menuItems : [item]),
          onAddToPlaylist: isMultiSelection ? () => addToPlaylist() : undefined,
          onToggleFavorite: isMultiSelection ? () => heartSelection() : undefined,
          onFavoriteChanged: () => {
            version += 1;
            paint(true);
            syncBar();
          },
          onInspect: focus => openInspectorFor(target, focus),
          onSplit: () => splitTarget(target),
          onRemove: async () => {
            try {
              await removeTarget(target, removeOpts);
            } finally {
              if (isMultiSelection) barStatus('');
            }
          },
        });
      }

      function onGridContextMenu(ev) {
        if (ev.shiftKey) return;
        const cell = ev.target?.closest?.('[data-m-index]');
        if (!cell) return;
        ev.preventDefault();
        openContextMenuForIndex(Number(cell.dataset.mIndex), { x: ev.clientX || 0, y: ev.clientY || 0 }, cell);
      }

      // ── Keys and pointer ──────────────────────────────────────────
      function ensureVisible(i) {
        const rect = spacer.getBoundingClientRect();
        const r = Math.floor(i / perRow);
        const rowTop = rect.top + heights.topOf(r);
        const rowHeight = heights.heightOf(r);
        const topLimit = 96;
        const bottomLimit = (win.innerHeight || 800) - 150;
        if (rowTop < topLimit) win.scrollBy(0, rowTop - topLimit);
        else if (rowTop + rowHeight > bottomLimit) win.scrollBy(0, rowTop + rowHeight - bottomLimit);
      }

      function move(i, extend) {
        const count = model.loadedCount();
        if (!count) return;
        const next = Math.max(0, Math.min(count - 1, i));
        if (extend) {
          if (anchor === null) {
            anchor = active;
            const anchorItem = model.itemAt(anchor);
            lastAnchorId = anchorItem ? String(anchorItem.id) : null;
          }
          const anchorById = findIndexById(lastAnchorId);
          const from = anchorById >= 0 ? anchorById : anchor;
          guardSelection(() => {
            const [a, b] = from <= next ? [from, next] : [next, from];
            for (let k = a; k <= b; k += 1) {
              const it = model.itemAt(k);
              if (it) sel.add(it);
            }
            active = next;
            selectionChanged();
            ensureVisible(next);
          });
          return;
        }
        anchor = null;
        lastAnchorId = null;
        active = next;
        version += 1;
        paint(true);
        ensureVisible(next);
      }

      // How many rows Page Down moves: the rows that fit from the active row down one screen
      function pageRows() {
        const r = Math.floor(active / perRow);
        const span = Math.max(rowH, (win.innerHeight || 800) - 240);
        const below = heights.indexAt(heights.topOf(r) + span) - r;
        return Math.max(1, below);
      }

      function onGridKey(ev) {
        const k = ev.key;
        const resizer = ev.target?.closest?.('[data-m-resize]');
        if (resizer) {
          const colKey = resizer.dataset?.mResize;
          if (k === 'ArrowRight' || k === 'ArrowLeft') {
            const stepPx = (ev.shiftKey ? 48 : 16) * (k === 'ArrowRight' ? 1 : -1);
            stepColumnResize(colKey, stepPx);
            ev.preventDefault();
            ev.stopPropagation();
            return;
          }
          if (k === 'Enter' || k === 'Backspace' || k === '0') {
            resetColumnWidth(colKey);
            ev.preventDefault();
            ev.stopPropagation();
            return;
          }
          return;
        }
        const mod = ev.ctrlKey || ev.metaKey;
        const step = state.view === 'grid' ? perRow : 1;
        let handled = true;
        if (k === 'ArrowDown') move(active + step, ev.shiftKey);
        else if (k === 'ArrowUp') move(active - step, ev.shiftKey);
        else if (k === 'ArrowRight' && state.view === 'grid') move(active + 1, ev.shiftKey);
        else if (k === 'ArrowLeft' && state.view === 'grid') move(active - 1, ev.shiftKey);
        else if (k === 'Home') move(0, ev.shiftKey);
        else if (k === 'End') move(model.loadedCount() - 1, ev.shiftKey);
        else if (k === 'PageDown') move(active + pageRows() * step, ev.shiftKey);
        else if (k === 'PageUp') move(active - pageRows() * step, ev.shiftKey);
        else if (k === ' ' && !mod) pick(active, { toggle: true });
        else if ((k === 'a' || k === 'A') && mod && !ev.altKey && !ev.shiftKey) {
          if (allLoadedSelected() && offerAll) selectAllMatches();
          else if (!allLoadedSelected()) toggleLoaded();
        } else if (k === 'Enter') {
          if (caps.canManage) openInspector('tags');
          else openAt(active);
        } else handled = false;
        if (handled) {
          ev.preventDefault();
          ev.stopPropagation();
        }
      }

      function onGridMouseDown(ev) {
        if (ev.shiftKey && ev.target?.closest?.('[data-m-index]')) {
          ev.preventDefault();
        }
      }

      function playOrToggleAt(i) {
        const item = model.itemAt(i);
        if (kind === 'song' && item) {
          const now = deps.nowPlaying?.();
          if (now && String(now.id) === String(item.id) && typeof deps.togglePlayPause === 'function') {
            deps.togglePlayPause();
            return;
          }
        }
        playAt(i);
      }

      function onGridClick(ev) {
        if (consumeResizeClick(ev)) return;
        if (ev.target.closest('[data-m-headcheck], .m-headrow .m-c-check')) {
          toggleLoaded();
          return;
        }
        const sortBtn = ev.target.closest('[data-m-sortcol]');
        if (sortBtn) {
          const col = columns().find(c => c.key === sortBtn.dataset.mSortcol);
          if (!col) return;
          const now = state.sort.split(',')[0] || '';
          state.sort = now === col.sort ? `-${col.sort}` : col.sort;
          restart();
          return;
        }
        const menuBtn = ev.target.closest('[data-m-row-menu]');
        if (menuBtn) {
          ev.stopPropagation();
          const rect = typeof menuBtn.getBoundingClientRect === 'function'
            ? menuBtn.getBoundingClientRect()
            : { x: ev.clientX || 0, y: ev.clientY || 0 };
          openContextMenuForIndex(Number(menuBtn.dataset.mRowMenu), rect, menuBtn);
          return;
        }
        const inSelect = selectMode || sel.count() > 0;
        const artPlay = !inSelect ? ev.target.closest('[data-m-art-play]') : null;
        if (artPlay) {
          playOrToggleAt(Number(artPlay.dataset.mArtPlay));
          return;
        }
        const playBtn = !inSelect ? ev.target.closest('[data-m-play]') : null;
        if (playBtn) {
          playOrToggleAt(Number(playBtn.dataset.mPlay));
          return;
        }
        const cell = ev.target.closest('[data-m-index]');
        if (!cell) return;
        const i = Number(cell.dataset.mIndex);
        gridEl.focus({ preventScroll: true });
        if (ev.shiftKey) {
          win.getSelection?.()?.removeAllRanges?.();
          pick(i, { range: true });
        } else if (ev.target.closest('[data-m-check]')) pick(i, { toggle: true });
        else if (ev.ctrlKey || ev.metaKey) pick(i, { toggle: true });
        else if (sel.count() > 0 || selectMode) pick(i, { toggle: true });
        else {
          active = i;
          version += 1;
          paint(true);
          openAt(i);
        }
      }

      // ── Controls ──────────────────────────────────────────────────
      function changeFilter(mutate) {
        guardSelection(() => {
          const hadSelection = sel.count() > 0;
          mutate();
          sel.clear();
          anchor = null;
          lastAnchorId = null;
          offerAll = false;
          selectMode = false;
          syncBar();
          if (hadSelection) announceCount();
          restart();
        });
      }

      function onControlsInput(ev) {
        if (ev.target.dataset.mText === undefined) return;
        const value = ev.target.value;
        if (textTimer !== null) clearT(textTimer);
        textTimer = setT(() => {
          textTimer = null;
          if (value === state.text) return;
          const current = controlsEl.querySelector('[data-m-text]');
          const hadFocus = Boolean(current && doc.activeElement === current);
          const start = typeof current?.selectionStart === 'number' ? current.selectionStart : null;
          const end = typeof current?.selectionEnd === 'number' ? current.selectionEnd : start;
          let applied = false;
          changeFilter(() => {
            state.text = value;
            applied = true;
          });
          if (!applied) return;
          const again = controlsEl.querySelector('[data-m-text]');
          if (again && hadFocus) {
            if (doc.activeElement !== again) again.focus();
            const len = String(again.value || '').length;
            const s = start === null ? len : Math.min(start, len);
            const e = end === null ? s : Math.min(end, len);
            if (typeof again.setSelectionRange === 'function') {
              try { again.setSelectionRange(s, e); } catch { }
            }
          }
        }, TEXT_DEBOUNCE_MS);
      }

      function onControlsChange(ev) {
        if (ev.target.dataset.mSort !== undefined) {
          state.sort = ev.target.value;
          restart();
        }
      }

      function onControlsClick(ev) {
        const chipOff = ev.target.closest('[data-m-chip-off]');
        if (chipOff) {
          changeFilter(() => { state.chips = state.chips.filter(id => id !== chipOff.dataset.mChipOff); });
          return;
        }
        if (ev.target.closest('[data-m-rules-off]')) {
          changeFilter(() => { state.rules = null; });
          return;
        }
        if (ev.target.closest('[data-m-toggle-select]')) {
          if (selectMode || sel.count() > 0) {
            clearSelection();
          } else {
            selectMode = true;
            listEl.classList.add('is-select-mode');
            syncSelectButton();
            renderStatus();
            gridEl.focus();
          }
          return;
        }
        const viewBtn = ev.target.closest('[data-m-view]');
        if (viewBtn) {
          state.view = viewBtn.dataset.mView === 'grid' ? 'grid' : 'table';
          writeHash();
          renderControls();
          renderHeadRow();
          renderStatus();
          applyLayout();
          version += 1;
          paint(true);
          controlsEl.querySelector(`[data-m-view="${state.view}"]`)?.focus();
          return;
        }
        const opener = ev.target.closest('[data-m-open]');
        if (opener) {
          if (pop && pop.anchor === opener) {
            closePop();
            return;
          }
          const which = opener.dataset.mOpen;
          if (which === 'filters') openFilters(opener);
          else if (which === 'columns') openColumns(opener);
          else if (which === 'more') openMore(opener);
        }
      }

      function filtersHtml() {
        const chips = core.chipsFor(kind, isAdmin);
        return `
          <label class="m-search m-pop-search">
            <svg class="ic" aria-hidden="true"><use href="#pi-search"/></svg>
            <span class="sr-only">Filter ${esc(nouns[1])}</span>
            <input type="search" data-m-pop-text value="${esc(state.text)}" placeholder="Filter ${esc(nouns[1])}" autocomplete="off" />
          </label>
          <div class="m-pop-h">Show only</div>
          <div class="m-chip-grid">
            ${chips.map(c => {
              const on = state.chips.includes(c.id);
              return `<button type="button" class="pill${on ? ' active' : ''}" aria-pressed="${on}" data-m-chip="${c.id}">${on ? '<svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>' : ''}${esc(c.label)}</button>`;
            }).join('')}
          </div>
          ${state.rules ? '<div class="m-pop-row"><span>Custom rules</span><button type="button" class="m-link" data-m-rules-off>Remove</button></div>' : ''}
          <div class="m-pop-foot">
            <button type="button" class="btn btn-ghost btn-sm" data-m-clear-filters${core.filterCount(state) ? '' : ' disabled'}>Clear all</button>
            <button type="button" class="btn btn-sm" data-m-save-smart>Save as smart playlist</button>
          </div>`;
      }

      function openFilters(anchorBtn) {
        openPop('filters', anchorBtn, filtersHtml(), el => {
          let timer = null;
          el.addEventListener('input', ev => {
            if (ev.target.dataset.mPopText === undefined) return;
            const value = ev.target.value;
            if (timer !== null) clearT(timer);
            timer = setT(() => {
              timer = null;
              changeFilter(() => {
                state.text = value;
                const clearBtn = el.querySelector('[data-m-clear-filters]');
                if (clearBtn) clearBtn.disabled = !core.filterCount(state);
              });
            }, TEXT_DEBOUNCE_MS);
          });
          el.addEventListener('click', ev => {
            const chip = ev.target.closest('[data-m-chip]');
            // The popover changes only once the filter does: with unsaved edits the person is
            // asked first, and Keep editing leaves the popover as it was and the question in focus.
            if (chip) {
              const id = chip.dataset.mChip;
              changeFilter(() => {
                state.chips = state.chips.includes(id) ? state.chips.filter(x => x !== id) : state.chips.concat(id);
                if (pop?.el === el) {
                  el.innerHTML = filtersHtml();
                  el.querySelector(`[data-m-chip="${id}"]`)?.focus();
                }
              });
              return;
            }
            if (ev.target.closest('[data-m-rules-off]')) {
              changeFilter(() => {
                state.rules = null;
                if (pop?.el === el) el.innerHTML = filtersHtml();
              });
              return;
            }
            if (ev.target.closest('[data-m-clear-filters]')) {
              changeFilter(() => {
                state.text = '';
                state.chips = [];
                state.rules = null;
                if (pop?.el === el) closePop();
              });
              return;
            }
            if (ev.target.closest('[data-m-save-smart]')) {
              closePop();
              saveAsSmart();
            }
          });
          // Text typed just before the popover closes is dropped with it, so a late timer
          // never puts back a filter that Clear all or a new page already removed
          return () => {
            if (timer !== null) clearT(timer);
            timer = null;
          };
        });
      }

      function openColumns(anchorBtn) {
        const all = core.columnsFor(kind, isAdmin);
        const artLabel = kind === 'artist' ? 'Artwork' : 'Album art';
        const hasVisibleCustomWidths = () => columns().some(c => colWidths[c.key] !== undefined);
        const relayoutAnchored = mutate => {
          let anchorId = null;
          let anchorTop = 0;
          if ((win?.scrollY || 0) > 40 && typeof spacer.getBoundingClientRect === 'function') {
            const sr = spacer.getBoundingClientRect();
            const topIdx = heights.indexAt(Math.max(0, -sr.top));
            const topItem = model.itemAt(topIdx);
            if (topItem) {
              anchorId = topItem.id;
              anchorTop = sr.top + heights.topOf(topIdx);
            }
          }
          mutate();
          applyLayout();
          renderHeadRow();
          version += 1;
          paint(true);
          if (anchorId !== null) bringTo(anchorId, anchorTop);
        };
        const html = `
          <div class="m-pop-scroll">
            <div class="m-pop-h">Display</div>
            <div class="m-pop-list">
              <label class="m-pop-check"><input type="checkbox" data-m-art${showArt ? ' checked' : ''} /><span>${esc(artLabel)}</span></label>
            </div>
            <div class="m-pop-sep" role="separator"></div>
            <div class="m-pop-h">Columns</div>
            <div class="m-pop-list">${all.map(c => `
              <label class="m-pop-check${c.fixed ? ' is-disabled' : ''}"><input type="checkbox" data-m-col="${c.key}"${state.cols.includes(c.key) ? ' checked' : ''}${c.fixed ? ' disabled' : ''} /><span>${esc(c.label)}</span></label>`).join('')}</div>
          </div>
          <div class="m-pop-foot m-pop-col-foot" data-m-widths-foot${hasVisibleCustomWidths() ? '' : ' hidden'}>
            <button type="button" class="btn btn-ghost btn-sm" data-m-reset-widths>Reset column widths</button>
          </div>`;
        openPop('columns', anchorBtn, html, el => {
          const syncFoot = () => {
            const foot = el.querySelector('[data-m-widths-foot]');
            if (foot) foot.hidden = !hasVisibleCustomWidths();
          };
          el.addEventListener('change', ev => {
            if (ev.target.dataset.mArt !== undefined) {
              relayoutAnchored(() => {
                showArt = Boolean(ev.target.checked);
                saveTablePrefs();
              });
              return;
            }
            const k = ev.target.dataset.mCol;
            if (!k) return;
            relayoutAnchored(() => {
              const order = all.map(c => c.key);
              const set = new Set(state.cols);
              if (ev.target.checked) set.add(k);
              else set.delete(k);
              state.cols = order.filter(x => set.has(x));
              writeHash();
            });
            syncFoot();
          });
          el.addEventListener('click', ev => {
            if (!ev.target.closest('[data-m-reset-widths]')) return;
            el.querySelector('input:not([disabled])')?.focus?.({ preventScroll: true });
            resetAllWidths(true);
            syncFoot();
          });
        });
      }

      function openMore(anchorBtn) {
        const items = [];
        if (!sel.count()) items.push(['select', 'Select']);
        items.push(['smart', 'Save as smart playlist']);
        if (caps.canManage) items.push(['changes', 'Changes']);
        openPop('more', anchorBtn, `<div class="m-pop-list">${items.map(([id, label]) => `<button type="button" class="m-pop-item" data-m-more="${id}">${esc(label)}</button>`).join('')}</div>`, el => {
          el.addEventListener('click', ev => {
            const b = ev.target.closest('[data-m-more]');
            if (!b) return;
            closePop();
            if (b.dataset.mMore === 'select') {
              selectMode = true;
              listEl.classList.add('is-select-mode');
              syncSelectButton();
              renderStatus();
              gridEl.focus();
            } else if (b.dataset.mMore === 'smart') saveAsSmart();
            else if (b.dataset.mMore === 'changes') showChanges();
          });
        });
      }

      function saveAsSmart() {
        const rules = currentRules();
        pendingDraft = { matchMode: rules.matchMode, rules: rules.rules, sort: sortToRules(state.sort) };
        deps.navigate('#/smart/new');
      }

      function onStatusClick(ev) {
        if (ev.target.closest('[data-m-retry]')) {
          error = '';
          renderStatus();
          loadMore();
          return;
        }
        if (ev.target.closest('[data-m-select-mode]')) {
          selectMode = true;
          listEl.classList.add('is-select-mode');
          syncSelectButton();
          renderStatus();
          gridEl.focus();
        }
      }

      function onEmptyClick(ev) {
        if (ev.target.closest('[data-m-clear-filters]')) {
          changeFilter(() => {
            state.text = '';
            state.chips = [];
            state.rules = null;
          });
        }
      }

      function relayout() {
        if (!alive) return;
        applyLayout();
        version += 1;
        paint(true);
      }

      controlsEl.addEventListener('input', onControlsInput);
      controlsEl.addEventListener('change', onControlsChange);
      controlsEl.addEventListener('click', onControlsClick);
      gridEl.addEventListener('keydown', onGridKey);
      gridEl.addEventListener('mousedown', onGridMouseDown);
      gridEl.addEventListener('pointerdown', onGridPointerDown);
      gridEl.addEventListener('dblclick', onGridDblClick);
      gridEl.addEventListener('click', onGridClick);
      gridEl.addEventListener('contextmenu', onGridContextMenu);
      statusEl.addEventListener('click', onStatusClick);
      emptyEl.addEventListener('click', onEmptyClick);

      // The list's own width changes without a window resize when the inspector docks beside
      // it or leaves, so the list watches its width and lays its rows out again
      let seenWidth = -1;
      const ResizeWatch = typeof win?.ResizeObserver === 'function' ? win.ResizeObserver : null;
      const widthWatch = ResizeWatch ? new ResizeWatch(entries => {
        const width = Math.round(entries?.[0]?.contentRect?.width || 0);
        if (!alive || width === seenWidth) return;
        const first = seenWidth < 0;
        seenWidth = width;
        if (!first) relayout();
      }) : null;
      if (widthWatch) widthWatch.observe(gridEl);

      writeHash();
      const memory = perHash.get(key);
      if (memory) {
        perHash.delete(key);
        perHash.set(key, memory);
        sel.restore(memory.selection);
        active = memory.active || 0;
      }
      const returnTo = deps.returnScroll?.();
      comingBack = returnTo > 0;
      if (comingBack) pendingScroll = returnTo;
      else if (returnTo === undefined && memory) pendingScroll = memory.scrollY || 0;
      renderControls();
      applyLayout();
      if (memory && memory.layout === layoutKey) heights.remember(memory.heights);
      renderHeadRow();
      renderStatus();
      paint(true);
      loadMore();
      if (sel.count()) syncBar();

      return {
        key: () => key,
        paint,
        relayout,
        reload,
        barAction,
        clearSelection,
        selectionCount: () => sel.count(),
        inSelectMode: () => selectMode || sel.count() > 0,
        songStarred: (ids, stamp) => {
          if (kind !== 'song') return;
          const hit = model.loadedItems().filter(item => ids.has(String(item.id)));
          if (!hit.length) return;
          hit.forEach(item => { item.starred = stamp; });
          version += 1;
          paint(true);
        },
        hasFocus: () => {
          const ae = doc.activeElement;
          const tag = String(ae?.tagName || '').toLowerCase();
          if (tag === 'input' || tag === 'select' || tag === 'textarea' || ae?.isContentEditable) return false;
          return Boolean(
            ae === gridEl
            || gridEl.contains(ae)
            || ae === controlsEl
            || controlsEl.contains?.(ae)
            || (barEl && (ae === barEl || barEl.contains?.(ae)))
            || (ae && ae === doc.body)
          );
        },
        bringTo,
        cancelResize,
        memory: () => ({ scrollY: win.scrollY || 0, selection: sel.save(), active, layout: layoutKey, heights: heights.snapshot() }),
        teardown() {
          alive = false;
          gen += 1;
          cancelResize();
          clearSuppressSortTimer();
          suppressSortClick = false;
          if (gridEl?.removeEventListener) {
            gridEl.removeEventListener('pointerdown', onGridPointerDown);
            gridEl.removeEventListener('dblclick', onGridDblClick);
          }
          if (ctl) ctl.abort();
          if (textTimer !== null) clearT(textTimer);
          if (widthWatch) widthWatch.disconnect();
          anchor = null;
          lastAnchorId = null;
          sel.clear();
        },
      };
    }

    // ── Keys from the page ──────────────────────────────────────────
    // The page's own shortcuts stay quiet inside the list, the inspector, the sheets and the bar
    function ownsKeys(target) {
      if (destroyed || !target || typeof target.closest !== 'function') return false;
      return Boolean(target.closest('[data-m-grid], .m-inspector, .m-sheet-backdrop, .m-pop, .m-bar'));
    }

    // Escape, after the account menu, modals, Now Playing and the queue: popovers, the smart
    // builder, an edited field, the inspector, then the selection (only from the list)
    function handleEscape(ev) {
      if (destroyed) return false;
      if (list?.cancelResize?.()) return true;
      if (pop) {
        closePop(true);
        return true;
      }
      if (smart?.isOpen()) return smart.handleEscape(ev);
      if (inspector?.isOpen()) return inspector.handleEscape(ev);
      if (list && (list.selectionCount() || list.inSelectMode?.()) && list.hasFocus()) {
        list.clearSelection();
        return true;
      }
      return false;
    }

    // Adds "Edit rules" to a smart playlist's page; isCurrent says the page is still showing.
    // The playlist the page already read says whether it is smart (octoSmart), so a manual
    // playlist costs no request; without it, the rules are asked for.
    async function decoratePlaylistDetail(playlistId, container, isCurrent = () => true, playlist = null) {
      if (destroyed || !caps.octoMode || !container) return;
      if (playlist && playlist.octoSmart !== true) return;
      try {
        const pl = playlist || await api.getSmart(String(playlistId));
        if (!pl || destroyed || !container.isConnected || !isCurrent()) return;
        const actions = container.querySelector('.detail-actions');
        if (!actions || actions.querySelector('[data-m-edit-rules]')) return;
        actions.insertAdjacentHTML('afterbegin', `<a class="btn in-more" data-m-edit-rules href="#/smart/${encodeURIComponent(String(playlistId))}"><svg class="ic" aria-hidden="true"><use href="#pi-sliders"/></svg>Edit rules</a>`);
      } catch {
        // a manual playlist has no rules to edit
      }
    }

    function destroy() {
      if (destroyed) return;
      destroyed = true;
      if (list) {
        list.teardown();
        list = null;
      }
      leaveMounted();
      for (const entry of runs.values()) {
        if (entry.timer !== null) clearT(entry.timer);
        if (entry.endTimer !== null && entry.endTimer !== undefined) clearT(entry.endTimer);
        if (entry.ctl) entry.ctl.abort();
        entry.timer = null;
        entry.endTimer = null;
        entry.ctl = null;
        if (entry.toastEl) entry.toastEl.remove();
        entry.toastEl = null;
      }
      runs.clear();
      myRuns.length = 0;
      if (inspector) inspector.destroy();
      if (smart) smart.destroy();
      inspector = null;
      smart = null;
      closePop();
      if (barEl) {
        barEl.remove();
        barEl = null;
      }
      unwire();
      for (const name of ['bar', 'inspector', 'sheet', 'pop']) {
        const h = hosts[name];
        if (h && typeof h.replaceChildren === 'function') h.replaceChildren();
      }
      if (doc.body?.classList) doc.body.classList.remove('is-selecting', 'inspector-open');
      perHash.clear();
      tabCounts.clear();
      pendingDraft = null;
      caps = core.noCapabilities();
    }

    return {
      setCapabilities(next) {
        if (!destroyed && next) caps = { ...next };
      },
      capabilities: () => ({ ...caps }),
      hasView: name => REGISTRY.has(String(name)),
      tabCount: name => tabCounts.get(String(name)) || 0,
      setTabCount,
      renderRoute,
      routeChanged,
      holdsRoute,
      handleEscape,
      closePop: () => closePop(false),
      handleUndoKey,
      ownsKeys,
      startRun,
      openInspector: (target, focus) => openInspectorFor(target, focus),
      removeTarget,
      splitTarget,
      buildSingleTarget,
      decoratePlaylistDetail,
      bringTo: (id, top) => Boolean(list?.bringTo?.(id, top)),
      isSheetOpen: () => Boolean(inspector?.isSheetOpen() || smart?.isOpen()),
      backSheets,
      hasUnsaved: () => Boolean(inspector?.hasUnsaved() || smart?.hasUnsaved()),
      selectionCount: () => (list ? list.selectionCount() : 0),
      songStarred: (ids, stamp) => list?.songStarred?.(ids, stamp),
      runCount: () => runs.size,
      destroy,
    };
  }

  root.OctoManage = { createManage, registerView, computeRangeSelectionIds };
})(typeof window !== 'undefined' ? window : globalThis);
