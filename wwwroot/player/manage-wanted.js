// The Wanted view in the Library page: hearts on their way, what failed (with Retry), release
// requests ("Get it when it's out") and watched artists, for the signed-in person. Admins can
// switch to everyone's. manage.js mounts it through registerView('wanted'), in either server mode;
// the view itself never asks which mode the server runs in.
(function (root) {
  'use strict';

  const MONTHS_SHORT = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const MONTHS_LONG = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August',
    'September', 'October', 'November', 'December'];
  const ACTIVE_POLL_MS = 5000;
  const IDLE_POLL_MS = 60000;
  const TIMEOUT_MS = 20000;
  const SOME_HIDDEN = 'Some releases are hidden for this account.';
  const TRACKS_UNKNOWN = 'Track count not known';

  // Release dates are MusicBrainz calendar text ("2026-12-08", "2026-12", "2026"), read as text and
  // never through Date, so a zone west of UTC never shows the day before.
  function formatReleaseDate(date, precision) {
    const m = /^(\d{4})(?:-(\d{2}))?(?:-(\d{2}))?$/.exec(String(date || '').trim());
    if (!m) return 'Date not announced';
    const year = m[1];
    const month = m[2] ? Number(m[2]) : 0;
    const day = m[3] ? Number(m[3]) : 0;
    const p = precision && precision !== 'unknown' ? precision : (day ? 'day' : month ? 'month' : 'year');
    if (p === 'day' && month >= 1 && month <= 12 && day >= 1 && day <= 31) {
      return `${MONTHS_SHORT[month - 1]} ${day}, ${year}`;
    }
    if ((p === 'day' || p === 'month') && month >= 1 && month <= 12) return `${MONTHS_LONG[month - 1]} ${year}`;
    return year;
  }

  // What a release request's state means, in the person's words: `label` on the row, `more` under it.
  function stateWords(release) {
    const r = release || {};
    const detail = String(r.detail || '').trim();
    switch (r.state) {
      case 'waiting':
        return { label: `Out ${formatReleaseDate(r.date, r.precision)}`, more: 'Octo gets it when it comes out.', tone: 'wait' };
      case 'not-on-provider-yet':
        return { label: 'Out now', more: 'Not in stores yet. Octo checks again each day.', tone: 'wait' };
      case 'waiting-approval':
        return { label: 'Waiting for approval', more: 'A family manager decides on this request.', tone: 'wait' };
      case 'over-limit':
        return { label: 'Weekly requests used up', more: 'Octo asks again when the week turns.', tone: 'wait' };
      case 'getting':
        return { label: 'Getting it', more: 'It shows in your hearts while it downloads.', tone: 'busy' };
      case 'retrying':
        return { label: "Couldn't get it yet", more: detail ? `${detail} Octo tries again each day.` : 'Octo tries again each day.', tone: 'warn' };
      case 'not-found-yet':
        return { label: 'Not found yet', more: detail || 'Octo stopped looking. Retry to look again.', tone: 'bad', retry: true };
      case 'declined':
        return { label: 'Declined', more: detail || 'A family manager said no to this request.', tone: 'bad' };
      case 'refused':
        return { label: "Can't get this", more: detail || "This account can't get new music.", tone: 'bad' };
      case 'here':
        return { label: 'In your library', more: '', tone: 'good' };
      case 'dropped':
        return { label: 'Removed from MusicBrainz', more: 'MusicBrainz no longer lists this release.', tone: 'bad' };
      default:
        return { label: 'Checking', more: '', tone: 'wait' };
    }
  }

  // A heart on its way, in the person's words.
  function heartWords(state, progress) {
    switch (state) {
      case 'queued': return 'Waiting to start';
      case 'searching': return 'Looking for a copy';
      case 'downloading': {
        const pct = Number.isFinite(progress) ? Math.max(0, Math.min(100, Math.round(progress * 100))) : null;
        return pct === null ? 'Downloading' : `Downloading, ${pct}%`;
      }
      case 'verifying': return 'Checking the file';
      case 'importing': return 'Adding to your library';
      default: return 'On its way';
    }
  }

  // "Album", "EP", "Album, Live".
  function kindLine(primaryType, secondaryTypes) {
    const parts = [primaryType || 'Album'].concat(Array.isArray(secondaryTypes) ? secondaryTypes : []);
    return parts.filter(Boolean).join(', ');
  }

  function asArray(v) { return Array.isArray(v) ? v : []; }

  function render(ctx) {
    const { el, client, core, esc, toast, announce, confirmAsk, signal } = ctx;
    let disposed = false;
    let doc = null;
    let loadError = '';
    let everyone = false;
    let admin = false;
    // Each load and change takes a number; an answer overtaken by a newer one is dropped.
    let seq = 0;
    // Each picker search takes a number too; closing or reopening the picker moves it on.
    let searchSeq = 0;
    let pollTimer = null;
    // Rows with a change in flight, keyed by busyKey(user, key).
    const busy = new Set();
    // The watch picker: closed (null) or { query, state: idle|searching|error, results, error, chosen, autoGet }.
    let picker = null;
    // "Give to..." for one former name: closed (null) or { from, to } ('' until an account is chosen).
    let giving = null;
    const page = el.ownerDocument || root.document || null;

    const alive = () => !disposed && !(signal && signal.aborted);
    const opts = () => ({ signal, timeoutMs: TIMEOUT_MS });
    const scoped = params => (everyone ? { ...params, everyone: 'true' } : params);
    // The person's own rows have an empty user, so two people's rows of one item stay apart.
    const busyKey = (user, key) => `${user || ''}:${key}`;

    function closePicker() {
      picker = null;
      searchSeq += 1;
    }

    function schedulePoll() {
      if (pollTimer !== null) clearTimeout(pollTimer);
      pollTimer = null;
      if (!alive()) return;
      const active = asArray(doc?.hearts).length > 0
        || asArray(doc?.releases).some(r => r.state === 'getting');
      // A change in flight answers with the fresh list itself, and a repaint under the open picker
      // or an open "Give to..." would take the person's place in it: the poll waits for all three.
      pollTimer = setTimeout(() => {
        pollTimer = null;
        if (busy.size || picker || giving) schedulePoll();
        else load();
      }, active ? ACTIVE_POLL_MS : IDLE_POLL_MS);
    }

    function take(env) {
      doc = env?.wanted || doc || {};
      admin = Boolean(doc.isAdmin);
    }

    async function load() {
      const mine = ++seq;
      try {
        const env = await client.call('getWanted', scoped({}), null, opts());
        if (!alive() || mine !== seq) return;
        take(env);
        loadError = '';
      } catch (err) {
        if (!alive() || err?.aborted || mine !== seq) return;
        loadError = core.errorWords(err);
      }
      paint();
      schedulePoll();
    }

    // One change: the answer is the fresh Wanted, so the page repaints from it. A refused change
    // shows the server's words and reads the list again, since what the person saw may be old.
    // Answers whether the change was made.
    async function act(endpoint, params, rowKey, doneWords) {
      if (busy.has(rowKey)) return false;
      busy.add(rowKey);
      paint();
      const mine = ++seq;
      let made = false;
      try {
        const env = await client.post(endpoint, scoped(params), opts());
        if (!alive()) return false;
        if (mine === seq) take(env);
        if (doneWords) announce(doneWords);
        made = true;
        return true;
      } catch (err) {
        if (alive() && !err?.aborted) toast(core.errorWords(err), 'error');
        return false;
      } finally {
        busy.delete(rowKey);
        if (alive()) {
          paint();
          if (made) schedulePoll();
          else load();
        }
      }
    }

    async function search() {
      if (!picker) return;
      const query = picker.query.trim();
      if (!query) return;
      const mine = ++searchSeq;
      picker = { ...picker, state: 'searching', error: '', results: [], chosen: null, autoGet: false };
      paint();
      try {
        const env = await client.post('findArtistForWatch', { query }, opts());
        if (!alive() || !picker || mine !== searchSeq) return;
        picker = { ...picker, state: 'idle', results: asArray(env?.wantedArtists?.artist) };
      } catch (err) {
        if (!alive() || err?.aborted || !picker || mine !== searchSeq) return;
        picker = { ...picker, state: 'error', error: core.errorWords(err) };
      }
      const active = page ? page.activeElement : null;
      const inPicker = !active || active === page?.body || Boolean(el.querySelector?.('.w-picker')?.contains?.(active));
      paint();
      if (inPicker) {
        if (picker.results.length) {
          el.querySelector?.('[data-w="pick"]')?.focus?.();
        } else {
          const target = el.querySelector?.('[data-w-empty], .w-picker .w-error')
            || el.querySelector?.('[data-w-search]')
            || el.querySelector?.('[data-w-query]');
          target?.focus?.();
        }
      }
    }

    async function watchChosen() {
      const chosen = picker?.chosen;
      if (!chosen) return;
      const autoGet = Boolean(picker.autoGet);
      const made = await act('watchArtist', { mbid: chosen.mbid, name: chosen.name, autoGet: autoGet ? 'true' : 'false' },
        `watch:${chosen.mbid}`, `Watching ${chosen.name}`);
      // A refusal (MusicBrainz busy, Get it automatically not allowed) keeps the picker and its choice.
      if (alive() && made) {
        closePicker();
        paint();
      }
    }

    async function unwatch(mbid, name) {
      const choice = await confirmAsk(
        `Stop watching ${name}?`,
        "Requests Octo made on its own that haven't started go away. Requests you made stay.",
        [{ id: 'go', label: 'Stop watching', danger: true }, { id: 'cancel', label: 'Cancel' }],
        'cancel',
      );
      if (!alive() || choice !== 'go') return;
      await act('unwatchArtist', { mbid }, `artist:${mbid}`, `Stopped watching ${name}`);
    }

    async function cancel(release) {
      if (release.state === 'getting' || release.state === 'waiting-approval') {
        const choice = await confirmAsk(
          `Remove ${release.title}?`,
          release.state === 'getting'
            ? 'Octo stops getting it for you. Anyone else who asked for it still gets it.'
            : 'Your Family request for it is withdrawn.',
          [{ id: 'go', label: 'Remove', danger: true }, { id: 'cancel', label: 'Keep it' }],
          'cancel',
        );
        if (!alive() || choice !== 'go') return;
      }
      await act('cancelRequest', { rgMbid: release.rgMbid }, busyKey('', `rel:${release.rgMbid}`), `Removed ${release.title}`);
    }

    // Gives a former name's rows to the chosen account, after the admin says yes: it can't be
    // taken back from a current account.
    async function giveChosen() {
      const from = giving?.from;
      const to = giving?.to;
      if (!from || !to) return;
      const choice = await confirmAsk(
        `Give ${from}'s items to ${to}?`,
        `Their watched artists, release requests and failed downloads move to ${to}. This can't be undone.`,
        [{ id: 'go', label: 'Give', danger: true }, { id: 'cancel', label: 'Cancel' }],
        'cancel',
      );
      if (!alive() || choice !== 'go') return;
      const made = await act('moveWanted', { from, to }, busyKey('', `move:${from}`), `Gave ${from}'s items to ${to}`);
      if (alive() && made) {
        giving = null;
        paint();
      }
    }

    // A row of a name that is no longer an account, shown only in an admin's Everyone list under
    // "Not a current account". Hearts and import songs are not Wanted's rows and stay where they are.
    function isFormer(item) {
      if (!everyone || !item || !item.user) return false;
      const name = String(item.user).toLowerCase();
      return asArray(doc?.formerUsers).some(n => String(n).toLowerCase() === name);
    }

    function findRelease(rg) {
      return asArray(doc?.releases).find(r => r.rgMbid === rg && !r.user) || null;
    }

    function findArtist(mbid) {
      return asArray(doc?.artists).find(a => a.mbid === mbid && !a.user) || null;
    }

    function onClick(ev) {
      const target = ev.target && typeof ev.target.closest === 'function' ? ev.target.closest('[data-w]') : null;
      if (!target || !alive()) return;
      const w = target.getAttribute('data-w');
      const data = name => target.getAttribute(name) || '';
      if (w === 'scope') {
        const next = data('data-v') === 'everyone';
        if (next === everyone) return;
        everyone = next;
        doc = null;
        // The picker watches for the person themselves, so it closes when the list changes hands.
        closePicker();
        giving = null;
        paint();
        load();
      } else if (w === 'retry') {
        const user = data('data-user');
        const key = data('data-key');
        act('retryWanted', user ? { key, user } : { key }, busyKey(user, key), 'Trying again');
      } else if (w === 'request') {
        act('requestRelease', { rgMbid: data('data-rg') }, busyKey('', `rel:${data('data-rg')}`), "Octo gets it when it's out");
      } else if (w === 'cancel') {
        const release = findRelease(data('data-rg'));
        if (release) cancel(release);
      } else if (w === 'unwatch') {
        const artist = findArtist(data('data-mbid'));
        if (artist) unwatch(artist.mbid, artist.name);
      } else if (w === 'auto') {
        const artist = findArtist(data('data-mbid'));
        if (artist) {
          act('watchArtist', { mbid: artist.mbid, name: artist.name, autoGet: artist.autoGet ? 'false' : 'true' },
            `artist:${artist.mbid}`, artist.autoGet ? 'Get it automatically is off' : 'Get it automatically is on');
        }
      } else if (w === 'watch-open') {
        searchSeq += 1;
        picker = { query: '', state: 'idle', results: [], error: '', chosen: null, autoGet: false };
        paint();
        const input = el.querySelector('[data-w-query]');
        if (input && typeof input.focus === 'function') input.focus();
      } else if (w === 'watch-close') {
        closePicker();
        paint();
      } else if (w === 'pick' && picker) {
        const chosen = picker.results.find(a => a.mbid === data('data-mbid')) || null;
        picker = { ...picker, chosen };
        paint();
      } else if (w === 'pick-auto' && picker?.chosen) {
        picker = { ...picker, autoGet: !picker.autoGet };
        paint();
      } else if (w === 'watch-go') {
        watchChosen();
      } else if (w === 'give-open') {
        giving = { from: data('data-from'), to: '' };
        paint();
      } else if (w === 'give-close') {
        giving = null;
        paint();
      } else if (w === 'give-go') {
        giveChosen();
      }
    }

    function onSubmit(ev) {
      const form = ev.target;
      if (!form || form.getAttribute('data-w-form') !== 'find') return;
      ev.preventDefault();
      const input = el.querySelector('[data-w-query]');
      if (picker && input) picker = { ...picker, query: String(input.value || '') };
      search();
    }

    // What the person types is kept as they type, so any repaint puts it back. Choosing an account
    // for "Give to..." repaints, so Give turns on.
    function onInput(ev) {
      const input = ev.target;
      if (!input || typeof input.hasAttribute !== 'function') return;
      if (giving && input.hasAttribute('data-w-give-to')) {
        const next = String(input.value || '');
        if (next === giving.to) return;
        giving = { ...giving, to: next };
        paint();
        return;
      }
      if (!picker || !input.hasAttribute('data-w-query')) return;
      picker = { ...picker, query: String(input.value || '') };
    }

    function attrEscape(value) {
      return String(value)
        .replace(/\\/g, '\\\\')
        .replace(/"/g, '\\"')
        .replace(/\n/g, '\\a ')
        .replace(/\r/g, '\\d ')
        .replace(/\f/g, '\\c ');
    }

    function onKeydown(ev) {
      if (!alive()) return;
      if (ev.key === 'Escape') {
        if (page?.querySelector?.('#account-menu:not([hidden]), #modal-backdrop:not([hidden]), #immersive-view:not([hidden]), #queue-drawer-backdrop:not([hidden])')) return;
        if (picker) {
          ev.preventDefault?.();
          ev.stopPropagation?.();
          closePicker();
          paint();
          el.querySelector?.('[data-w="watch-open"]')?.focus?.();
          return;
        }
        if (giving) {
          const from = giving.from;
          ev.preventDefault?.();
          ev.stopPropagation?.();
          giving = null;
          paint();
          el.querySelector?.(`[data-w="give-open"][data-from="${attrEscape(from)}"]`)?.focus?.();
          return;
        }
        return;
      }
      if ((ev.key === 'ArrowDown' || ev.key === 'ArrowUp') && picker && picker.results.length) {
        const target = ev.target && typeof ev.target.closest === 'function' ? ev.target.closest('[data-w="pick"]') : null;
        if (!target) return;
        const mbid = target.getAttribute('data-mbid') || '';
        const idx = picker.results.findIndex(a => a.mbid === mbid);
        if (idx < 0) return;
        ev.preventDefault?.();
        const delta = ev.key === 'ArrowDown' ? 1 : -1;
        const nextIdx = (idx + delta + picker.results.length) % picker.results.length;
        const chosen = picker.results[nextIdx];
        picker = { ...picker, chosen };
        paint();
        el.querySelector?.(`[data-w="pick"][data-mbid="${attrEscape(chosen.mbid)}"]`)?.focus?.();
      }
    }

    function captureFocus() {
      const active = page ? page.activeElement : null;
      if (!active || (typeof el.contains === 'function' && !el.contains(active))) return null;
      if (typeof active.hasAttribute !== 'function') return null;
      if (active.hasAttribute('data-w-query')) {
        return {
          kind: 'query',
          start: typeof active.selectionStart === 'number' ? active.selectionStart : null,
          end: typeof active.selectionEnd === 'number' ? active.selectionEnd : null,
        };
      }
      if (active.hasAttribute('data-w-give-to')) return { kind: 'give-to' };
      if (active.hasAttribute('data-w-search')) return { kind: 'search' };
      const w = active.getAttribute('data-w');
      if (!w) return null;
      const attrs = { 'data-w': w };
      for (const name of ['data-key', 'data-user', 'data-rg', 'data-mbid', 'data-v', 'data-from']) {
        const val = active.getAttribute(name);
        if (val !== null && val !== '') attrs[name] = val;
      }
      return { kind: 'control', attrs };
    }

    function restoreFocus(saved) {
      if (!saved || typeof el.querySelector !== 'function') return;
      if (saved.kind === 'query') {
        const input = el.querySelector('[data-w-query]');
        if (!input || typeof input.focus !== 'function') return;
        input.focus();
        const len = String(input.value || '').length;
        const start = saved.start === null ? len : Math.min(saved.start, len);
        const end = saved.end === null ? start : Math.min(saved.end, len);
        if (typeof input.setSelectionRange === 'function') {
          try { input.setSelectionRange(start, end); } catch { }
        }
        return;
      }
      if (saved.kind === 'give-to') {
        el.querySelector('[data-w-give-to]')?.focus?.();
        return;
      }
      if (saved.kind === 'search') {
        el.querySelector('[data-w-search]')?.focus?.();
        return;
      }
      if (saved.kind === 'control') {
        const sel = Object.entries(saved.attrs).map(([k, v]) => `[${k}="${attrEscape(v)}"]`).join('');
        const next = el.querySelector(sel);
        if (next && !next.disabled && typeof next.focus === 'function') next.focus();
      }
    }

    function forLine(item) {
      return item.user ? `<span class="w-for">for ${esc(item.user)}</span>` : '';
    }

    function heartsHtml() {
      const hearts = asArray(doc?.hearts);
      if (!hearts.length) return '';
      const rows = hearts.map(h => `
        <li class="w-row">
          <div class="w-main">
            <div class="w-title">${esc(h.title || h.album || 'Untitled')}</div>
            <div class="w-sub">${esc([h.artist, h.album].filter(Boolean).join(', '))} ${forLine(h)}</div>
          </div>
          <div class="w-state is-busy">${esc(heartWords(h.state, h.progress))}</div>
        </li>`).join('');
      return `<section class="w-section glaze"><h3 class="w-h">On the way</h3><ul class="w-list">${rows}</ul></section>`;
    }

    function failedHtml() {
      const failed = asArray(doc?.failed).filter(f => !(isFormer(f) && String(f.key || '').startsWith('acq:')));
      if (!failed.length) return '';
      const rows = failed.map(f => {
        const key = String(f.key || '');
        const going = busy.has(busyKey(f.user, key));
        return `
        <li class="w-row">
          <div class="w-main">
            <div class="w-title">${esc(f.title || 'Untitled')}</div>
            <div class="w-sub">${esc([f.artist, f.album].filter(Boolean).join(', '))} ${forLine(f)}</div>
            <div class="w-why">${esc(f.kind === 'import' ? `Import: ${f.why || 'No source had this song.'}` : (f.why || "The download didn't finish."))}</div>
          </div>
          <button class="btn btn-sm" data-w="retry" data-key="${esc(key)}"${f.user ? ` data-user="${esc(f.user)}"` : ''}${going ? ' disabled aria-busy="true"' : ''}>${going ? 'Trying' : 'Retry'}</button>
        </li>`;
      }).join('');
      return `<section class="w-section glaze"><h3 class="w-h">Couldn't get these</h3><ul class="w-list">${rows}</ul></section>`;
    }

    function releaseActions(r, words) {
      if (r.user) {
        const theirs = busy.has(busyKey(r.user, `rel:${r.rgMbid}`));
        return words.retry
          ? `<button class="btn btn-sm" data-w="retry" data-key="rel:${esc(r.rgMbid)}" data-user="${esc(r.user)}"${theirs ? ' disabled aria-busy="true"' : ''}>${theirs ? 'Trying' : 'Retry'}</button>`
          : '';
      }
      const going = busy.has(busyKey('', `rel:${r.rgMbid}`));
      const retry = words.retry
        ? `<button class="btn btn-sm" data-w="retry" data-key="rel:${esc(r.rgMbid)}"${going ? ' disabled aria-busy="true"' : ''}>${going ? 'Trying' : 'Retry'}</button>`
        : '';
      const remove = r.state === 'here' || r.state === 'dropped' ? 'Clear' : 'Remove';
      return `${retry}<button class="btn btn-sm btn-ghost" data-w="cancel" data-rg="${esc(r.rgMbid)}"${going ? ' disabled aria-busy="true"' : ''}>${remove}</button>`;
    }

    function releasesHtml() {
      const releases = asArray(doc?.releases).filter(r => !isFormer(r));
      if (!releases.length) return '';
      const rows = releases.map(r => {
        const words = stateWords(r);
        return `
        <li class="w-row">
          <div class="w-main">
            <div class="w-title">${esc(r.title || 'Untitled')}</div>
            <div class="w-sub">${esc(r.artist || '')}, ${esc(kindLine(r.primaryType, r.secondaryTypes))}, ${esc(formatReleaseDate(r.date, r.precision))} ${forLine(r)}</div>
            ${words.more ? `<div class="w-why">${esc(words.more)}</div>` : ''}
            ${r.tracksKnown === false ? `<div class="w-note">${esc(TRACKS_UNKNOWN)}</div>` : ''}
          </div>
          <div class="w-state is-${words.tone}">${esc(words.label)}</div>
          <div class="w-acts">${releaseActions(r, words)}</div>
        </li>`;
      }).join('');
      return `<section class="w-section glaze"><h3 class="w-h">Releases</h3><ul class="w-list">${rows}</ul></section>`;
    }

    function groupRow(artist, g, upcoming) {
      const mine = !artist.user;
      const asked = Boolean(g.state);
      const going = busy.has(busyKey('', `rel:${g.rgMbid}`));
      let right = '';
      if (asked) {
        right = `<div class="w-state is-${stateWords(g).tone}">${esc(stateWords(g).label)}</div>`;
      } else if (mine) {
        right = `<button class="btn btn-sm${upcoming ? ' btn-primary' : ''}" data-w="request" data-rg="${esc(g.rgMbid)}"${going ? ' disabled aria-busy="true"' : ''}>${upcoming ? "Get it when it's out" : 'Get it'}</button>`;
      }
      return `
        <li class="w-row is-sub">
          <div class="w-main">
            <div class="w-title">${esc(g.title || 'Untitled')}</div>
            <div class="w-sub">${esc(kindLine(g.primaryType, g.secondaryTypes))}, ${esc(formatReleaseDate(g.date, g.precision))}</div>
          </div>
          ${right}
        </li>`;
    }

    // An admin's Everyone list: each name that is no longer an account, its rows by their titles,
    // and one "Give to..." that moves them all to a current account.
    function formerHtml() {
      const names = everyone ? asArray(doc?.formerUsers) : [];
      if (!names.length) return '';
      const accounts = asArray(doc?.accounts);
      const lower = n => String(n || '').toLowerCase();
      const line = (title, what) => `
          <li class="w-row is-sub">
            <div class="w-main">
              <div class="w-title">${esc(title || 'Untitled')}</div>
              <div class="w-sub">${esc(what)}</div>
            </div>
          </li>`;
      const cards = names.map(name => {
        const theirs = item => lower(item.user) === lower(name);
        const rows = asArray(doc.releases).filter(theirs).map(r => line(r.title, `Release, ${stateWords(r).label}`))
          .concat(asArray(doc.artists).filter(theirs).map(a => line(a.name, 'Watching')))
          .concat(asArray(doc.failed).filter(f => theirs(f) && String(f.key || '').startsWith('acq:'))
            .map(f => line(f.title, "Couldn't get it")));
        const going = busy.has(busyKey('', `move:${name}`));
        const open = giving && lower(giving.from) === lower(name);
        const control = open
          ? `<div class="w-give" role="group" aria-label="Give ${esc(name)}'s items to an account">
              <select class="w-input w-give-to" data-w-give-to aria-label="Account">
                <option value=""${giving.to ? '' : ' selected'}>Choose an account</option>
                ${accounts.map(a => `<option value="${esc(a)}"${a === giving.to ? ' selected' : ''}>${esc(a)}</option>`).join('')}
              </select>
              <button class="btn btn-sm btn-ghost" data-w="give-close">Cancel</button>
              <button class="btn btn-sm btn-primary" data-w="give-go"${going || !giving.to ? ' disabled' : ''}${going ? ' aria-busy="true"' : ''}>Give</button>
            </div>`
          : `<button class="btn btn-sm" data-w="give-open" data-from="${esc(name)}"${going || !accounts.length ? ' disabled' : ''}>Give to...</button>`;
        return `
        <article class="w-artist glaze">
          <div class="w-artist-head">
            <div class="w-main"><div class="w-name">${esc(name)}</div></div>
            <div class="w-acts">${control}</div>
          </div>
          ${rows.length ? `<ul class="w-list">${rows.join('')}</ul>` : ''}
        </article>`;
      }).join('');
      return `<section class="w-section"><h3 class="w-h">Not a current account</h3>${cards}</section>`;
    }

    function artistsHtml() {
      const artists = asArray(doc?.artists).filter(a => !isFormer(a));
      const head = `<div class="w-head-row"><h3 class="w-h">Watched artists</h3>${everyone ? '' : `<button class="btn btn-sm" data-w="watch-open"><svg class="ic" aria-hidden="true"><use href="#pi-bell"/></svg>Watch an artist</button>`}</div>`;
      const cards = artists.map(a => {
        const mine = !a.user;
        const going = busy.has(`artist:${a.mbid}`);
        const upcoming = asArray(a.upcoming);
        const recent = asArray(a.recent);
        const groups = upcoming.map(g => groupRow(a, g, true)).join('') + recent.map(g => groupRow(a, g, false)).join('');
        const controls = mine ? `
          <div class="w-acts">
            <button class="m-switch-opt w-auto${a.autoGet ? ' is-on' : ''}" data-w="auto" data-mbid="${esc(a.mbid)}" role="switch" aria-checked="${a.autoGet ? 'true' : 'false'}"${going ? ' disabled' : ''}><svg class="ic m-switch-check" aria-hidden="true"><use href="#pi-check"/></svg>Get it automatically</button>
            <button class="btn btn-sm btn-ghost" data-w="unwatch" data-mbid="${esc(a.mbid)}"${going ? ' disabled' : ''}>Stop watching</button>
          </div>` : '';
        return `
        <article class="w-artist glaze">
          <div class="w-artist-head">
            <div class="w-main"><div class="w-name">${esc(a.name || 'Unknown artist')}</div>${a.user ? `<div class="w-sub">${forLine(a)}</div>` : ''}</div>
            ${controls}
          </div>
          ${groups ? `<ul class="w-list">${groups}</ul>` : '<p class="m-quiet w-none">No new or coming albums or EPs right now.</p>'}
        </article>`;
      }).join('');
      return `<section class="w-section">${head}${pickerHtml()}${cards}</section>`;
    }

    function pickerHtml() {
      if (!picker) return '';
      const results = picker.state === 'searching'
        ? '<p class="m-quiet">Searching MusicBrainz</p>'
        : picker.state === 'error'
          ? `<p class="w-error" role="alert" tabindex="-1">${esc(picker.error)}</p>`
          : picker.results.length
            ? `<ul class="w-picks" role="radiogroup" aria-label="Artists">${picker.results.map(a => `
                <li><button class="w-pick${picker.chosen?.mbid === a.mbid ? ' is-on' : ''}" role="radio" aria-checked="${picker.chosen?.mbid === a.mbid ? 'true' : 'false'}" data-w="pick" data-mbid="${esc(a.mbid)}">
                  <span class="w-name">${esc(a.name)}</span>
                  <span class="w-sub">${esc([a.disambiguation, a.kind, a.country].filter(Boolean).join(', '))}</span>
                </button></li>`).join('')}</ul>`
            : picker.query ? '<p class="m-quiet" data-w-empty tabindex="-1">No artists by that name on MusicBrainz.</p>' : '';
      const chosen = Boolean(picker.chosen);
      return `
        <div class="w-picker glaze">
          <form class="w-find" data-w-form="find">
            <input class="w-input" data-w-query type="search" value="${esc(picker.query)}" placeholder="Artist name" aria-label="Artist name" autocomplete="off" />
            <button class="btn btn-sm" type="submit" data-w-search>Search</button>
          </form>
          ${results}
          <div class="w-picker-foot">
            <button class="m-switch-opt w-auto${picker.autoGet ? ' is-on' : ''}" data-w="pick-auto" role="switch" aria-checked="${picker.autoGet ? 'true' : 'false'}"${chosen ? '' : ' disabled'}><svg class="ic m-switch-check" aria-hidden="true"><use href="#pi-check"/></svg>Get it automatically</button>
            <span class="m-quiet">Octo gets each new album and EP as it comes out.</span>
            <span class="w-grow"></span>
            <button class="btn btn-sm btn-ghost" data-w="watch-close">Cancel</button>
            <button class="btn btn-sm btn-primary" data-w="watch-go"${chosen ? '' : ' disabled'}>Watch</button>
          </div>
        </div>`;
    }

    function scopeHtml() {
      if (!admin) return '';
      const opt = (v, label) => `<button class="m-switch-opt${(v === 'everyone') === everyone ? ' is-on' : ''}" data-w="scope" data-v="${v}" aria-pressed="${(v === 'everyone') === everyone ? 'true' : 'false'}"><svg class="ic m-switch-check" aria-hidden="true"><use href="#pi-check"/></svg>${label}</button>`;
      return `<div class="w-scope m-switch" role="group" aria-label="Whose items">${opt('mine', 'Mine')}${opt('everyone', 'Everyone')}</div>`;
    }

    function paint() {
      if (!alive()) return;
      const savedFocus = captureFocus();
      if (!doc) {
        el.innerHTML = `<div class="w-view">${scopeHtml()}${loadError
          ? `<div class="state-card is-error"><h3>Couldn't open Wanted</h3><p>${esc(loadError)}</p></div>`
          : '<div class="state-card is-loading w-loading" role="status" aria-busy="true"><div class="state-mark" aria-hidden="true"></div><p>Loading Wanted</p></div>'}</div>`;
        restoreFocus(savedFocus);
        return;
      }
      const sections = heartsHtml() + failedHtml() + releasesHtml() + formerHtml();
      const empty = !sections && !asArray(doc.artists).length && !picker && !doc.someHidden;
      el.innerHTML = `
        <div class="w-view">
          ${scopeHtml()}
          ${loadError ? `<p class="w-error" role="alert">${esc(loadError)}</p>` : ''}
          ${empty ? `<div class="state-card"><h3>Nothing wanted yet</h3><p>Watch an artist and Octo lists their new and coming albums here. Hearts on their way, and anything that couldn't be found, show here too.</p></div>` : ''}
          ${sections}
          ${doc.someHidden ? `<p class="w-hidden">${esc(SOME_HIDDEN)}</p>` : ''}
          ${artistsHtml()}
        </div>`;
      restoreFocus(savedFocus);
    }

    function cleanup() {
      if (disposed) return;
      disposed = true;
      if (pollTimer !== null) clearTimeout(pollTimer);
      pollTimer = null;
      closePicker();
      giving = null;
      busy.clear();
      el.removeEventListener('click', onClick);
      el.removeEventListener('submit', onSubmit);
      el.removeEventListener('input', onInput);
      el.removeEventListener('change', onInput);
      el.removeEventListener('keydown', onKeydown);
      if (signal && typeof signal.removeEventListener === 'function') signal.removeEventListener('abort', cleanup);
    }

    el.addEventListener('click', onClick);
    el.addEventListener('submit', onSubmit);
    el.addEventListener('input', onInput);
    el.addEventListener('change', onInput);
    el.addEventListener('keydown', onKeydown);
    if (signal && typeof signal.addEventListener === 'function') signal.addEventListener('abort', cleanup, { once: true });
    if (signal && signal.aborted) {
      cleanup();
      return cleanup;
    }
    paint();
    load();

    return cleanup;
  }

  root.OctoWanted = { formatReleaseDate, stateWords, heartWords, kindLine, render, SOME_HIDDEN, TRACKS_UNKNOWN };
  if (root.OctoManage && typeof root.OctoManage.registerView === 'function') {
    root.OctoManage.registerView('wanted', { render });
  }
})(typeof window !== 'undefined' ? window : globalThis);
