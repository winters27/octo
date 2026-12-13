// Libraries on the Library folder page, in Octo mode: every folder Octo serves as a library with
// its counts, state and who can play it, and adding, renaming, checking and removing one.
// Talks to /api/admin/libraries; who has which library is set per person on the Users page.
(function (root) {
  'use strict';

  const API = '/api/admin/libraries';
  const NO_ANSWER = 'Octo did not answer. Try again in a moment.';
  const PEOPLE_SHOWN = 3;
  const BUSY_MS = 2000;
  // After a check is asked for, the server may still say "Up to date" for a moment.
  const ASKS_AFTER_A_CHECK = 3;
  const BUSY_STATES = ['scanning', 'waiting'];
  const STATES = {
    ready: { words: 'Up to date', tone: 'ok' },
    scanning: { words: 'Checking now', tone: 'busy' },
    notMounted: { words: 'Folder not mounted', tone: 'warn' },
    waiting: { words: 'Starting', tone: 'busy' },
    notFound: { words: 'Folder not found', tone: 'bad' },
  };

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  const fmtNum = value => Number(value || 0).toLocaleString('en-US');
  const plural = (count, one, many) => `${fmtNum(count)} ${Number(count) === 1 ? one : many}`;

  function stateOf(lib) {
    return STATES[lib?.state] || STATES.waiting;
  }

  function kindWords(lib) {
    if (lib?.kind === 'main') return 'Music folder';
    if (lib?.kind === 'member') return lib.owner ? `Family: ${lib.owner}` : 'Family';
    return '';
  }

  function peopleWords(lib) {
    const people = Array.isArray(lib?.people) ? lib.people : [];
    if (!people.length) return 'Admins only';
    const shown = people.slice(0, PEOPLE_SHOWN).join(', ');
    const more = people.length - PEOPLE_SHOWN;
    const words = more > 0 ? `Admins, ${shown} and ${plural(more, 'other', 'others')}` : `Admins, ${shown}`;
    return lib.adminsOnly ? `${words}. New accounts don't get it.` : words;
  }

  function factsWords(lib) {
    return [plural(lib?.songs, 'song', 'songs'), plural(lib?.albums, 'album', 'albums')].join(' · ');
  }

  // What removing a library means, one thought a paragraph: who loses it first.
  function removeWords(lib) {
    const people = Array.isArray(lib?.people) ? lib.people : [];
    const songs = Number(lib?.songs || 0);
    const parts = [];
    if (people.length) {
      parts.push(`${people.length === 1 ? 'This person loses' : 'These people lose'} it: ${people.join(', ')}.`);
    }
    if (songs > 0) {
      parts.push(`${songs === 1 ? 'Its 1 song leaves' : `Its ${fmtNum(songs)} songs leave`} Octo and every app, with ${songs === 1 ? 'its' : 'their'} stars and play counts. Playlists keep their other songs.`);
    }
    parts.push(`The files stay where they are, in ${lib?.path || 'their folder'}.`);
    return parts.join('\n\n');
  }

  function infoHtml(lib) {
    const state = stateOf(lib);
    const kind = kindWords(lib);
    return '<div class="libs-name-line">'
      + `<span class="set-info-t libs-name">${esc(lib.name)}</span>`
      + (kind ? `<span class="libs-kind">${esc(kind)}</span>` : '')
      + `<span class="libs-state is-${esc(state.tone)}">${esc(state.words)}</span>`
      + '</div>'
      + `<div class="set-info-d libs-path">${esc(lib.path)}</div>`
      + `<div class="set-info-d libs-facts">${esc(factsWords(lib))}</div>`
      + `<div class="set-info-d libs-people"><span class="libs-people-k">Who can play it</span> ${esc(peopleWords(lib))}</div>`;
  }

  function rowHtml(lib) {
    const removable = lib.kind === 'added';
    return `<div class="set-row libs-row" data-lib-id="${esc(lib.id)}">`
      + `<div class="set-info libs-info">${infoHtml(lib)}</div>`
      + '<div class="libs-actions">'
      + `<button type="button" class="btn btn-ghost btn-sm" data-libs-action="scan" data-lib-id="${esc(lib.id)}">Check now</button>`
      + `<button type="button" class="btn btn-ghost btn-sm" data-libs-action="rename" data-lib-id="${esc(lib.id)}">Rename</button>`
      + (removable
        ? `<button type="button" class="btn btn-ghost btn-danger btn-sm" data-libs-action="remove" data-lib-id="${esc(lib.id)}">Remove</button>`
        : '')
      + '</div>'
      + '</div>';
  }

  function sectionHtml(payload) {
    const head = '<div class="set-head">'
      + '<h3 class="set-title">Libraries</h3>'
      + '<p class="set-desc">Each library is a folder apps show as its own music folder. Admins see every library. Choose who else does on the Users page, or on the Family page for its members.</p>'
      + '</div>';
    if (!payload) {
      return `${head}<div class="set-card libs-card"><div class="set-row"><div class="set-info-d">Loading libraries…</div></div></div>`;
    }
    if (payload.octoMode === false) {
      return `${head}<div class="set-card libs-card"><div class="set-row"><div class="set-info-d">${esc(payload.words || '')}</div></div></div>`;
    }
    const libs = Array.isArray(payload.libraries) ? payload.libraries : [];
    if (!libs.length) {
      return `${head}<div class="set-card libs-card"><div class="set-row"><div class="set-info-d">${esc(payload.words || 'No libraries yet.')}</div></div></div>`;
    }
    return `${head}<div class="set-card libs-card">${libs.map(rowHtml).join('')}`
      + '<div class="set-row libs-foot">'
      + '<div class="set-info-d">Add a folder of audiobooks, kids\' music or a second disk as its own library.</div>'
      + '<button type="button" class="btn btn-sm" data-libs-action="add">'
      + '<svg class="icon" aria-hidden="true"><use href="#i-plus"/></svg><span>Add library</span></button>'
      + '</div></div>';
  }

  function dialogHtml() {
    return '<form class="modal libs-modal" id="libs-form" role="dialog" aria-modal="true" aria-labelledby="libs-title" novalidate>'
      + '<div class="modal-title" id="libs-title">Add library</div>'
      + '<div class="modal-desc" id="libs-desc">Octo reads the folder, keeps watching it, and shows it to apps as its own music folder.</div>'
      + '<div class="modal-fields">'
      + '<div class="libs-field"><label class="libs-label" for="libs-name">Name</label>'
      + '<input class="set-input" id="libs-name" type="text" autocomplete="off" maxlength="80" placeholder="e.g. Audiobooks" /></div>'
      + '<div class="libs-field" id="libs-path-field"><label class="libs-label" for="libs-path">Folder</label>'
      + '<input class="set-input" id="libs-path" type="text" autocomplete="off" spellcheck="false" placeholder="/audiobooks" />'
      + '<div class="libs-hint">The full path as Octo sees it. In Docker, that is the path inside the container.</div></div>'
      + '<fieldset class="libs-field libs-who" id="libs-who-field"><legend class="libs-label">Who can play it</legend>'
      + '<label class="libs-choice"><input type="radio" name="libs-who" value="everyone" checked />'
      + '<span><span class="libs-choice-t">Everyone</span><span class="libs-choice-d">Every account gets it now, and so do accounts you add later. You can take it away per person on the Users page.</span></span></label>'
      + '<label class="libs-choice"><input type="radio" name="libs-who" value="admins" />'
      + '<span><span class="libs-choice-t">Only admins for now</span><span class="libs-choice-d">Give it to people one by one on the Users page, or on the Family page for its members.</span></span></label>'
      + '</fieldset>'
      + '</div>'
      + '<div class="modal-error" id="libs-error" role="alert"></div>'
      + '<div class="modal-actions">'
      + '<button type="button" class="btn btn-ghost" id="libs-cancel">Cancel</button>'
      + '<button type="submit" class="btn btn-primary" id="libs-submit">Add library</button>'
      + '</div>'
      + '</form>';
  }

  function mount(deps) {
    const doc = deps.document;
    const byId = id => doc.getElementById(id);
    const later = deps.setTimeout || ((fn, ms) => root.setTimeout?.(fn, ms));
    const never = deps.clearTimeout || (id => root.clearTimeout?.(id));
    let payload = null;
    let renaming = null;
    let drawn = null;
    let asked = 0;
    let timer = null;
    let asksLeft = 0;
    // The dialog as it was last opened, with the button that opened it; null while it is closed.
    let opened = null;

    function slot() {
      return byId('libraries-slot');
    }

    function listed(list) {
      return (list?.libraries || []).map(lib => `${lib.id}:${lib.kind}`).join(' ');
    }

    // Puts new words in the rows that changed and leaves every button where it is, so a button
    // being pressed or holding the keyboard is never swapped out. False when rows came or went.
    function drawInPlace(holder) {
      const rows = Array.from(holder.querySelectorAll?.('.libs-row') || []);
      const libs = payload?.libraries || [];
      if (!rows.length || rows.length !== libs.length || listed(drawn) !== listed(payload)) return false;
      rows.forEach((row, at) => {
        const html = infoHtml(libs[at]);
        if (html !== infoHtml(drawn.libraries[at])) row.querySelector('.libs-info').innerHTML = html;
      });
      return true;
    }

    function buttonAt(spot) {
      return Array.from(slot()?.querySelectorAll?.('[data-libs-action]') || [])
        .find(btn => btn.dataset.libsAction === spot.action && btn.dataset.libId === spot.id) || null;
    }

    const spotOf = btn => (btn?.dataset?.libsAction ? { action: btn.dataset.libsAction, id: btn.dataset.libId } : null);

    // The keyboard stays on the button it was on, or goes to Add library when that one is gone.
    function focusSpot(spot) {
      if (spot) (buttonAt(spot) || buttonAt({ action: 'add' }))?.focus?.({ preventScroll: true });
    }

    function draw() {
      const holder = slot();
      if (!holder) return;
      if (!drawInPlace(holder)) {
        const active = doc.activeElement;
        const spot = active && holder.contains?.(active) ? spotOf(active) : null;
        holder.innerHTML = sectionHtml(payload);
        focusSpot(spot);
      }
      drawn = payload;
    }

    function findLib(id) {
      return (payload?.libraries || []).find(lib => String(lib.id) === String(id)) || null;
    }

    // Asks again while a library is being read and its page is open, so "Checking now" ends here
    // by itself.
    function watch() {
      if (timer !== null) never(timer);
      timer = null;
      const busy = (payload?.libraries || []).some(lib => BUSY_STATES.includes(lib.state));
      if (!busy && asksLeft <= 0) return;
      if (!doc.querySelector('section[data-pane="library"]')?.classList?.contains('active')) return;
      asksLeft -= 1;
      timer = later(refresh, BUSY_MS);
    }

    async function refresh() {
      const mine = asked += 1;
      try {
        const r = await deps.api(API, { cache: 'no-store' });
        const answer = r?.ok ? await r.json() : null;
        if (mine !== asked) return payload;
        if (answer) {
          payload = answer;
          draw();
        }
      } catch { /* keep what is shown */ }
      if (mine === asked) watch();
      return payload;
    }

    function dialog() {
      let backdrop = byId('libs-modal');
      if (!backdrop) {
        backdrop = doc.createElement('div');
        backdrop.className = 'modal-backdrop';
        backdrop.id = 'libs-modal';
        backdrop.hidden = true;
        backdrop.innerHTML = dialogHtml();
        doc.body.appendChild(backdrop);
        byId('libs-form')?.addEventListener('submit', submit);
        byId('libs-cancel')?.addEventListener('click', close);
      }
      return backdrop;
    }

    // Heard on the whole page: a button switched off while it sends drops the keyboard there.
    function onKey(event) {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      event.preventDefault?.();
      close();
    }

    function refuse(words, field) {
      const refused = byId(field === 'path' ? 'libs-path' : 'libs-name');
      byId('libs-error').textContent = words;
      refused?.setAttribute?.('aria-invalid', 'true');
      refused?.focus?.();
    }

    function clearRefusal() {
      byId('libs-error').textContent = '';
      byId('libs-name')?.removeAttribute?.('aria-invalid');
      byId('libs-path')?.removeAttribute?.('aria-invalid');
    }

    function open(lib, opener) {
      const backdrop = dialog();
      if (!opened) doc.addEventListener('keydown', onKey);
      opened = { spot: spotOf(opener) };
      renaming = lib || null;
      byId('libs-title').textContent = lib ? `Rename ${lib.name}` : 'Add library';
      byId('libs-desc').textContent = lib
        ? 'Apps show this name for the library\'s music folder.'
        : 'Octo reads the folder, keeps watching it, and shows it to apps as its own music folder.';
      byId('libs-submit').textContent = lib ? 'Save name' : 'Add library';
      byId('libs-path-field').hidden = Boolean(lib);
      byId('libs-who-field').hidden = Boolean(lib);
      byId('libs-name').value = lib ? lib.name : '';
      byId('libs-path').value = '';
      const everyone = doc.querySelector('#libs-form input[value="everyone"]');
      if (everyone) everyone.checked = true;
      clearRefusal();
      const app = doc.querySelector('.app');
      if (app) app.inert = true;
      backdrop.hidden = false;
      byId('libs-name')?.focus?.();
    }

    function close() {
      const backdrop = byId('libs-modal');
      if (backdrop) backdrop.hidden = true;
      const app = doc.querySelector('.app');
      if (app) app.inert = false;
      renaming = null;
      const spot = opened?.spot;
      if (opened) doc.removeEventListener?.('keydown', onKey);
      opened = null;
      focusSpot(spot);
    }

    async function send(url, method, body) {
      const r = await deps.api(url, {
        method,
        headers: { 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      const data = r ? await r.json().catch(() => ({})) : {};
      return { ok: Boolean(r?.ok), data };
    }

    async function submit(event) {
      event?.preventDefault();
      const saveBtn = byId('libs-submit');
      const at = opened;
      const lib = renaming;
      clearRefusal();
      const name = (byId('libs-name')?.value || '').trim();
      const path = (byId('libs-path')?.value || '').trim();
      if (!name) {
        refuse('Give the library a name.', 'name');
        return;
      }
      if (!lib && !path) {
        refuse("Type the folder's full path, for example /audiobooks.", 'path');
        return;
      }
      const everyone = Boolean(doc.querySelector('#libs-form input[value="everyone"]')?.checked);
      if (saveBtn) saveBtn.disabled = true;
      let answer;
      try {
        answer = lib
          ? await send(`${API}/${encodeURIComponent(lib.id)}`, 'PUT', { name })
          : await send(API, 'POST', { name, path, everyone });
      } catch {
        answer = { ok: false, data: {} };
      }
      if (saveBtn) saveBtn.disabled = false;
      const { ok, data } = answer;
      if (!ok) {
        const words = data.error || NO_ANSWER;
        if (opened === at) refuse(words, data.field);
        else deps.toast?.(words, 'error');
        return;
      }
      if (opened === at) close();
      const now = data.library?.name || name;
      deps.toast?.(lib ? `Renamed to ${now}.` : `Added ${now}. Octo is reading its songs now.`, 'ok');
      if (!lib) asksLeft = ASKS_AFTER_A_CHECK;
      await refresh();
    }

    async function scan(id) {
      try {
        const { ok, data } = await send(`${API}/${encodeURIComponent(id)}/scan`, 'POST', { full: false });
        deps.toast?.(ok ? 'Checking this library now.' : (data.error || NO_ANSWER), ok ? 'ok' : 'error');
        if (!ok) return;
        asksLeft = ASKS_AFTER_A_CHECK;
        await refresh();
      } catch {
        deps.toast?.(NO_ANSWER, 'error');
      }
    }

    async function remove(id) {
      const lib = findLib(id);
      if (!lib) return;
      if (typeof deps.confirm === 'function') {
        const yes = await deps.confirm(`Remove ${lib.name}?`, removeWords(lib), 'Remove library', true);
        if (!yes) return;
      }
      try {
        const { ok, data } = await send(`${API}/${encodeURIComponent(lib.id)}`, 'DELETE');
        if (!ok) {
          deps.toast?.(data.error || NO_ANSWER, 'error');
          return;
        }
        deps.toast?.(`Removed ${lib.name}. Its files are still in ${lib.path}.`, 'ok');
        await refresh();
      } catch {
        deps.toast?.(NO_ANSWER, 'error');
      }
    }

    doc.addEventListener('click', event => {
      const btn = event.target.closest?.('[data-libs-action]');
      if (!btn || !slot()?.contains(btn)) return;
      const action = btn.dataset.libsAction;
      const id = btn.dataset.libId;
      if (action === 'add') open(null, btn);
      else if (action === 'rename') open(findLib(id), btn);
      else if (action === 'scan') scan(id);
      else if (action === 'remove') remove(id);
    });

    draw();
    return {
      refresh,
      openAdd: () => open(null),
      openRename: id => open(findLib(id)),
      submit,
      scan,
      remove,
      getState: () => ({ payload, renaming }),
    };
  }

  function autoMount() {
    const doc = root.document;
    if (!doc?.getElementById?.('libraries-slot') || root.OctoLibraries.controller) return;
    const controller = mount({
      document: doc,
      api: (...args) => (typeof root.api === 'function' ? root.api(...args) : root.fetch(...args)),
      toast: (...args) => (typeof root.toast === 'function' ? root.toast(...args) : undefined),
      confirm: (...args) => (typeof askConfirm === 'function' ? askConfirm(...args) : Promise.resolve(root.confirm(args[1]))),
    });
    root.OctoLibraries.controller = controller;
    const pane = doc.querySelector('section[data-pane="library"]');
    if (pane?.classList?.contains('active')) controller.refresh();
    if (pane && typeof root.MutationObserver === 'function') {
      let shown = pane.classList.contains('active');
      new root.MutationObserver(() => {
        const now = pane.classList.contains('active');
        if (now && !shown) controller.refresh();
        shown = now;
      }).observe(pane, { attributes: true, attributeFilter: ['class'] });
    }
  }

  root.OctoLibraries = {
    esc,
    stateOf,
    kindWords,
    peopleWords,
    factsWords,
    removeWords,
    rowHtml,
    sectionHtml,
    dialogHtml,
    mount,
    controller: null,
  };

  if (root.document?.readyState === 'loading') {
    root.document.addEventListener('DOMContentLoaded', autoMount);
  } else if (root.document) {
    root.setTimeout?.(autoMount, 0);
  }
})(typeof window !== 'undefined' ? window : globalThis);
