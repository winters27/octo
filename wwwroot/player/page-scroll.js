// Where each page was scrolled to. A page opened fresh starts at the top; Back, Forward and a
// reload return to where the person was, once the page's content is tall enough again. The stage
// stays unseen for the moment that takes, so nothing jumps, and the person's own scrolling always
// wins. Every history entry carries a number (history.state.pageAt) that finds its place, kept for
// the tab in sessionStorage. Entries of open dialogs (back-layers.js) are never pages. app.js
// keeps one of these in ui.pages.
(function (root) {
  'use strict';

  const STORE_KEY = 'octo.player.places.v1';
  const HIDE_MS = 350;
  const HIDES_WHILE_GROWING = 2;
  const QUIET_MS = 300;
  const GIVE_UP_MS = 4000;
  const KEPT = 60;
  const SCROLL_KEYS = new Set(['ArrowUp', 'ArrowDown', 'PageUp', 'PageDown', 'Home', 'End', ' ']);
  const LOADING = '.skeleton-grid, .state-card.is-loading';

  function createPageScroll({ win = root, stage = () => null, storage = null, timers = null } = {}) {
    const later = timers?.set || ((fn, ms) => setTimeout(fn, ms));
    const drop = timers?.clear || (id => clearTimeout(id));
    const hist = win?.history;
    const works = Boolean(hist && typeof hist.replaceState === 'function' && typeof win.scrollTo === 'function');

    let spots = [];
    let undone = [];
    let entry = 0;
    let current = { hash: '', y: 0 };
    let pending = null;

    function stateNow() {
      const st = hist.state;
      return st && typeof st === 'object' ? st : {};
    }

    function scrolled() {
      return pending ? pending.y : Math.max(0, Math.round(win.scrollY || 0));
    }

    function sync() {
      if (!works) return;
      const st = stateNow();
      if (Number(st.backDepth) > 0) return;
      if (Number.isInteger(st.pageAt)) {
        entry = st.pageAt;
        return;
      }
      entry += 1;
      spots.length = Math.min(spots.length, entry);
      spots[entry] = current;
      hist.replaceState({ ...st, pageAt: entry }, '');
    }

    function leave(hash) {
      current.y = scrolled();
      if (hash) current.hash = hash;
    }

    function finish() {
      if (!pending) return;
      const { timers: running, watchers, el } = pending;
      pending = null;
      Object.values(running).forEach(drop);
      watchers.forEach(w => w.disconnect());
      el?.classList?.remove('is-returning');
    }

    function reveal() {
      pending?.el?.classList?.remove('is-returning');
    }

    function hideDue() {
      if (!pending) return;
      if (pending.grew && pending.hides < HIDES_WHILE_GROWING) {
        pending.grew = false;
        pending.hides += 1;
        pending.timers.hide = later(hideDue, HIDE_MS);
        return;
      }
      reveal();
    }

    function isLoading() {
      return Boolean(pending.el?.querySelector?.(LOADING));
    }

    function giveUp() {
      if (!pending) return;
      if (isLoading()) pending.timers.giveUp = later(giveUp, GIVE_UP_MS);
      else finish();
    }

    function tryReach() {
      const { el, y, timers: running } = pending;
      if (isLoading()) return;
      const page = win.document?.documentElement;
      const bottom = Math.max(0, (page?.scrollHeight || 0) - (win.innerHeight || 0));
      if (bottom !== pending.bottom) {
        pending.bottom = bottom;
        pending.grew = true;
        drop(running.giveUp);
        running.giveUp = later(giveUp, GIVE_UP_MS);
      }
      win.scrollTo(0, Math.min(y, bottom));
      if (bottom < y) return;
      reveal();
      if (running.quiet) drop(running.quiet);
      running.quiet = later(finish, QUIET_MS);
    }

    function moveTo(y) {
      finish();
      if (!(y > 0)) {
        win.scrollTo(0, 0);
        return;
      }
      const el = stage();
      pending = { y, el, watchers: [], timers: {}, bottom: -1, grew: false, hides: 0 };
      el?.classList?.add('is-returning');
      const again = () => { if (pending) tryReach(); };
      for (const [name, options] of [['MutationObserver', { childList: true, subtree: true }], ['ResizeObserver', undefined]]) {
        if (!el || typeof win[name] !== 'function') continue;
        const watcher = new win[name](again);
        watcher.observe(el, options);
        pending.watchers.push(watcher);
      }
      pending.timers.hide = later(hideDue, HIDE_MS);
      pending.timers.giveUp = later(giveUp, GIVE_UP_MS);
    }

    function open(spot) {
      current = spot;
      spots[entry] = spot;
    }

    function fresh(fromHash, hash, { stay = false } = {}) {
      if (!works) return;
      const y = scrolled();
      leave(fromHash);
      undone = [];
      current = { hash, y: stay ? y : 0 };
      if (!stay) moveTo(0);
    }

    function arrive(fromHash, hash, { stay = false } = {}) {
      if (!works) return;
      sync();
      const there = spots[entry];
      const isNew = !there || there === current;
      leave(fromHash);
      if (isNew) undone = [];
      open(isNew ? { hash, y: stay ? current.y : 0 } : there);
      if (!stay) moveTo(current.y);
    }

    function step(direction, fromHash, hash) {
      if (!works) return;
      leave(fromHash);
      const from = Number.isInteger(current.from) ? current.from : entry;
      const by = direction === 'back' ? -1 : 1;
      let place = null;
      if (by > 0 && undone[undone.length - 1]?.hash === hash) place = undone.pop();
      for (let i = from + by; !place && i >= 0 && i < spots.length; i += by) {
        if (spots[i]?.hash === hash) place = { ...spots[i], from: i };
      }
      if (by < 0) undone.push({ ...current, from });
      open({ hash, y: place?.y || 0, from: Number.isInteger(place?.from) ? place.from : from });
      moveTo(current.y);
    }

    function adopt(hash) {
      if (!works) return;
      sync();
      current = spots[entry] || current;
      current.hash = hash;
    }

    function top() {
      if (works) moveTo(0);
    }

    function hold() {
      if (works && !pending) moveTo(scrolled());
    }

    function save() {
      if (!works || !storage) return;
      current.y = scrolled();
      const first = Math.max(0, spots.length - KEPT);
      const kept = spots.slice(first).map(spot => (spot ? [spot.hash, spot.y] : null));
      try { storage.setItem(STORE_KEY, JSON.stringify({ at: entry, first, kept })); } catch { return; }
    }

    function forget() {
      spots = [];
      undone = [];
      current = { hash: '', y: 0 };
      if (works) spots[entry] = current;
      try { storage?.removeItem(STORE_KEY); } catch { return; }
    }

    function begin() {
      if (works) moveTo(current.y);
    }

    function restore() {
      let saved = null;
      try { saved = JSON.parse(storage?.getItem(STORE_KEY) || 'null'); } catch { saved = null; }
      if (!Array.isArray(saved?.kept)) return;
      entry = Number.isInteger(stateNow().pageAt) ? stateNow().pageAt : saved.at || 0;
      saved.kept.forEach((spot, i) => {
        if (Array.isArray(spot)) spots[saved.first + i] = { hash: String(spot[0]), y: Number(spot[1]) || 0 };
      });
    }

    if (works) {
      if ('scrollRestoration' in hist) hist.scrollRestoration = 'manual';
      const st = stateNow();
      if (Number.isInteger(st.pageAt) || Number(st.backDepth) > 0) {
        entry = st.pageAt || 0;
        restore();
        current = spots[entry] || current;
        spots[entry] = current;
      } else {
        entry = -1;
        sync();
      }
      win.addEventListener?.('popstate', sync);
      win.addEventListener?.('pagehide', save);
      win.addEventListener?.('wheel', finish, { passive: true });
      win.addEventListener?.('touchmove', finish, { passive: true });
      win.addEventListener?.('keydown', ev => { if (SCROLL_KEYS.has(ev.key)) finish(); });
    }

    return { fresh, arrive, step, adopt, top, hold, begin, forget, sync, stay: finish, target: () => pending?.y || 0 };
  }

  root.OctoPageScroll = { createPageScroll };
})(typeof window !== 'undefined' ? window : globalThis);
