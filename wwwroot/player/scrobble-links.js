// The Scrobbling settings section: the signed-in person links their own Last.fm (last.fm's web
// approval in a new tab) and ListenBrainz (a user token Octo checks before keeping), and unlinks
// either. Exposed as window.OctoScrobbleLinks: render() for the pane, mount(pane, deps) after.
(function (root) {
  'use strict';

  const POLL_MS = 2000;
  const CODES = Object.freeze({
    notOcto: 'scrobble-links-not-octo',
    noLastFmKey: 'lastfm-no-key',
    tokenRefused: 'listenbrainz-token-refused',
    tokenMissing: 'listenbrainz-token-missing',
  });
  const WORDS = Object.freeze({
    loading: 'Checking your links…',
    unreachable: "Octo couldn't load your links. Check your connection and try again.",
    retry: 'Try again',
    lastFm: 'Last.fm',
    listenBrainz: 'ListenBrainz',
    linked: 'Linked',
    notLinked: 'Not linked',
    link: 'Link Last.fm',
    linkAgain: 'Link again',
    unlink: 'Unlink',
    waiting: 'Waiting for you to approve Octo on last.fm…',
    cancel: 'Stop waiting',
    popupBlocked: 'Your browser blocked the last.fm tab. Use the button to open it.',
    openLastFm: 'Open last.fm',
    lastFmNote: 'Approve Octo on last.fm and your plays are scrobbled to your account.',
    lastFmLinked: account => (account ? `Scrobbling to ${account}.` : 'Scrobbling to your Last.fm account.'),
    lastFmDone: account => (account ? `Linked to Last.fm as ${account}.` : 'Linked to Last.fm.'),
    lastFmNotYet: 'Last.fm is not linked yet. Approve Octo on last.fm, or try again.',
    lastSent: play => `Last sent: ${play.artist}, ${play.title}`,
    lastFmOff: 'Sending plays to Last.fm is switched off on this server right now. Your link is kept.',
    listenBrainzNote: 'Paste your user token from your ListenBrainz settings. Octo checks it with ListenBrainz before keeping it.',
    listenBrainzChoice: 'Link your own account and Octo sends what you play there.',
    listenBrainzLinked: (account, server) => {
      if (server !== 'ListenBrainz') return `Sending your listens to ${account ? `${account} on ` : ''}${server}.`;
      return account ? `Sending listens to ${account}.` : 'Sending your listens to ListenBrainz.';
    },
    listenBrainzShared: server => `Your plays go to the ${server} account your admin set for this server. Link your own to send them to yours.`,
    listenBrainzInvalid: server => `${server} no longer accepts your token. Paste a new one to keep sending listens.`,
    listenBrainzOff: 'Sending listens is switched off on this server right now. Your link is kept.',
    serverLabel: 'Your listens go to',
    tokenLabel: 'ListenBrainz user token',
    tokenPlaceholder: 'Paste your user token',
    otherTokenLabel: server => `API key from ${server}`,
    otherTokenPlaceholder: 'Paste your API key',
    otherTokenWhere: server => `Make an API key in ${server}'s own settings, then paste it here. Octo checks it before keeping it.`,
    tokenFirst: server => (server === 'ListenBrainz' ? 'Paste your ListenBrainz user token first.' : `Paste your API key from ${server} first.`),
    tokenWhere: 'Find your token',
    linkToken: 'Link',
    replaceToken: 'Replace token',
    keepToken: 'Cancel',
    checking: 'Checking…',
    lbDone: (account, server) => (account ? `Linked to ${server} as ${account}.` : `Linked to ${server}.`),
    noAnswer: "Octo didn't answer. Check your connection and try again.",
    openDashboard: 'Open the dashboard',
    openLastFmPage: 'Last.fm page',
    openListenBrainzPage: 'ListenBrainz page',
  });

  function esc(value) {
    return String(value ?? '').replace(/[&<>"']/g, ch => ({
      '&': '&amp;',
      '<': '&lt;',
      '>': '&gt;',
      '"': '&quot;',
      "'": '&#39;',
    })[ch]);
  }

  function errorWords(err) {
    const answered = err?.octoCode || (typeof err?.code === 'number' && err.code > 0 && err.name !== 'AbortError');
    return (answered && err.message) || WORDS.noAnswer;
  }

  function logoHtml(id) {
    return `<svg class="sl-logo" aria-hidden="true"><use href="#${id}"/></svg>`;
  }

  function dashboardHtml(ui, pages) {
    if (!ui.owner || !ui.adminHref) return '';
    const links = pages.map(([tab, label]) => `<a class="btn btn-ghost btn-sm" href="${esc(ui.adminHref(`/admin#${tab}`))}">${esc(label)}</a>`).join('');
    return `<div class="sl-actions">${links}</div>`;
  }

  function callbackBase(loc) {
    const origin = String(loc?.origin || '');
    const pathname = String(loc?.pathname || '');
    const at = pathname.toLowerCase().indexOf('/player');
    return origin + (at > 0 ? pathname.slice(0, at) : '');
  }

  function lastFmView(links, ui = {}) {
    const lf = links?.lastFm || {};
    if (!lf.available) {
      return { state: 'unavailable', chip: null, notes: [{ text: lf.message || '', tone: 'plain' }], action: null };
    }
    const notes = [];
    if (ui.waiting) {
      notes.push({ text: WORDS.waiting, tone: 'plain' });
      if (ui.blockedUrl) notes.push({ text: WORDS.popupBlocked, tone: 'warn' });
      return { state: 'waiting', chip: null, notes, action: 'cancel', openUrl: ui.blockedUrl || null };
    }
    if (lf.linked) {
      notes.push({ text: WORDS.lastFmLinked(lf.account), tone: 'plain' });
      if (lf.lastSent && lf.lastSent.artist) notes.push({ text: WORDS.lastSent(lf.lastSent), tone: 'plain' });
      if (lf.sending === false) notes.push({ text: WORDS.lastFmOff, tone: 'plain' });
      return { state: 'linked', chip: WORDS.linked, notes, action: 'unlink' };
    }
    if (lf.notice) {
      notes.push({ text: lf.notice, tone: 'warn' });
      return { state: 'refused', chip: null, notes, action: 'link', actionLabel: WORDS.linkAgain };
    }
    notes.push({ text: WORDS.lastFmNote, tone: 'plain' });
    return { state: 'unlinked', chip: null, notes, action: 'link', actionLabel: WORDS.link };
  }

  function listenServers(lb) {
    return Array.isArray(lb?.servers) && lb.servers.length > 1 ? lb.servers : [];
  }

  function pickedServer(lb, ui) {
    const servers = listenServers(lb);
    if (servers.includes(ui.lbServer)) return ui.lbServer;
    return (lb?.linked && lb.server) || 'ListenBrainz';
  }

  function listenBrainzView(links) {
    const lb = links?.listenBrainz || {};
    const server = lb.server || 'ListenBrainz';
    const notes = [];
    if (lb.linked) {
      if (lb.valid === false) {
        notes.push({ text: lb.detail && server !== 'ListenBrainz' ? lb.detail : WORDS.listenBrainzInvalid(server), tone: 'warn' });
      } else {
        notes.push({ text: WORDS.listenBrainzLinked(lb.account, server), tone: 'plain' });
      }
      if (lb.trouble && lb.trouble.message && lb.valid !== false) notes.push({ text: lb.trouble.message, tone: 'warn' });
      if (lb.sending === false) notes.push({ text: WORDS.listenBrainzOff, tone: 'plain' });
      return { state: lb.valid === false ? 'invalid' : 'linked', chip: lb.valid === false ? null : WORDS.linked, notes, action: 'unlink', formLabel: WORDS.replaceToken };
    }
    const note = listenServers(lb).length ? WORDS.listenBrainzChoice : WORDS.listenBrainzNote;
    notes.push({ text: lb.sharedToken ? WORDS.listenBrainzShared(server) : note, tone: 'plain' });
    return { state: 'unlinked', chip: null, notes, action: null, formLabel: WORDS.linkToken };
  }

  function notesHtml(notes) {
    return notes
      .filter(note => note.text)
      .map(note => `<div class="settings-note${note.tone === 'warn' ? ' sl-note-warn' : ''}">${esc(note.text)}</div>`)
      .join('');
  }

  function chipHtml(text) {
    return text ? `<span class="role-chip sl-chip">${esc(text)}</span>` : '';
  }

  function lastFmRow(view, ui) {
    const busy = ui.busy;
    let action = '';
    if (view.state === 'unavailable') {
      action = dashboardHtml(ui, [['lastfm', WORDS.openDashboard]]);
    } else if (view.action === 'link') {
      action = `<button type="button" class="btn btn-primary btn-sm" data-sl-lastfm-link${busy ? ' disabled' : ''}>${esc(view.actionLabel || WORDS.link)}</button>`;
    } else if (view.action === 'unlink') {
      action = `<button type="button" class="btn btn-ghost btn-sm" data-sl-lastfm-unlink${busy ? ' disabled' : ''}>${esc(WORDS.unlink)}</button>`;
    } else if (view.action === 'cancel') {
      const open = view.openUrl
        ? `<a class="btn btn-primary btn-sm" href="${esc(view.openUrl)}" target="_blank" rel="noopener" data-sl-lastfm-open>${esc(WORDS.openLastFm)}</a>`
        : '';
      action = `<div class="sl-actions">${open}<button type="button" class="btn btn-ghost btn-sm" data-sl-lastfm-cancel>${esc(WORDS.cancel)}</button></div>`;
    }
    return `
      <div class="settings-row" data-sl-lastfm-state="${esc(view.state)}">
        <div class="settings-label-wrap">
          <div class="settings-label sl-label">${logoHtml('b-lastfm')}${esc(WORDS.lastFm)}${chipHtml(view.chip)}</div>
          ${notesHtml(view.notes)}
        </div>
        ${action}
      </div>`;
  }

  function whereHtml(server, tokenPage) {
    if (server !== 'ListenBrainz') return `<div class="settings-note">${esc(WORDS.otherTokenWhere(server))}</div>`;
    return /^https:\/\//i.test(String(tokenPage || ''))
      ? `<a class="sl-where" href="${esc(tokenPage)}" target="_blank" rel="noopener noreferrer">${esc(WORDS.tokenWhere)}</a>`
      : '';
  }

  function serverPickHtml(lb, server, off) {
    const servers = listenServers(lb);
    if (!servers.length) return '';
    const options = servers.map(name => `<option value="${esc(name)}"${name === server ? ' selected' : ''}>${esc(name)}</option>`).join('');
    return `
        <label class="sl-server">
          <span class="settings-note">${esc(WORDS.serverLabel)}</span>
          <select class="settings-select" data-sl-lb-server${off}>${options}</select>
        </label>`;
  }

  function listenBrainzRows(view, ui, lb) {
    const off = ui.busy ? ' disabled' : '';
    const linked = view.state === 'linked';
    const formOpen = !linked || ui.lbReplacing;
    const replace = linked && !formOpen
      ? `<button type="button" class="btn btn-ghost btn-sm" data-sl-lb-replace${off}>${esc(WORDS.replaceToken)}</button>`
      : '';
    const unlink = view.action === 'unlink'
      ? `<div class="sl-actions">${replace}<button type="button" class="btn btn-ghost btn-sm" data-sl-lb-unlink${off}>${esc(WORDS.unlink)}</button></div>`
      : '';
    return `
      <div class="settings-row" data-sl-lb-state="${esc(view.state)}">
        <div class="settings-label-wrap">
          <div class="settings-label sl-label">${logoHtml('b-listenbrainz')}${esc(WORDS.listenBrainz)}${chipHtml(view.chip)}</div>
          ${notesHtml(view.notes)}
        </div>
        ${unlink}
      </div>${formOpen ? tokenFormHtml(view, ui, lb, linked) : ''}`;
  }

  function tokenFormHtml(view, ui, lb, linked) {
    const off = ui.busy ? ' disabled' : '';
    const server = pickedServer(lb, ui);
    const own = server !== 'ListenBrainz';
    const error = ui.lbError ? `<div class="auth-error sl-error" role="alert">${esc(ui.lbError)}</div>` : '';
    const keep = linked
      ? `<button type="button" class="btn btn-ghost btn-sm" data-sl-lb-keep${off}>${esc(WORDS.keepToken)}</button>`
      : '';
    return `
      <div class="settings-row settings-row-stack">${serverPickHtml(lb, server, off)}
        <form class="sl-token-form" data-sl-lb-form autocomplete="off">
          <label class="field sl-token-field">
            <span>${esc(own ? WORDS.otherTokenLabel(server) : WORDS.tokenLabel)}</span>
            <input type="password" name="token" data-sl-lb-token autocomplete="off" spellcheck="false" placeholder="${esc(own ? WORDS.otherTokenPlaceholder : WORDS.tokenPlaceholder)}"${off} />
          </label>
          ${keep}
          <button type="submit" class="btn btn-primary btn-sm" data-sl-lb-submit${off}>${esc(ui.lbChecking ? WORDS.checking : view.formLabel)}</button>
        </form>
        ${error}
        ${whereHtml(server, lb?.tokenPage)}
      </div>`;
  }

  function contentHtml(links, ui = {}) {
    if (ui.state === 'loading') {
      return `<div class="settings-card"><div class="settings-row"><div class="settings-note" role="status">${esc(WORDS.loading)}</div></div></div>`;
    }
    if (ui.state === 'notOcto' || ui.state === 'error') {
      const retry = ui.state === 'error'
        ? `<button type="button" class="btn btn-ghost btn-sm" data-sl-retry>${esc(WORDS.retry)}</button>`
        : '';
      const pages = ui.state === 'notOcto'
        ? dashboardHtml(ui, [['lastfm', WORDS.openLastFmPage], ['listenbrainz', WORDS.openListenBrainzPage]])
        : '';
      return `<div class="settings-card"><div class="settings-row"><div class="settings-label-wrap"><div class="settings-note">${esc(ui.message || WORDS.unreachable)}</div></div>${pages || retry}</div></div>`;
    }
    const off = links && links.scrobblingAllowed === false && links.scrobblingOffMessage
      ? `<div class="settings-card" data-sl-off><div class="settings-row"><div class="settings-label-wrap"><div class="settings-note sl-note-warn">${esc(links.scrobblingOffMessage)}</div></div>${dashboardHtml(ui, [['users', WORDS.openDashboard]])}</div></div>`
      : '';
    return `
      ${off}
      <div class="settings-card">${lastFmRow(lastFmView(links, ui), ui)}</div>
      <div class="settings-card">${listenBrainzRows(listenBrainzView(links), ui, links?.listenBrainz)}</div>`;
  }

  function render() {
    return `
      <div class="settings-group sl-group">
        <div class="settings-group-title">Scrobbling</div>
        <div class="sl-host" data-scrobble-links aria-live="polite">${contentHtml(null, { state: 'loading' })}</div>
      </div>`;
  }

  function mount(paneEl, deps = {}) {
    const host = paneEl?.querySelector?.('[data-scrobble-links]');
    const client = deps.client;
    if (!host || !client) return null;
    const win = deps.window || root;
    const toast = typeof deps.toast === 'function' ? deps.toast : () => {};
    const timers = deps.timers || { set: (fn, ms) => setTimeout(fn, ms), clear: id => clearTimeout(id) };
    const ui = { state: 'loading', busy: false, waiting: false, blockedUrl: null, lbError: '', lbChecking: false, lbReplacing: false, lbServer: '', owner: deps.owner === true, adminHref: deps.adminHref };
    let links = null;
    let tab = null;
    let pollTimer = null;
    let waitUntil = 0;
    let painted = '';

    function paint({ keepToken = true } = {}) {
      if (!host.isConnected && deps.requireConnected !== false) return;
      const html = contentHtml(links, ui);
      if (html === painted && keepToken) return;
      const before = keepToken ? host.querySelector('[data-sl-lb-token]') : null;
      const typed = before && {
        value: before.value,
        focused: before === host.ownerDocument?.activeElement,
        range: [before.selectionStart, before.selectionEnd],
      };
      host.innerHTML = html;
      painted = html;
      const field = host.querySelector('[data-sl-lb-token]');
      if (!typed || !field) return;
      field.value = typed.value;
      if (!typed.focused || field.disabled) return;
      field.focus();
      field.setSelectionRange?.(...typed.range);
    }

    async function load({ verify = false } = {}) {
      try {
        const env = await client.call('getScrobbleLinks', verify ? { verify: 'true' } : {});
        links = env.scrobbleLinks || null;
        ui.state = links ? 'ready' : 'error';
        if (links?.listenBrainz?.linked && host.querySelector('[data-sl-lb-token]')?.value) ui.lbReplacing = true;
      } catch (err) {
        if (err && err.octoCode === CODES.notOcto) {
          ui.state = 'notOcto';
          ui.message = err.message;
        } else {
          ui.state = 'error';
          ui.message = WORDS.unreachable;
        }
      }
      paint();
      return links;
    }

    function stopWaiting() {
      if (pollTimer !== null) timers.clear(pollTimer);
      pollTimer = null;
      ui.waiting = false;
      ui.blockedUrl = null;
      win.removeEventListener?.('message', onMessage);
    }

    async function settleWaiting(finalCheck) {
      const fresh = await load();
      if (fresh?.lastFm?.linked) {
        stopWaiting();
        paint();
        toast(WORDS.lastFmDone(fresh.lastFm.account), 'info');
        return true;
      }
      if (finalCheck) {
        stopWaiting();
        paint();
        toast(WORDS.lastFmNotYet, 'error');
      }
      return false;
    }

    function poll() {
      pollTimer = null;
      if (!ui.waiting) return;
      if (!host.isConnected && deps.requireConnected !== false) {
        stopWaiting();
        return;
      }
      const closed = Boolean(tab && tab.closed);
      const expired = Date.now() >= waitUntil;
      settleWaiting(closed || expired).then(done => {
        if (!done && ui.waiting) pollTimer = timers.set(poll, POLL_MS);
      });
    }

    function onMessage(event) {
      if (!event || event.origin !== win.location?.origin) return;
      if (!event.data || event.data.octo !== 'lastfm-link') return;
      if (!ui.waiting) return;
      if (pollTimer !== null) timers.clear(pollTimer);
      pollTimer = null;
      settleWaiting(!event.data.linked).then(done => {
        if (!done && ui.waiting) pollTimer = timers.set(poll, POLL_MS);
      });
    }

    async function startLastFm() {
      tab = null;
      try {
        tab = win.open ? win.open('about:blank', '_blank') : null;
      } catch {
        tab = null;
      }
      ui.busy = true;
      paint();
      try {
        const env = await client.call('linkLastFm', { callbackBase: callbackBase(win.location) });
        const link = env.lastFmLink || {};
        ui.busy = false;
        ui.waiting = true;
        waitUntil = Date.now() + Math.max(60, Number(link.expiresInSeconds) || 600) * 1000;
        if (tab) {
          tab.location.href = link.url;
        } else {
          ui.blockedUrl = link.url;
        }
        win.addEventListener?.('message', onMessage);
        paint();
        pollTimer = timers.set(poll, POLL_MS);
      } catch (err) {
        try { tab?.close?.(); } catch {}
        tab = null;
        ui.busy = false;
        paint();
        toast(errorWords(err), 'error');
        if (err && err.octoCode === CODES.noLastFmKey) load();
      }
    }

    async function unlinkLastFm() {
      ui.busy = true;
      paint();
      try {
        const env = await client.call('unlinkLastFm');
        toast(env.scrobbleLink?.message || WORDS.notLinked, 'info');
      } catch (err) {
        toast(errorWords(err), 'error');
      }
      ui.busy = false;
      await load();
    }

    async function linkListenBrainz(token) {
      const value = String(token || '').trim();
      const server = pickedServer(links?.listenBrainz, ui);
      if (!value) {
        ui.lbError = WORDS.tokenFirst(server);
        paint();
        host.querySelector('[data-sl-lb-token]')?.focus?.();
        return;
      }
      ui.busy = true;
      ui.lbChecking = true;
      ui.lbError = '';
      paint();
      try {
        const choice = listenServers(links?.listenBrainz).length ? { server } : {};
        const env = await client.post('linkListenBrainz', { token: value, ...choice });
        ui.busy = false;
        ui.lbChecking = false;
        ui.lbReplacing = false;
        ui.lbServer = '';
        toast(WORDS.lbDone(env.scrobbleLink?.account, server), 'info');
        paint({ keepToken: false });
        await load({ verify: true });
      } catch (err) {
        ui.busy = false;
        ui.lbChecking = false;
        ui.lbError = errorWords(err);
        paint();
        const input = host.querySelector('[data-sl-lb-token]');
        if (input) {
          input.value = value;
          input.focus?.();
        }
      }
    }

    function showTokenForm(open) {
      ui.lbReplacing = open;
      ui.lbError = '';
      ui.lbServer = '';
      paint();
      host.querySelector(open ? '[data-sl-lb-token]' : '[data-sl-lb-replace]')?.focus?.();
    }

    async function unlinkListenBrainz() {
      ui.busy = true;
      ui.lbError = '';
      ui.lbReplacing = false;
      paint();
      try {
        const env = await client.post('unlinkListenBrainz', {});
        toast(env.scrobbleLink?.message || WORDS.notLinked, 'info');
      } catch (err) {
        toast(errorWords(err), 'error');
      }
      ui.busy = false;
      await load();
    }

    host.addEventListener('click', ev => {
      const target = ev.target;
      if (!target?.closest) return;
      if (target.closest('[data-sl-lastfm-link]')) {
        startLastFm();
      } else if (target.closest('[data-sl-lastfm-unlink]')) {
        unlinkLastFm();
      } else if (target.closest('[data-sl-lastfm-cancel]')) {
        stopWaiting();
        try { tab?.close?.(); } catch {}
        tab = null;
        paint();
      } else if (target.closest('[data-sl-lb-unlink]')) {
        unlinkListenBrainz();
      } else if (target.closest('[data-sl-lb-replace]')) {
        showTokenForm(true);
      } else if (target.closest('[data-sl-lb-keep]')) {
        showTokenForm(false);
      } else if (target.closest('[data-sl-retry]')) {
        ui.state = 'loading';
        paint();
        load({ verify: true });
      }
    });
    host.addEventListener('change', ev => {
      const pick = ev.target?.closest?.('[data-sl-lb-server]');
      if (!pick) return;
      ui.lbServer = pick.value;
      ui.lbError = '';
      paint();
      host.querySelector('[data-sl-lb-server]')?.focus?.();
    });
    host.addEventListener('submit', ev => {
      const form = ev.target?.closest?.('[data-sl-lb-form]');
      if (!form) return;
      ev.preventDefault();
      const input = form.querySelector('[data-sl-lb-token]');
      linkListenBrainz(input ? input.value : '');
    });

    const ready = load({ verify: true });
    return {
      ready,
      reload: () => load({ verify: true }),
      destroy: stopWaiting,
      state: () => ({ ui: { ...ui }, links }),
    };
  }

  root.OctoScrobbleLinks = Object.freeze({
    CODES,
    WORDS,
    callbackBase,
    lastFmView,
    listenBrainzView,
    contentHtml,
    render,
    mount,
  });
})(typeof window !== 'undefined' ? window : globalThis);
