// Needs attention and Trash in the web player's Library: one list of what in the library wants
// a look, each item with the fixes that apply, and the library's trash with Put back and Empty
// trash. Registered as the `attention` view: it is entered only through `render` and left only
// through the cleanup `render` returns.
(function (root) {
  'use strict';

  const KINDS = [
    'missing', 'unreadable', 'no-cover', 'missing-tags', 'no-length', 'tag-mismatch', 'versions',
    'duplicates', 'split-album', 'no-lyrics', 'better-copy', 'held', 'failed-download',
    'not-found-import', 'interrupted-edit', 'old-trash',
  ];
  const LABELS = {
    missing: 'Missing files',
    unreadable: "Can't play",
    'no-cover': 'No cover',
    'missing-tags': 'Tag problems',
    'no-length': 'No length',
    'tag-mismatch': 'Tags disagree',
    versions: 'Other versions',
    duplicates: 'Possible duplicates',
    'split-album': 'Split albums',
    'no-lyrics': 'No lyrics',
    'better-copy': 'Better copies',
    held: 'Waiting for a check',
    'failed-download': 'Failed downloads',
    'not-found-import': 'Not found in imports',
    'interrupted-edit': 'Interrupted changes',
    'old-trash': 'Old trash',
  };
  const ALIASES = { covers: 'no-cover', lyrics: 'no-lyrics' };
  const PAGE = 100;
  const UNDO_MS = 10000;
  const UNDO_GRACE_MS = 3000;
  // The most items of one kind the server lists, and the Find lyrics batch and list page sizes
  const KIND_CAP = 5000;
  const LYRICS_BATCH = 50;
  const LYRICS_PAGE = 500;
  const WORDS = {
    empty: 'Nothing needs your attention.',
    emptyKind: 'Nothing of this kind needs your attention.',
    trashEmpty: 'The trash is empty.',
    loading: 'Looking through the library',
    loadingTrash: 'Opening the trash',
    failed: "Couldn't open this list",
    tryAgain: 'Try again',
    refresh: 'Refresh',
    more: 'Show more',
    capped: 'Only the first 5,000 of a kind show here. As you fix them, the rest move up.',
    fine: 'Marked as fine.',
    undo: 'Undo',
    back: 'Back on the list.',
    emptyTrash: 'Empty trash',
    putBack: 'Put back',
    puttingBack: 'Putting it back.',
    allow: 'Allow downloading again',
    keepCopy: 'Keep this one',
    best: 'Best copy',
    all: 'All',
    trash: 'Trash',
    kept: 'Kept what already changed.',
    finishing: 'Finishing the change.',
    done: 'Done.',
    fixed: 'Fixed.',
    keptBoth: 'Kept as they are.',
    stop: 'Stop',
    stopping: 'Stopping after these songs.',
    lyricsList: 'Getting the songs with no lyrics.',
    lyricsNone: 'No songs are waiting for lyrics.',
    lyricsBusy: 'Octo is already looking for lyrics.',
  };

  const arr = v => (Array.isArray(v) ? v : []);

  function fmtCount(n) {
    const v = Math.max(0, Math.floor(Number(n) || 0));
    return String(v).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
  }

  function plural(n, one, many) {
    return `${fmtCount(n)} ${Number(n) === 1 ? one : many}`;
  }

  // The kind a route names, or null for All (an unknown name shows everything)
  function kindOf(name) {
    const id = ALIASES[name] || name;
    return KINDS.includes(id) ? id : null;
  }

  function hashFor(kind) {
    if (kind === 'trash') return '#/trash';
    return kind ? `#/attention/${kind}` : '#/attention';
  }

  function listTotal(counts) {
    const c = counts || {};
    return KINDS.reduce((sum, k) => sum + (Number(c[k]) || 0), 0);
  }

  // One row on the page: the same song can need attention under two kinds at once
  function rowId(kind, key) {
    return `${kind}|${key}`;
  }

  function dateWords(ms) {
    const d = new Date(Number(ms) || 0);
    if (!ms || Number.isNaN(d.getTime())) return '';
    return d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  }

  // Where a trash row came from, in one word: a Manage change in Octo, an app, or Family (a pool
  // file no member had any more, or an app removal Octo no longer lists by itself)
  const SOURCES = { run: 'Octo', app: 'Apps', pool: 'Family' };

  function sourceLabel(row) {
    return SOURCES[row.source] || '';
  }

  // Nothing in the trash leaves on its own, so a row says only who removed it and when
  function removedLine(row) {
    const on = dateWords(row.removedAt);
    if (row.source === 'pool' && row.removedBy === 'family') {
      return `Removed when no one in Family had it any more${on ? `, on ${on}` : ''}.`;
    }
    return `Removed by ${row.removedBy || 'someone'}${on ? ` on ${on}` : ''}.`;
  }

  // Empty trash deletes everything the trash holds: songs removed in Octo, in the apps and from
  // Family alike
  function emptyAsk(total) {
    return {
      title: `Delete ${plural(total, 'song', 'songs')} for good?`,
      body: "This empties the trash. It can't be undone.",
    };
  }

  function lyricsLine(looked, total) {
    return `Looking for lyrics: ${fmtCount(looked)} of ${plural(total, 'song', 'songs')}.`;
  }

  function lyricsDone(found, looked, stopped) {
    return `Found lyrics for ${fmtCount(found)} of ${plural(looked, 'song', 'songs')}.${stopped ? ' Stopped.' : ''}`;
  }

  function chipHtml(id, label, n, hidden, active, esc) {
    const on = active === id;
    return `<button type="button" class="ma-chip${on ? ' is-on' : ''}" data-ma-act="go" data-ma-kind="${esc(id)}" aria-pressed="${on}"${hidden && !on ? ' hidden' : ''}>`
      + `${on ? '<svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>' : ''}`
      + `<span class="ma-chip-label">${esc(label)}</span>`
      + `<span class="ma-chip-n" data-ma-n="${esc(id)}">${n ? fmtCount(n) : ''}</span></button>`;
  }

  // Every chip is drawn; kinds with nothing are hidden, so a count change only flips `hidden`
  function chipsHtml(counts, active, esc) {
    const c = counts || {};
    const kinds = KINDS.map(k => chipHtml(k, LABELS[k], Number(c[k]) || 0, !(Number(c[k]) > 0), active, esc)).join('');
    return `<div class="ma-chips-wrap"><nav class="ma-chips" aria-label="What needs attention">`
      + `${chipHtml('', WORDS.all, listTotal(c), false, active, esc)}${kinds}`
      + `<span class="ma-chip-gap" aria-hidden="true"></span>`
      + `${chipHtml('trash', WORDS.trash, Number(c.trash) || 0, false, active, esc)}</nav></div>`;
  }

  function formatOf(copy) {
    const suffix = String(copy.suffix || '').toUpperCase();
    return [suffix, copy.bitRate ? `${copy.bitRate} kbps` : ''].filter(Boolean).join(' ');
  }

  // The fixes shown under an item; a duplicates item keeps "Keep this one" on each copy instead
  function rowFixes(item) {
    const fixes = arr(item.fixes);
    return item.kind === 'duplicates' ? fixes.filter(f => f.id !== 'keepThis') : fixes;
  }

  // A mark that changes nothing in the library: "This is fine", and "Keep both" on pairs
  const isMark = fix => fix.id === 'dismiss' || fix.id === 'keepBoth';

  function mainFix(item) {
    const shown = rowFixes(item);
    return shown.find(f => !isMark(f)) || arr(item.fixes).find(f => f.id === 'keepThis') || shown[0] || null;
  }

  // Every button names its row by kind and key
  function rowAttrs(item, esc) {
    return `data-ma-kind="${esc(item.kind)}" data-ma-key="${esc(item.key)}"`;
  }

  function fixButton(item, fix, main, esc) {
    const cls = isMark(fix) ? 'btn btn-ghost ma-fine' : fix === main ? 'btn' : 'btn btn-ghost';
    return `<button type="button" class="${cls}" data-ma-act="fix" ${rowAttrs(item, esc)} data-ma-fix="${esc(fix.id)}">${esc(fix.label)}</button>`;
  }

  function copyHtml(item, copy, esc) {
    const meta = [formatOf(copy), copy.best ? WORDS.best : ''].filter(Boolean).join(' · ');
    return `<li class="ma-copy${copy.best ? ' is-best' : ''}"><div class="ma-copy-text">`
      + `<span class="ma-copy-path">${esc(copy.path || copy.title || '')}</span>`
      + `${meta ? `<span class="ma-copy-meta">${esc(meta)}</span>` : ''}</div>`
      + `<button type="button" class="btn btn-ghost" data-ma-act="fix" ${rowAttrs(item, esc)} data-ma-fix="keepThis" data-ma-keep="${esc(copy.id)}">${WORDS.keepCopy}</button></li>`;
  }

  function itemHtml(item, esc) {
    const main = mainFix(item);
    const notes = arr(item.notes);
    const copies = arr(item.copies);
    return `<article class="ma-item" data-ma-row="${esc(rowId(item.kind, item.key))}">`
      + '<div class="ma-item-text">'
      + `<h3 class="ma-title">${esc(item.title || '')}</h3>`
      + `${item.detail ? `<p class="ma-detail">${esc(item.detail)}</p>` : ''}`
      + `${item.why ? `<p class="ma-why">${esc(item.why)}</p>` : ''}`
      + `${notes.length ? `<ul class="ma-notes">${notes.map(n => `<li>${esc(n)}</li>`).join('')}</ul>` : ''}`
      + `${copies.length ? `<ul class="ma-copies">${copies.map(c => copyHtml(item, c, esc)).join('')}</ul>` : ''}`
      + '</div>'
      + `<div class="ma-fixes">${rowFixes(item).map(f => fixButton(item, f, main, esc)).join('')}</div>`
      + `<p class="ma-does" data-ma-does>${esc(main ? main.does || '' : '')}</p>`
      + '<p class="ma-note" data-ma-note role="status"></p>'
      + '</article>';
  }

  // A row after its fix: a check only when the problem is gone; `undo` is `undo` (a mark) or
  // `undorun` (a Manage run)
  function settledHtml(item, words, how, esc) {
    const icon = how.fixed ? '<svg class="ic" aria-hidden="true"><use href="#pi-check"/></svg>' : '';
    return `<article class="ma-item is-settled${how.fixed ? ' is-fixed' : ''}" data-ma-row="${esc(rowId(item.kind, item.key))}">`
      + `<p class="ma-settled">${icon}<span><strong>${esc(item.title || '')}</strong> ${esc(words)}</span></p>`
      + `${how.undo ? `<button type="button" class="btn btn-ghost" data-ma-act="${how.undo}" ${rowAttrs(item, esc)}>${WORDS.undo}</button>` : ''}`
      + '<p class="ma-note" data-ma-note role="status"></p></article>';
  }

  function trashRowHtml(row, esc) {
    const meta = [row.artist, row.album].filter(Boolean).join(' · ');
    const named = rowAttrs({ kind: 'trash', key: row.key }, esc);
    return `<article class="ma-item ma-trash-row" data-ma-row="${esc(rowId('trash', row.key))}">`
      + '<div class="ma-item-text">'
      + `<h3 class="ma-title">${esc(row.title || '')}</h3>`
      + `${meta ? `<p class="ma-detail">${esc(meta)}</p>` : ''}`
      + `<p class="ma-why"><span class="ma-source" data-ma-source="${esc(row.source || '')}">${esc(sourceLabel(row))}</span>`
      + `<span>${esc(removedLine(row))}</span></p></div>`
      + '<div class="ma-fixes">'
      + `<button type="button" class="btn" data-ma-act="trash" ${named} data-ma-do="restore">${WORDS.putBack}</button>`
      + `${row.blocksDownloads ? `<button type="button" class="btn btn-ghost" data-ma-act="trash" ${named} data-ma-do="allowDownloads">${WORDS.allow}</button>` : ''}`
      + '</div><p class="ma-note" data-ma-note role="status"></p></article>';
  }

  function render(ctx) {
    const { el, client, core, esc } = ctx;
    const isTrash = ctx.route?.name === 'trash';
    const kind = isTrash ? null : kindOf(ctx.route?.kind);
    const active = isTrash ? 'trash' : kind || '';
    const setT = root.setTimeout ? root.setTimeout.bind(root) : setTimeout;
    const clearT = root.clearTimeout ? root.clearTimeout.bind(root) : clearTimeout;
    const timers = new Set();
    // `busy`, `undo` and `ran` are keyed by `rowId`; `ran` holds the Manage run a fix started,
    // for its Undo; `lyrics` is the Find lyrics run going, if any
    const s = {
      loading: true, loadingMore: false, error: '', counts: null, next: null, capped: [],
      items: [], rows: [], info: { runCount: 0, appCount: 0, poolCount: 0 }, busy: new Set(),
      undo: new Map(), ran: new Map(), lyrics: null, headNote: '',
    };
    let closed = false;
    let countsSeq = 0;
    let loadSeq = 0;
    const alive = () => !closed && !(ctx.signal && ctx.signal.aborted);
    const opts = () => (ctx.signal ? { signal: ctx.signal } : {});

    function later(fn, ms) {
      const id = setT(() => { timers.delete(id); if (alive()) fn(); }, ms);
      timers.add(id);
      return id;
    }

    function cancelTimer(id) {
      if (id === null || id === undefined) return;
      clearT(id);
      timers.delete(id);
    }

    function clearTimers() {
      timers.forEach(id => clearT(id));
      timers.clear();
    }

    // Leaving the page aborts `ctx.signal`: the Undo timers end and a Find lyrics run stops
    function onAbort() {
      clearTimers();
      if (s.lyrics) s.lyrics.stop = true;
    }
    if (ctx.signal && typeof ctx.signal.addEventListener === 'function') {
      ctx.signal.addEventListener('abort', onAbort, { once: true });
    }

    function rowEl(id) {
      return Array.from(el.querySelectorAll ? el.querySelectorAll('[data-ma-row]') : [])
        .find(row => row.getAttribute('data-ma-row') === id) || null;
    }

    function setBusy(id, on) {
      if (on) s.busy.add(id); else s.busy.delete(id);
      const row = rowEl(id);
      if (!row) return;
      row.setAttribute('aria-busy', on ? 'true' : 'false');
      row.querySelectorAll('button').forEach(b => { b.disabled = on; });
    }

    function swapRow(id, html) {
      const row = rowEl(id);
      if (row) row.outerHTML = html;
    }

    // Words in the row itself: what happened, why a fix failed, or a run's progress. `extra` adds
    // Refresh (`refresh`) or Stop (`stop`)
    function noteRow(id, words, extra) {
      const note = rowEl(id)?.querySelector('[data-ma-note]');
      if (!note) return;
      const button = extra === 'refresh'
        ? ` <button type="button" class="btn btn-ghost" data-ma-act="reload">${WORDS.refresh}</button>`
        : extra === 'stop'
          ? ` <button type="button" class="btn btn-ghost" data-ma-act="stoplyrics">${WORDS.stop}</button>`
          : '';
      note.innerHTML = `${esc(words)}${button}`;
    }

    // A failed fix says why in its row; "This changed" offers Refresh
    function failedRow(id, err) {
      const words = core.errorWords(err);
      if (!words) return;
      noteRow(id, words, err && err.octoCode === 'attention_changed' ? 'refresh' : '');
    }

    function patchCounts() {
      const c = s.counts || {};
      ctx.setTabCount('attention', listTotal(c));
      if (!el.querySelectorAll) return;
      el.querySelectorAll('[data-ma-n]').forEach(span => {
        const id = span.getAttribute('data-ma-n');
        const n = id === '' ? listTotal(c) : Number(c[id]) || 0;
        span.textContent = n ? fmtCount(n) : '';
        const chip = span.closest('.ma-chip');
        if (chip && KINDS.includes(id) && id !== active) chip.hidden = !(n > 0);
      });
      el.querySelectorAll('[data-ma-group]').forEach(group => {
        const k = group.getAttribute('data-ma-group');
        const badge = group.querySelector?.('.ma-group-n');
        if (!badge || !k) return;
        const n = Number(c[k]) || 0;
        badge.textContent = s.capped.includes(k) ? `${fmtCount(KIND_CAP)}+` : fmtCount(n);
      });
    }

    function stateCard(title, body, button) {
      return `<div class="state-card ma-state"><h3>${esc(title)}</h3>${body ? `<p>${esc(body)}</p>` : ''}${button || ''}</div>`;
    }

    function listHtml() {
      if (s.error) return stateCard(WORDS.failed, s.error, `<button type="button" class="btn" data-ma-act="reload">${WORDS.tryAgain}</button>`);
      if (s.loading) return `<div class="state-card is-loading ma-loading" role="status" aria-busy="true"><div class="state-mark" aria-hidden="true"></div><p>${isTrash ? WORDS.loadingTrash : WORDS.loading}</p></div>`;
      if (isTrash) return trashHtml();
      if (!s.items.length) return stateCard(kind ? WORDS.emptyKind : WORDS.empty, '');
      let html = '';
      for (const k of KINDS) {
        const items = s.items.filter(it => it.kind === k);
        if (!items.length) continue;
        const n = Number(s.counts?.[k]) || items.length;
        // A capped kind shows how many it lists, as a floor
        const shown = s.capped.includes(k) ? `${fmtCount(KIND_CAP)}+` : fmtCount(n);
        html += `<section class="ma-group" data-ma-group="${esc(k)}">`
          + `<h2 class="ma-group-head"><span>${esc(LABELS[k])}</span><span class="ma-group-n">${shown}</span></h2>`
          + `${items.map(it => itemHtml(it, esc)).join('')}</section>`;
      }
      return html + footHtml();
    }

    // Every song the trash holds: run, app and Family rows
    function trashTotal() {
      return s.info.runCount + s.info.appCount + s.info.poolCount;
    }

    function trashSum() {
      return `${plural(trashTotal(), 'song', 'songs')} in the trash`;
    }

    function trashHtml() {
      const total = trashTotal();
      const note = `<p class="ma-note ma-head-note" data-ma-head-note role="status">${esc(s.headNote)}</p>`;
      if (!s.rows.length) return `${stateCard(WORDS.trashEmpty, '')}${s.headNote ? note : ''}`;
      const head = `<div class="ma-trash-head"><p class="ma-trash-sum">${esc(trashSum())}</p>`
        + `${total > 0 ? `<button type="button" class="btn btn-danger" data-ma-act="empty">${WORDS.emptyTrash}</button>` : ''}${note}</div>`;
      return `${head}<section class="ma-group">${s.rows.map(r => trashRowHtml(r, esc)).join('')}</section>${footHtml()}`;
    }

    // After a Put back: the head's count, and no Empty trash once nothing is left
    function patchTrashHead() {
      const sum = el.querySelector ? el.querySelector('.ma-trash-sum') : null;
      if (sum) sum.textContent = trashSum();
      const btn = el.querySelector ? el.querySelector('[data-ma-act="empty"]') : null;
      if (btn && trashTotal() <= 0) btn.remove();
    }

    function noteHead(words) {
      const note = el.querySelector ? el.querySelector('[data-ma-head-note]') : null;
      if (note) note.textContent = words;
    }

    function footHtml() {
      const capped = !isTrash && s.capped.length ? `<p class="ma-capped">${WORDS.capped}</p>` : '';
      const more = s.next
        ? `<button type="button" class="btn btn-ghost ma-more" data-ma-act="more"${s.loadingMore ? ' disabled aria-busy="true"' : ''}>${WORDS.more}</button>`
        : '';
      return capped || more ? `<div class="ma-foot">${capped}${more}</div>` : '';
    }

    function paint() {
      el.innerHTML = `<div class="ma-view">${chipsHtml(s.counts, active, esc)}<div class="ma-list" aria-live="polite">${listHtml()}</div></div>`;
    }

    async function load(more) {
      if (more && (!s.next || s.loadingMore)) return;
      // Only the newest load paints: a Show more answered after a Refresh is dropped
      const seq = ++loadSeq;
      const params = { size: PAGE };
      if (isTrash) params.kind = 'trash';
      else if (kind) params.kind = kind;
      if (more) {
        params.cursor = s.next;
        s.loadingMore = true;
        const btn = el.querySelector ? el.querySelector('[data-ma-act="more"]') : null;
        if (btn) { btn.disabled = true; btn.setAttribute('aria-busy', 'true'); }
      } else {
        // A fresh list starts over: no Undo offer, busy row, timer or Find lyrics run carries on
        clearTimers();
        s.undo.clear();
        s.ran.clear();
        s.busy.clear();
        if (s.lyrics) s.lyrics.stop = true;
        s.lyrics = null;
        s.loading = true;
        s.loadingMore = false;
        s.error = '';
        paint();
      }
      const before = isTrash ? s.rows.length : s.items.length;
      try {
        const env = await client.call('getAttention', params, null, opts());
        if (!alive() || seq !== loadSeq) return;
        const v = core.readPayload(env, 'attention') || {};
        s.counts = v.counts || {};
        if (isTrash) {
          const t = v.trash || {};
          s.rows = more ? s.rows.concat(arr(t.rows)) : arr(t.rows);
          s.next = t.next || null;
          s.info = {
            runCount: Number(t.runCount) || 0,
            appCount: Number(t.appCount) || 0,
            poolCount: Number(t.poolCount) || 0,
          };
        } else {
          s.items = more ? s.items.concat(arr(v.items)) : arr(v.items);
          s.next = v.next || null;
          s.capped = arr(v.capped);
        }
        ctx.setTabCount('attention', listTotal(s.counts));
      } catch (err) {
        if (!alive() || seq !== loadSeq) return;
        const words = core.errorWords(err);
        if (more) {
          s.loadingMore = false;
          const btn = el.querySelector ? el.querySelector('[data-ma-act="more"]') : null;
          if (btn) { btn.disabled = false; btn.removeAttribute('aria-busy'); }
          if (words) ctx.toast(words, 'error');
          return;
        }
        if (!words) return;
        s.error = words;
      }
      s.loading = false;
      s.loadingMore = false;
      paint();
      s.headNote = '';
      if (more) {
        // Focus moves to the first row the page added, where the reader left off
        const rows = el.querySelectorAll ? el.querySelectorAll('[data-ma-row]') : [];
        const first = rows[before]?.querySelector('button');
        if (first) first.focus();
      }
    }

    async function refreshCounts() {
      const seq = ++countsSeq;
      try {
        const env = await client.call('getAttention', { size: 1 }, null, opts());
        if (!alive() || seq !== countsSeq) return;
        const v = core.readPayload(env, 'attention') || {};
        if (v.counts) s.counts = v.counts;
        patchCounts();
      } catch {
        // The chips keep their last counts; the next load reads them again
      }
    }

    function itemByKey(itemKind, key) {
      return s.items.find(it => it.kind === itemKind && it.key === key) || null;
    }

    function forget(item) {
      const at = s.items.indexOf(item);
      if (at >= 0) s.items.splice(at, 1);
      return at;
    }

    // `how`: `fixed` when the problem is gone, `undo` for the Undo the row offers
    function settled(item, words, how) {
      const id = rowId(item.kind, item.key);
      forget(item);
      s.busy.delete(id);
      swapRow(id, settledHtml(item, words, how, esc));
      ctx.announce(`${item.title || ''} ${words}`.trim());
      refreshCounts();
    }

    // The last row of a group gone takes the group with it; the last of the list shows the
    // empty state
    function dropRow(row) {
      const group = row.closest ? row.closest('.ma-group') : null;
      row.remove();
      if (group && !group.querySelector('[data-ma-row]')) group.remove();
      const listEl = el.querySelector ? el.querySelector('.ma-list') : null;
      if (listEl && !listEl.querySelector('[data-ma-row]')) {
        listEl.innerHTML = stateCard(kind ? WORDS.emptyKind : WORDS.empty, '');
      }
    }

    function focusTargetForDrop(row) {
      let cur = row.nextElementSibling;
      while (cur) {
        if (!cur.matches || cur.matches('[data-ma-row]')) {
          const b = cur.querySelector?.('button:not([disabled])') || cur.querySelector?.('button');
          if (b) return b;
        }
        cur = cur.nextElementSibling;
      }
      cur = row.previousElementSibling;
      while (cur) {
        if (!cur.matches || cur.matches('[data-ma-row]')) {
          const b = cur.querySelector?.('button:not([disabled])') || cur.querySelector?.('button');
          if (b) return b;
        }
        cur = cur.previousElementSibling;
      }
      const group = row.closest ? row.closest('.ma-group') : null;
      if (group) {
        let g = group.nextElementSibling;
        while (g) {
          if (!g.matches || g.matches('.ma-group')) {
            const b = g.querySelector?.('[data-ma-row] button:not([disabled])') || g.querySelector?.('button:not([disabled])') || g.querySelector?.('button');
            if (b) return b;
          }
          g = g.nextElementSibling;
        }
        g = group.previousElementSibling;
        while (g) {
          if (!g.matches || g.matches('.ma-group')) {
            const b = g.querySelector?.('[data-ma-row] button:not([disabled])') || g.querySelector?.('button:not([disabled])') || g.querySelector?.('button');
            if (b) return b;
          }
          g = g.previousElementSibling;
        }
      }
      return el.querySelector?.('.ma-chip.is-on')
        || el.querySelector?.('.ma-chip:not([hidden])')
        || el.querySelector?.('.ma-head')
        || row.ownerDocument?.querySelector?.('.ma-head, .m-head h1')
        || null;
    }

    function dropRowWithFocus(row) {
      const holdsFocus = Boolean(row.contains?.(row.ownerDocument?.activeElement));
      const fallback = holdsFocus ? focusTargetForDrop(row) : null;
      dropRow(row);
      if (holdsFocus && fallback) {
        if (!fallback.hasAttribute?.('tabindex') && !fallback.matches?.('button, a[href], input, select, textarea')) {
          fallback.setAttribute?.('tabindex', '-1');
        }
        fallback.focus?.();
      }
    }

    function markedFine(item, words) {
      const id = rowId(item.kind, item.key);
      const at = forget(item);
      s.busy.delete(id);
      swapRow(id, settledHtml(item, words, { fixed: true, undo: 'undo' }, esc));
      ctx.announce(`${item.title || ''} ${words}`.trim());
      const entry = { item, at, timer: null, remaining: UNDO_MS, startedAt: 0, hovered: false, focused: false };
      s.undo.set(id, entry);
      if (s.counts && Number(s.counts[item.kind]) > 0) s.counts[item.kind] = Number(s.counts[item.kind]) - 1;
      patchCounts();
      const finish = () => {
        entry.timer = null;
        if (!s.undo.has(id) || s.busy.has(id)) return;
        s.undo.delete(id);
        const row = rowEl(id);
        if (!row) return;
        dropRowWithFocus(row);
      };
      const arm = ms => {
        cancelTimer(entry.timer);
        entry.startedAt = Date.now();
        entry.remaining = ms;
        entry.timer = later(finish, ms);
      };
      const pause = () => {
        if (entry.timer === null) return;
        const elapsed = Math.max(0, Date.now() - entry.startedAt);
        entry.remaining = Math.max(UNDO_GRACE_MS, entry.remaining - elapsed);
        cancelTimer(entry.timer);
        entry.timer = null;
      };
      const maybeResume = () => {
        if (!alive() || !s.undo.has(id) || s.busy.has(id) || entry.hovered || entry.focused || entry.timer !== null) return;
        arm(Math.max(UNDO_GRACE_MS, entry.remaining));
      };
      const settledRow = rowEl(id);
      if (settledRow && typeof settledRow.addEventListener === 'function') {
        settledRow.addEventListener('pointerenter', () => {
          entry.hovered = true;
          pause();
        });
        settledRow.addEventListener('pointerleave', () => {
          entry.hovered = false;
          maybeResume();
        });
        settledRow.addEventListener('focusin', () => {
          entry.focused = true;
          pause();
        });
        settledRow.addEventListener('focusout', ev => {
          if (ev?.relatedTarget && settledRow.contains?.(ev.relatedTarget)) return;
          entry.focused = false;
          maybeResume();
        });
      }
      arm(UNDO_MS);
      refreshCounts();
    }

    async function undoFine(id) {
      const kept = s.undo.get(id);
      if (!kept || s.busy.has(id)) return;
      cancelTimer(kept.timer);
      kept.timer = null;
      setBusy(id, true);
      try {
        await client.post('attentionAction', { kind: kept.item.kind, key: kept.item.key, action: 'undismiss' }, opts());
        if (!alive()) return;
        s.undo.delete(id);
        s.busy.delete(id);
        s.items.splice(Math.max(0, Math.min(kept.at, s.items.length)), 0, kept.item);
        swapRow(id, itemHtml(kept.item, esc));
        ctx.announce(WORDS.back);
        refreshCounts();
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      }
    }

    // Undo of a fix a Manage run took: the run is put back as a run of its own
    async function undoRun(id) {
      const ran = s.ran.get(id);
      if (!ran || s.busy.has(id)) return;
      setBusy(id, true);
      try {
        const runId = await ctx.api.undo(ran.runId, opts());
        if (!alive()) return;
        s.ran.delete(id);
        s.busy.delete(id);
        if (runId) ctx.startRun(runId, { total: arr(ran.item.songIds).length, noun: 'songs' });
        swapRow(id, settledHtml(ran.item, WORDS.puttingBack, {}, esc));
        ctx.announce(`${ran.item.title || ''} ${WORDS.puttingBack}`.trim());
        refreshCounts();
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      }
    }

    // Find lyrics for the whole no-lyrics list, a batch of 50 at a time, with progress and Stop
    // in the row it was asked from
    async function findLyrics(item) {
      const id = rowId(item.kind, item.key);
      if (s.lyrics) {
        noteRow(id, WORDS.lyricsBusy, '');
        return;
      }
      const job = { stop: false, id };
      s.lyrics = job;
      setBusy(id, true);
      noteRow(id, WORDS.lyricsList, 'stop');
      let found = 0;
      let looked = 0;
      try {
        const ids = [];
        let cursor = null;
        do {
          const params = { kind: 'no-lyrics', size: LYRICS_PAGE };
          if (cursor) params.cursor = cursor;
          const env = await client.call('getAttention', params, null, opts());
          if (!alive() || job.stop) break;
          const v = core.readPayload(env, 'attention') || {};
          for (const it of arr(v.items)) ids.push(...arr(it.songIds).map(String));
          cursor = v.next || null;
        } while (cursor);
        for (let at = 0; at < ids.length && alive() && !job.stop; at += LYRICS_BATCH) {
          noteRow(id, lyricsLine(looked, ids.length), 'stop');
          try {
            const env = await client.post('attentionAction', {
              kind: 'no-lyrics', key: 'lyrics', action: 'findLyrics', ids: ids.slice(at, at + LYRICS_BATCH),
            }, opts());
            if (!alive()) return;
            const done = core.readPayload(env, 'attentionAction') || {};
            found += Number(done.found) || 0;
            looked += Number(done.looked) || 0;
          } catch (err) {
            // A batch whose songs all got lyrics meanwhile has nothing to send: go on
            if (!err || err.octoCode !== 'attention_changed') throw err;
          }
        }
        if (!alive()) return;
        const words = ids.length || job.stop ? lyricsDone(found, looked, job.stop) : WORDS.lyricsNone;
        setBusy(id, false);
        noteRow(id, words, 'refresh');
        ctx.announce(words);
        refreshCounts();
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      } finally {
        if (s.lyrics === job) s.lyrics = null;
      }
    }

    function stopLyrics() {
      if (!s.lyrics) return;
      s.lyrics.stop = true;
      noteRow(s.lyrics.id, WORDS.stopping, '');
    }

    function inspectorTarget(item, focus) {
      const album = focus === 'cover' && item.albumId;
      const ids = album ? [String(item.albumId)] : arr(item.songIds).map(String);
      return {
        kind: album ? 'album' : 'song',
        ids,
        items: ids.map(id => ({ id, title: item.title || '' })),
        count: ids.length,
        selection: { mode: 'ids', ids, stamps: {} },
        focus,
      };
    }

    async function clientFix(item, fix) {
      const id = rowId(item.kind, item.key);
      if (fix.client === 'edit' || fix.client === 'lookup' || fix.client === 'cover') {
        ctx.openInspector(inspectorTarget(item, fix.client));
        return;
      }
      if (fix.client === 'trash') {
        ctx.navigate(hashFor('trash'));
        return;
      }
      if (fix.client === 'lyrics') {
        findLyrics(item);
        return;
      }
      if (!item.runId) return;
      setBusy(id, true);
      try {
        let words = WORDS.done;
        let fixed = false;
        if (fix.client === 'finish') {
          const runId = await ctx.api.finish(item.runId, opts());
          if (!alive()) return;
          if (runId) ctx.startRun(runId, { total: 0, noun: 'songs' });
          words = WORDS.finishing;
        } else if (fix.client === 'putBack') {
          const runId = await ctx.api.undo(item.runId, opts());
          if (!alive()) return;
          if (runId) ctx.startRun(runId, { total: 0, noun: 'songs' });
          words = WORDS.puttingBack;
        } else if (fix.client === 'keep') {
          await client.post('manageKeep', { runId: item.runId }, opts());
          if (!alive()) return;
          words = WORDS.kept;
          fixed = true;
        }
        settled(item, words, { fixed });
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      }
    }

    async function runFix(itemKind, key, fixId, keep) {
      const item = itemByKey(itemKind, key);
      const id = rowId(itemKind, key);
      if (!item || s.busy.has(id)) return;
      const fix = arr(item.fixes).find(f => f.id === fixId);
      if (!fix) return;
      if (fix.client) return clientFix(item, fix);
      if (fix.ask) {
        const choice = await ctx.confirmAsk(
          fix.ask.title,
          fix.ask.body,
          [{ id: 'go', label: fix.ask.go, danger: true }, { id: 'cancel', label: 'Cancel' }],
          'cancel',
        );
        if (!alive() || choice !== 'go' || s.busy.has(id)) return;
      }
      setBusy(id, true);
      try {
        const env = await client.post('attentionAction', {
          kind: item.kind, key, action: fixId, check: item.check, keep: keep || undefined,
        }, opts());
        if (!alive()) return;
        const done = core.readPayload(env, 'attentionAction') || {};
        if (isMark(fix)) {
          markedFine(item, done.words || (fixId === 'keepBoth' ? WORDS.keptBoth : WORDS.fine));
          return;
        }
        if (done.runId) {
          // A Manage run took the fix: the row says it is fixed and offers the run's Undo
          s.ran.set(id, { item, runId: String(done.runId) });
          ctx.startRun(done.runId, { total: arr(item.songIds).length, noun: 'songs' });
          settled(item, WORDS.fixed, { fixed: true, undo: 'undorun' });
          return;
        }
        const fixed = done.state === 'fixed';
        settled(item, done.words || (fixed ? WORDS.fixed : WORDS.done), { fixed });
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      }
    }

    async function trashAction(key, action) {
      const id = rowId('trash', key);
      const row = s.rows.find(r => r.key === key);
      if (!row || s.busy.has(id)) return;
      setBusy(id, true);
      try {
        let words;
        let fixed = false;
        if (row.source === 'run') {
          const env = await client.post('manageUndo', { runId: row.runId, item: [row.item] }, opts());
          if (!alive()) return;
          const run = core.readPayload(env, 'manageRun');
          const runId = String(run?.runId || env?.runId || '');
          if (runId) ctx.startRun(runId, { total: 1, noun: 'songs' });
          if (run?.words) {
            // Only part went back: the row stays and says whose saved copy is gone
            setBusy(id, false);
            noteRow(id, String(run.words), 'refresh');
            ctx.announce(`${row.title || ''} ${run.words}`.trim());
            refreshCounts();
            return;
          }
          words = WORDS.puttingBack;
        } else {
          // App and Family rows go through the list's own door
          const env = await client.post('attentionAction', { kind: 'trash', key, action }, opts());
          if (!alive()) return;
          const done = core.readPayload(env, 'attentionAction') || {};
          words = done.words || WORDS.done;
          fixed = done.state === 'fixed';
        }
        s.busy.delete(id);
        if (action === 'restore') {
          s.rows = s.rows.filter(r => r.key !== key);
          const counted = row.source === 'run' ? 'runCount' : row.source === 'pool' ? 'poolCount' : 'appCount';
          s.info[counted] = Math.max(0, s.info[counted] - 1);
          swapRow(id, settledHtml({ ...row, kind: 'trash' }, words, { fixed }, esc));
          patchTrashHead();
        } else {
          row.blocksDownloads = false;
          swapRow(id, trashRowHtml(row, esc));
          noteRow(id, words, '');
        }
        ctx.announce(`${row.title || ''} ${words}`.trim());
        refreshCounts();
      } catch (err) {
        if (!alive()) return;
        setBusy(id, false);
        failedRow(id, err);
      }
    }

    async function emptyTrash() {
      const n = trashTotal();
      if (n <= 0 || s.busy.has('empty')) return;
      const ask = emptyAsk(n);
      const choice = await ctx.confirmAsk(
        ask.title,
        ask.body,
        [{ id: 'go', label: 'Delete for good', danger: true }, { id: 'cancel', label: 'Cancel' }],
        'cancel',
      );
      if (!alive() || choice !== 'go' || s.busy.has('empty')) return;
      s.busy.add('empty');
      const btn = el.querySelector ? el.querySelector('[data-ma-act="empty"]') : null;
      if (btn) btn.disabled = true;
      try {
        const env = await client.post('attentionAction', { kind: 'trash', key: 'all', action: 'empty', count: n }, opts());
        if (!alive()) return;
        const words = core.readPayload(env, 'attentionAction')?.words || WORDS.done;
        s.busy.delete('empty');
        s.headNote = words;
        ctx.announce(words);
        load(false);
      } catch (err) {
        if (!alive()) return;
        s.busy.delete('empty');
        if (btn) btn.disabled = false;
        const words = core.errorWords(err);
        if (!words) return;
        if (err && err.octoCode === 'attention_changed') {
          // The trash changed since it was shown: show what it holds now, with the reason on top
          s.headNote = words;
          load(false);
        } else {
          noteHead(words);
        }
      }
    }

    function onClick(ev) {
      const btn = ev.target?.closest ? ev.target.closest('[data-ma-act]') : null;
      if (!btn || btn.disabled) return;
      const act = btn.getAttribute('data-ma-act');
      const named = btn.getAttribute('data-ma-kind') || '';
      const key = btn.getAttribute('data-ma-key') || '';
      if (act === 'go') {
        ev.preventDefault?.();
        if (named !== active) ctx.navigate(hashFor(named));
      } else if (act === 'fix') {
        runFix(named, key, btn.getAttribute('data-ma-fix') || '', btn.getAttribute('data-ma-keep') || '');
      } else if (act === 'undo') {
        undoFine(rowId(named, key));
      } else if (act === 'undorun') {
        undoRun(rowId(named, key));
      } else if (act === 'trash') {
        trashAction(key, btn.getAttribute('data-ma-do') || '');
      } else if (act === 'empty') {
        emptyTrash();
      } else if (act === 'stoplyrics') {
        stopLyrics();
      } else if (act === 'more') {
        load(true);
      } else if (act === 'reload') {
        load(false);
      }
    }

    // The line under an item's fixes says what the fix under the pointer or focus does
    function onHint(ev) {
      const btn = ev.target?.closest ? ev.target.closest('[data-ma-fix]') : null;
      if (!btn) return;
      const item = itemByKey(btn.getAttribute('data-ma-kind') || '', btn.getAttribute('data-ma-key') || '');
      const fix = item && arr(item.fixes).find(f => f.id === btn.getAttribute('data-ma-fix'));
      const line = btn.closest('[data-ma-row]')?.querySelector('[data-ma-does]');
      if (fix && line && line.textContent !== fix.does) line.textContent = fix.does || '';
    }

    el.addEventListener('click', onClick);
    el.addEventListener('focusin', onHint);
    el.addEventListener('mouseover', onHint);
    load(false);

    return function cleanup() {
      closed = true;
      el.removeEventListener('click', onClick);
      el.removeEventListener('focusin', onHint);
      el.removeEventListener('mouseover', onHint);
      if (ctx.signal && typeof ctx.signal.removeEventListener === 'function') {
        ctx.signal.removeEventListener('abort', onAbort);
      }
      onAbort();
    };
  }

  root.OctoManageAttention = {
    KINDS, LABELS, SOURCES, kindOf, hashFor, listTotal, rowId, removedLine, emptyAsk,
    chipsHtml, itemHtml, trashRowHtml, render,
  };
  if (root.OctoManage && typeof root.OctoManage.registerView === 'function') {
    root.OctoManage.registerView('attention', { render });
  }
})(typeof window !== 'undefined' ? window : globalThis);
