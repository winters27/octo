// Keeps a person's place when a page or list is drawn again under them. While a menu is open, the
// row or button it was opened from is found again in the new page by what it stands for (the song's
// id, never its place in the list), and the page scrolls so it stays where it was on the screen.
// Keyboard focus moves to the same button of the new page. A menu whose row is really gone is
// closed; while the page is still loading it waits, and a long list that draws only the rows on
// screen is scrolled back to it (bring). app.js keeps one of these in ui.keeper.
(function (root) {
  'use strict';

  const ROWS = [
    ['.track-row[data-song-id]', 'songId'],
    ['.q-item[data-q-song]', 'qSong'],
    ['[data-m-index][data-m-id]', 'mId'],
    ['.feature-tile[data-open-album]', 'openAlbum'],
    ['.album-card[data-open-album]', 'openAlbum'],
    ['.album-card[data-open-playlist]', 'openPlaylist'],
    ['.artist-card[data-open-artist]', 'openArtist'],
    ['.sidebar-pl-btn[data-open-playlist]', 'openPlaylist'],
  ];
  const MORE = '[data-track-menu], [data-card-menu], [data-m-row-menu]';
  const DETAIL ='.album-layout, .detail-hero';
  const LOADING = '.skeleton-grid, .state-card.is-loading';
  const STILL_PX = 2;

  const holdsRows = area => Boolean(area?.querySelector?.([...ROWS.map(([selector]) => selector), DETAIL].join(', ')));

  function isLoading(area) {
    if (area.querySelector(LOADING)) return true;
    return Boolean(area.querySelector('.is-skeleton')) && !area.querySelector('[data-m-id]');
  }

  function rowOf(el) {
    for (const [selector, key] of ROWS) {
      const row = el.closest(selector);
      if (row) return { row, selector, key, value: row.dataset[key] };
    }
    return null;
  }

  const shelfOf = el => el.closest('.shelf')?.querySelector('h2')?.textContent || '';
  const kindOf = el => `${el.tagName}|${el.id}|${Object.keys(el.dataset || {}).sort().join()}`;
  const valuesOf = el => JSON.stringify(Object.entries(el.dataset || {}).sort());
  const within = (scope, el) => [...scope.querySelectorAll(el.tagName)].filter(x => kindOf(x) === kindOf(el));

  function describe(el, area) {
    const found = rowOf(el);
    if (!found) {
      const kind = kindOf(el);
      const values = valuesOf(el);
      const same = within(area, el).filter(x => valuesOf(x) === values);
      return { area, tag: el.tagName, kind, values, nth: same.indexOf(el) };
    }
    const { row, selector, key, value } = found;
    const shelf = shelfOf(row);
    const twins = [...area.querySelectorAll(selector)].filter(x => x.dataset[key] === value && shelfOf(x) === shelf);
    const part = row === el ? null : { tag: el.tagName, kind: kindOf(el), nth: within(row, el).indexOf(el) };
    return { area, row: { selector, key, value, shelf, nth: twins.indexOf(row) }, part };
  }

  function find(place) {
    const { area, row, part } = place;
    const alike = (scope, tag, kind) => [...scope.querySelectorAll(tag)].filter(x => kindOf(x) === kind);
    if (!row) {
      const all = alike(area, place.tag, place.kind);
      const same = all.filter(x => valuesOf(x) === place.values);
      return same[Math.min(place.nth, same.length - 1)] || (all.length === 1 ? all[0] : null);
    }
    const named = (selector, key) => [...area.querySelectorAll(selector)].filter(x => x.dataset[key] === row.value);
    const same = named(row.selector, row.key);
    const every = same.length ? same : ROWS.filter(([, key]) => [row.key, key].includes('mId')).flatMap(([selector, key]) => named(selector, key));
    const shelved = every.filter(x => shelfOf(x) === row.shelf);
    const rows = shelved.length ? shelved : every;
    const again = rows[Math.min(row.nth, rows.length - 1)];
    if (!again || !part) return again || null;
    const parts = alike(again, part.tag, part.kind);
    return parts[Math.min(part.nth, parts.length - 1)] || again.querySelector(MORE) || again;
  }

  function createStageKeeper({ win = root, doc = win.document, areas = () => [], bring = () => false } = {}) {
    const held = new Map();
    const watched = new Set();
    let focused = null;

    const areaOf = el => areas().find(area => area?.contains?.(el)) || null;
    const topOf = el => (rowOf(el)?.row || el).getBoundingClientRect().top;

    function scrollerOf(el, area) {
      for (let at = el.parentElement; at && area.contains(at); at = at.parentElement) {
        if (at.scrollHeight > at.clientHeight + 1 && /auto|scroll/.test(win.getComputedStyle(at).overflowY)) return at;
      }
      for (let at = area.parentElement; at && at !== doc.body; at = at.parentElement) {
        if (at.scrollHeight > at.clientHeight + 1 && /auto|scroll/.test(win.getComputedStyle(at).overflowY)) return at;
      }
      return win;
    }

    function putBack(hold) {
      const moved = topOf(hold.trigger) - hold.top;
      if (Math.abs(moved) < 1) return;
      scrollerOf(hold.trigger, hold.place.area).scrollBy({ top: moved, left: 0, behavior: 'instant' });
      const left = topOf(hold.trigger) - hold.top;
      if (Math.abs(left) < 1) return;
      hold.top += left;
      hold.shift?.(left);
    }

    function broughtBack(hold) {
      return Boolean(hold.place.row && !isLoading(hold.place.area) && bring(hold.place.row.value, hold.top));
    }

    function keepFocus(area) {
      if (!focused || focused.place.area !== area || focused.el.isConnected) return;
      const now = doc.activeElement;
      if (now && now !== doc.body) {
        focused = null;
        return;
      }
      const again = find(focused.place);
      if (again) again.focus({ preventScroll: true });
      else if (!isLoading(area)) focused = null;
    }

    function settle(area) {
      for (const [id, hold] of [...held]) {
        if (hold.place?.area !== area) continue;
        if (!hold.trigger.isConnected) {
          const again = find(hold.place) || (broughtBack(hold) ? find(hold.place) : null);
          if (!again) {
            if (isLoading(area)) continue;
            held.delete(id);
            hold.lost();
            continue;
          }
          hold.trigger = again;
          hold.place = describe(again, area);
          hold.moved(again);
        }
        if (hold.steady) putBack(hold);
      }
      keepFocus(area);
    }

    function watch(area) {
      if (!area || watched.has(area)) return;
      watched.add(area);
      new win.MutationObserver(() => settle(area)).observe(area, { childList: true, subtree: true });
      if (typeof win.ResizeObserver === 'function') new win.ResizeObserver(() => settle(area)).observe(area);
    }

    function hold(id, { trigger, moved = () => {}, lost = () => {}, shift = null, steady = true } = {}) {
      held.delete(id);
      if (!trigger?.getBoundingClientRect) return;
      const area = areaOf(trigger);
      watch(area);
      held.set(id, { trigger, moved, lost, shift, steady, top: topOf(trigger), place: area ? describe(trigger, area) : null });
    }

    function stays() {
      const steady = [...held.values()].filter(x => x.steady);
      return steady.length > 0 && steady.every(x => (x.trigger.isConnected
        ? Math.abs(topOf(x.trigger) - x.top) <= STILL_PX
        : Boolean(x.place && isLoading(x.place.area))));
    }

    doc.addEventListener('focusin', ev => {
      const area = areaOf(ev.target);
      watch(area);
      focused = area ? { el: ev.target, place: describe(ev.target, area) } : null;
    });
    doc.addEventListener('focusout', ev => {
      const left = ev.target;
      win.setTimeout(() => {
        if (focused?.el === left && left.isConnected && doc.activeElement !== left) focused = null;
      }, 0);
    });

    return {
      hold,
      release: id => { held.delete(id); },
      stays,
      forgetFocus: () => { focused = null; },
    };
  }

  root.OctoStageKeeper = { createStageKeeper, holdsRows };
})(typeof window !== 'undefined' ? window : globalThis);
