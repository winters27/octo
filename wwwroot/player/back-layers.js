// What the browser's Back button does while a dialog, a menu or the full-screen player is open:
// it closes the top one and stays on the page. Each open layer holds one extra history entry at
// the same address. Back leaves that entry, and the layer closes. Closing it any other way takes
// the entry back out, and a page opened from it uses the entry for its own address, so Back never
// needs one press more. app.js keeps one of these in ui.backLayers.
(function (root) {
  'use strict';

  const LAND_MS = 600;

  function createBackLayers({ win = root, timers = null } = {}) {
    const later = timers?.set || ((fn, ms) => setTimeout(fn, ms));
    const drop = timers?.clear || (id => clearTimeout(id));
    const hist = win?.history;
    const works = Boolean(hist && typeof hist.pushState === 'function' && typeof hist.go === 'function');

    const layers = [];
    const waiting = [];
    let depth = 0;
    let chain = '';
    let href = '';
    let leaving = null;
    let settling = false;
    let leftover = false;
    let scrollMode = null;
    let serial = 0;

    function stateNow() {
      const st = hist.state;
      return st && typeof st === 'object' ? st : {};
    }

    function here() {
      return String(win.location?.href || '');
    }

    function at(key) {
      return layers.findIndex(layer => layer.key === key);
    }

    function holdScroll() {
      if (scrollMode !== null || !('scrollRestoration' in hist)) return;
      scrollMode = hist.scrollRestoration;
      hist.scrollRestoration = 'manual';
    }

    function releaseScroll() {
      if (scrollMode === null) return;
      hist.scrollRestoration = scrollMode;
      scrollMode = null;
    }

    function addEntries() {
      if (depth === 0) {
        serial += 1;
        chain = `${Date.now().toString(36)}-${serial}`;
        holdScroll();
        hist.replaceState({ ...stateNow(), backChain: chain, backDepth: 0 }, '');
      }
      while (depth < layers.length) {
        depth += 1;
        hist.pushState({ backChain: chain, backDepth: depth }, '');
      }
      href = here();
    }

    function leaveBy(steps, hash = '', landed = null) {
      href = leftover || landed ? '' : here();
      leaving = { hash, landed, timer: later(giveUp, LAND_MS) };
      hist.go(-steps);
    }

    function takeEntriesOut() {
      settling = false;
      if (!leaving && depth > layers.length) leaveBy(depth - layers.length);
    }

    function balance() {
      if (!works || leaving) return;
      if (depth < layers.length) {
        addEntries();
      } else if (depth > layers.length) {
        if (!settling) later(takeEntriesOut, 0);
        settling = true;
      } else if (depth === 0) {
        releaseScroll();
      }
    }

    function land() {
      const { landed, timer } = leaving;
      drop(timer);
      leaving = null;
      leftover = false;
      if (landed) landed();
      while (waiting.length && !leaving) waiting.shift().run();
      balance();
    }

    function giveUp() {
      if (!leaving) return;
      depth = Math.min(depth, layers.length);
      land();
    }

    function closeDownTo(count, reason) {
      for (let i = layers.length - 1; i >= count; i -= 1) {
        const [layer] = layers.splice(i, 1);
        if (layer.close(reason) === false && at(layer.key) < 0) layers.splice(i, 0, layer);
      }
    }

    function onPopState() {
      const st = stateNow();
      const landedAt = Number(st.backDepth) || 0;
      if (chain && st.backChain === chain) {
        const before = depth;
        depth = landedAt;
        if (landedAt > before) {
          leftover = true;
        } else {
          if (href && here() !== href) hist.replaceState(hist.state, '', href);
          if (!leaving && landedAt < before) closeDownTo(depth, 'back');
        }
      } else {
        chain = String(st.backChain || '');
        depth = landedAt;
        href = here();
        leftover = landedAt > 0;
        if (!leaving) closeDownTo(0, 'page');
      }
      if (leaving) land();
      else balance();
    }

    function open(key, close) {
      const i = at(key);
      if (i >= 0) layers.splice(i, 1);
      layers.push({ key, close });
      balance();
    }

    function closed(key) {
      const i = at(key);
      if (i < 0) return;
      layers.splice(i, 1);
      balance();
    }

    function go(hash, native) {
      if (leaving) {
        waiting.push({ hash, run: () => go(hash, native) });
        return;
      }
      if (!works || depth === 0) {
        native();
        return;
      }
      hist.replaceState(null, '', hash);
      releaseScroll();
      depth = 0;
      chain = '';
      leftover = false;
      balance();
    }

    function back(hash, landed) {
      if (!works) return false;
      const run = () => leaveBy(depth + 1, hash, landed);
      if (leaving) waiting.push({ hash, run });
      else run();
      return true;
    }

    function ahead() {
      return waiting[waiting.length - 1]?.hash || leaving?.hash || '';
    }

    if (works) {
      win.addEventListener?.('popstate', onPopState);
      depth = Number(stateNow().backDepth) || 0;
      chain = depth ? String(stateNow().backChain || '') : '';
      leftover = depth > 0;
      balance();
    }

    return { open, closed, go, back, ahead, isOpen: key => at(key) >= 0 };
  }

  root.OctoBackLayers = { createBackLayers };
})(typeof window !== 'undefined' ? window : globalThis);
