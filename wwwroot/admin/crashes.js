// The Crashes page: the list of crash groups, one crash's detail, and the "Report on GitHub" link flow.
// Nothing here talks to GitHub with a credential. The only requests to GitHub are anonymous reads
// of public issue data, and the person's own click opens the new-issue page.
(function (root) {
  'use strict';

  const API = '/api/admin/crash-reports';
  const HEX = /^[0-9a-f]{16}$/;
  const ISSUE_URL = /^https:\/\/github\.com\/winters27\/octo(-player)?\/issues\/(new\?.*|\d+)$/;
  const ISSUE_PAGE = /^https:\/\/github\.com\/winters27\/octo(-player)?\/issues\/\d+$/;
  const FILE_NAME = /^octo-crash-[0-9a-f]{16}-\d{4}-\d{2}-\d{2}\.txt$/;
  const WAIT_MS = 4000;
  const CLOSED_AS = ['duplicate', 'not_planned'];
  const JSON_HEADERS = { 'Content-Type': 'application/json' };

  const EMPTY_WORDS = 'No crashes yet. When an Octo app closes unexpectedly, the details arrive here on its next start.';
  const NEW_COPIED = 'The crash details are on your clipboard. Paste them where the issue says. Copy them again with Copy details.';
  const COPY_FAILED_TEXT = 'Copying did not work. Use Download .txt and attach the file.';
  const COPY_FAILED_NO_TEXT = 'Copying did not work. Copy the message and the top of the stack from this page.';
  // What each request says when it fails and the server gave no words a person can use.
  const LIST_FAILED = 'Octo could not load the crashes. Try Refresh.';
  const DETAIL_FAILED = 'Octo could not load this crash. Go back to the list and open it again.';
  const LINK_FAILED = 'Octo could not save the link. Try again.';
  const UNLINK_FAILED = 'Octo could not forget the link. Try again.';

  // ---- text helpers ----------------------------------------------------------------------------

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function breaks(value) {
    return String(value ?? '').replace(/\r\n?/g, '\n');
  }

  function oneLine(value) {
    return String(value ?? '').replace(/\s+/g, ' ').trim();
  }

  function cell(value) {
    return oneLine(String(value ?? '').replace(/`/g, ''));
  }

  // Percent-encoding over UTF-8 that leaves only A-Z a-z 0-9 - . _ ~ alone, like the server's.
  function encode(text) {
    const whole = String(text ?? '');
    const well = typeof whole.toWellFormed === 'function' ? whole.toWellFormed() : whole;
    return encodeURIComponent(well).replace(/[!'()*]/g, c => '%' + c.charCodeAt(0).toString(16).toUpperCase());
  }

  function looksLikeLine(number) {
    return `This looks like #${number} again.\n\n`;
  }

  // The new-issue address with the looks-like line in front of the body. A failed copy starts from
  // the address whose body tells the person to copy the details from this page.
  function looksLikeUrl(draft, number, copyFailed) {
    const base = copyFailed ? draft.urlNoCopy : draft.url;
    if (typeof base !== 'string' || typeof draft.urlPrefix !== 'string' || !base.startsWith(draft.urlPrefix)) return base;
    return draft.urlPrefix + encode(looksLikeLine(number)) + base.slice(draft.urlPrefix.length);
  }

  function appWords(platform, os) {
    switch (platform) {
      case 'android': return 'Android';
      case 'iphone': return 'iPhone';
      case 'server': return 'Server';
      case 'desktop':
        if (os === 'windows') return 'Desktop (Windows)';
        if (os === 'linux') return 'Desktop (Linux)';
        if (os === 'mac') return 'Desktop (Mac)';
        return 'Desktop';
      default: return String(platform ?? '');
    }
  }

  function dateOf(ms) {
    return new Date(ms).toISOString().slice(0, 10);
  }

  function seenWords(group) {
    const last = dateOf(group.lastSeen);
    if (group.count === 1) return `once, ${last}`;
    const first = dateOf(group.firstSeen);
    return first === last ? `${group.count} times, ${last}` : `${group.count} times, ${first} to ${last}`;
  }

  // The facts table, with the words the copied details use.
  function summaryRows(group) {
    const newest = (group.reports && group.reports[0]) || {};
    const version = cell(newest.appVersion) || 'unknown';
    const build = cell(newest.build);
    const versions = (group.versions || []).map(cell).filter(Boolean);
    return [
      ['App', `${appWords(group.platform, group.os)} ${version}${build ? ` (${build})` : ''}`],
      ['Device', cell(newest.system)],
      ['Kind', cell(group.kind)],
      ['Seen', seenWords(group)],
      ['Versions', versions.length ? versions.join(', ') : 'unknown'],
      ['Signature', String(group.signature ?? '')],
    ];
  }

  function relWhen(ms, now) {
    const diff = Math.max(0, now - ms);
    const minutes = Math.floor(diff / 60000);
    if (minutes < 1) return 'just now';
    if (minutes < 60) return `${minutes} min ago`;
    const hours = Math.floor(minutes / 60);
    if (hours < 24) return `${hours} h ago`;
    const days = Math.floor(hours / 24);
    return days === 1 ? 'yesterday' : `${days} days ago`;
  }

  function isSig(value) {
    return typeof value === 'string' && HEX.test(value);
  }

  // A GitHub address is only ever put in a link or opened when it is one of this project's issue
  // addresses (and, when a repository is named, one of that repository's).
  function safeLink(url, fallback, repo) {
    const fits = candidate => typeof candidate === 'string'
      && ISSUE_URL.test(candidate)
      && (!repo || candidate.startsWith(`https://github.com/${repo}/issues/`));
    if (fits(url)) return url;
    return fits(fallback) ? fallback : '';
  }

  function fileNameFrom(header, sig, receivedAt) {
    const found = /filename="([^"]*)"/.exec(String(header ?? ''));
    if (found && FILE_NAME.test(found[1])) return found[1];
    return `octo-crash-${sig}-${dateOf(receivedAt)}.txt`;
  }

  // ---- drawing ---------------------------------------------------------------------------------

  function ic(name, extra) {
    return `<svg class="icon${extra ? ` ${extra}` : ''}" aria-hidden="true"><use href="#${name}"/></svg>`;
  }

  function stateHtml(kind, words) {
    const glyph = { loading: 'i-circle-notch', empty: 'i-circle-dashed', error: 'i-warning-circle' }[kind] || 'i-info';
    return `<div class="state state-${esc(kind)}"${kind === 'error' ? ' role="alert"' : ''}>${ic(glyph)}<span>${esc(words)}</span></div>`;
  }

  function renderList(data, now) {
    const groups = Array.isArray(data.groups) ? data.groups : [];
    if (!groups.length) return stateHtml('empty', EMPTY_WORDS);
    const rows = groups.map(group => {
      const versions = (group.versions || []).map(cell).filter(Boolean);
      const parts = [
        appWords(group.platform, group.os),
        group.count === 1 ? 'Seen once' : `Seen ${group.count} times`,
        relWhen(group.lastSeen, now),
      ];
      if (versions.length) parts.push(versions[0]);
      const tags = (group.new ? '<span class="cr-chip">New</span>' : '')
        + (group.issue && ISSUE_PAGE.test(group.issue.url || '') ? `<span class="cr-pill">#${esc(group.issue.number)}</span>` : '');
      return `<button type="button" class="cr-row" data-cr="open" data-sig="${esc(group.signature)}">`
        + `<span class="cr-ic">${ic('i-warning')}</span>`
        + `<span class="cr-main"><span class="cr-title">${esc(oneLine(group.title))}</span>`
        + `<span class="cr-meta">${esc(parts.join(' · '))}</span></span>`
        + `<span class="cr-tags">${tags}</span></button>`;
    }).join('');
    const limits = data.limits;
    const foot = limits && limits.maxGroups && limits.maxAgeDays
      ? `<p class="cr-foot">Octo keeps the newest ${esc(limits.maxGroups)} crashes and removes reports older than ${esc(limits.maxAgeDays)} days.</p>`
      : '';
    return `<div class="set-card cr-list">${rows}</div>${foot}`;
  }

  function issueHtml(group) {
    const issue = group.issue;
    if (issue && ISSUE_PAGE.test(issue.url || '')) {
      return `<div class="cr-link-row"><a href="${esc(issue.url)}" target="_blank" rel="noopener noreferrer">#${esc(issue.number)} on GitHub</a>`
        + '<button type="button" class="btn btn-ghost btn-sm" data-cr="unlink">Forget</button></div>';
    }
    return '<details class="cr-more"><summary>' + ic('i-caret-right') + '<span>Already on GitHub? Paste the issue’s link</span></summary>'
      + '<div class="cr-link-row"><input type="text" class="set-input" id="cr-link" autocomplete="off" spellcheck="false" '
      + 'aria-label="Issue link" placeholder="https://github.com/winters27/octo-player/issues/12 or 12" />'
      + '<button type="button" class="btn btn-sm" data-cr="save">Save link</button></div></details>';
  }

  function section(title, inner, attrs) {
    return `<div class="set-section"${attrs || ''}><div class="set-head"><h3 class="set-title">${esc(title)}</h3></div>${inner}</div>`;
  }

  const SERVER_TEXT_NOTICE = 'Song, artist, album or playlist names in these lines can stay.';

  function renderDetail(detail, now) {
    const group = detail.group;
    const facts = summaryRows(group).map(([k, v]) =>
      `<div class="cr-fact"><span class="cr-k">${esc(k)}</span><span class="cr-v">${esc(v || 'unknown')}</span></div>`).join('');
    const hasText = detail.text != null;
    const parts = [];
    parts.push(
      '<header class="page-header cr-detail-head">'
      + `<button type="button" class="btn btn-ghost btn-icon" data-cr="back" aria-label="Back to crashes" title="Back to crashes">${ic('i-caret-right', 'cr-flip')}</button>`
      + `<div><h1 class="cr-h1">${esc(oneLine(group.title))}</h1>`
      + `<p>${esc(appWords(group.platform, group.os))} · ${esc(seenWords(group))} · last ${esc(relWhen(group.lastSeen, now))}</p></div>`
      + '</header>');
    parts.push(
      '<div class="cr-bar" id="cr-bar">'
      + '<button type="button" class="btn btn-primary" data-cr="report">Report on GitHub</button>'
      + '<button type="button" class="btn" data-cr="copy">Copy details</button>'
      + (hasText ? '<button type="button" class="btn" data-cr="download">Download .txt</button>' : '')
      + '<button type="button" class="btn btn-ghost cr-remove" data-cr="remove">Remove</button>'
      + '</div>');
    parts.push(section('Summary', `<div class="set-card cr-facts">${facts}</div>`));
    parts.push(section('On GitHub', `<div class="set-card cr-issue" data-cr-issue>${issueHtml(group)}</div>`));
    if (group.message != null && group.message !== '') {
      const notice = group.platform === 'server' && !(hasText && detail.text.includes(SERVER_TEXT_NOTICE))
        ? `<p class="cr-none">${esc(SERVER_TEXT_NOTICE)}</p>`
        : '';
      parts.push(section('Message', `<div class="set-card"><pre class="cr-pre">${esc(breaks(group.message))}</pre>${notice}</div>`));
    }
    const top = (group.top || []).map(breaks).join('\n');
    if (top) parts.push(section('Top of the stack', `<div class="set-card"><pre class="cr-pre">${esc(top)}</pre></div>`));
    parts.push(section('Full log', hasText
      ? `<div class="set-card"><pre class="cr-pre cr-log">${esc(breaks(detail.text))}</pre></div>`
      : '<div class="set-card"><p class="cr-none">The full log was not kept.</p></div>'));
    return parts.join('');
  }

  function placeholderPage(message, href, label) {
    return '<!doctype html><meta charset="utf-8"><title>Octo crash report</title>'
      + '<body style="font:16px/1.5 system-ui,sans-serif;margin:2rem;max-width:36rem">'
      + `<p>${esc(message)}</p><p><a id="go" href="${esc(href)}" rel="noreferrer">${esc(label)}</a></p></body>`;
  }

  // ---- clipboard and tabs ----------------------------------------------------------------------

  function copyThroughField(env, text) {
    const doc = env.document;
    if (!doc || !doc.body || typeof doc.execCommand !== 'function') return false;
    const field = doc.createElement('textarea');
    field.value = text;
    field.readOnly = true;
    field.tabIndex = -1;
    field.setAttribute('aria-hidden', 'true');
    Object.assign(field.style, { position: 'fixed', top: '0', left: '0', width: '1px', height: '1px', opacity: '0', fontSize: '16px' });
    const before = doc.activeElement;
    doc.body.appendChild(field);
    let ok = false;
    try {
      field.focus();
      field.select();
      field.setSelectionRange(0, text.length);
      ok = doc.execCommand('copy') === true;
    } catch {
      ok = false;
    }
    doc.body.removeChild(field);
    if (before && typeof before.focus === 'function') before.focus();
    return ok;
  }

  // Starts at once so it runs inside the click that asked. Resolves true or false, never rejects.
  function copyText(env, text) {
    const clipboard = env.navigator && env.navigator.clipboard;
    if (env.isSecure && clipboard && typeof clipboard.writeText === 'function') {
      try {
        return Promise.resolve(clipboard.writeText(text)).then(() => true, () => copyThroughField(env, text));
      } catch {
        return Promise.resolve(copyThroughField(env, text));
      }
    }
    return Promise.resolve(copyThroughField(env, text));
  }

  // A copy or a lookup that has not settled by the deadline counts as failed.
  function within(env, work, fallback) {
    let id = null;
    const late = new Promise(resolve => { id = env.setTimeout(() => resolve(fallback), WAIT_MS); });
    return Promise.race([Promise.resolve(work).catch(() => fallback), late]).then(
      value => { env.clearTimeout(id); return value; },
    );
  }

  function usable(tab) {
    return !!tab && !tab.closed;
  }

  function paint(tab, html) {
    try {
      const doc = tab.document;
      doc.open();
      doc.write(html);
      doc.close();
      return true;
    } catch {
      return false;
    }
  }

  function openPlaceholder(env, gate, draft) {
    let tab = null;
    try { tab = env.open('about:blank', '_blank'); } catch { tab = null; }
    if (!tab) return null;
    try { tab.opener = null; } catch { /* already detached */ }
    const first = safeLink(draft.url, '', draft.repo);
    const shown = paint(tab, placeholderPage(
      'Looking for this crash on GitHub. If nothing happens, use the link below.', first, 'Open the new issue'));
    if (!shown) return tab;
    try {
      const link = tab.document.getElementById('go');
      if (link) link.addEventListener('click', () => { gate.cancelled = true; });
    } catch { /* the page cannot be reached */ }
    return tab;
  }

  // ---- finding the crash on GitHub -------------------------------------------------------------

  function issueNumber(url) {
    const found = /\/issues\/(\d+)$/.exec(String(url ?? ''));
    return found ? Number(found[1]) : 0;
  }

  async function findIssue(env, detail) {
    const group = detail.group;
    const repo = detail.draft.repo;
    const base = `https://github.com/${repo}/issues/`;
    const sig = group.signature;
    const read = path => env.github(`https://api.github.com${path}`);
    let gone = 0;
    let storedInfo = null;
    const found = (kind, extra) => ({ kind, gone, ...extra });

    async function link(url) {
      try {
        const r = await env.api(`${API}/${sig}/issue`, { method: 'PUT', headers: JSON_HEADERS, body: JSON.stringify({ link: url }) });
        if (r.ok) {
          const body = await r.json().catch(() => null);
          if (body && body.issue) group.issue = body.issue;
        }
      } catch { /* the link is a convenience */ }
    }

    async function forget() {
      try {
        const r = await env.api(`${API}/${sig}/issue`, { method: 'DELETE' });
        if (r.ok) group.issue = null;
      } catch { /* the link is a convenience */ }
    }

    const stored = group.issue;
    if (stored && typeof stored.url === 'string' && ISSUE_PAGE.test(stored.url) && stored.url.startsWith(base)) {
      let r = null;
      try {
        r = await read(`/repos/${repo}/issues/${stored.number}`);
      } catch {
        return found('existing', { number: stored.number, url: stored.url, closed: false });
      }
      if (r.status === 404 || r.status === 410) {
        await forget();
        gone = stored.number;
      } else if (!r.ok) {
        return found('existing', { number: stored.number, url: stored.url, closed: false });
      } else {
        const info = await r.json().catch(() => null);
        if (!info) return found('existing', { number: stored.number, url: stored.url, closed: false });
        const page = typeof info.html_url === 'string' && ISSUE_PAGE.test(info.html_url) && info.html_url.startsWith(base);
        if (info.pull_request || !page) {
          await forget();
        } else {
          const number = issueNumber(info.html_url);
          if (r.redirected || info.html_url !== stored.url) await link(info.html_url);
          if (info.state === 'open') return found('existing', { number, url: info.html_url, closed: false });
          storedInfo = { number, url: info.html_url, reason: info.state_reason || '' };
        }
      }
    }

    let items = [];
    try {
      const r = await read(`/search/issues?q=${sig}+repo:${repo}+is:issue`);
      if (r.ok) {
        const data = await r.json().catch(() => null);
        if (data && Array.isArray(data.items)) items = data.items;
      }
    } catch { /* a search that failed is a crash that was not found */ }
    const matches = items.filter(item => item && !item.pull_request && Number.isInteger(item.number)
      && typeof item.html_url === 'string' && item.html_url.startsWith(base) && ISSUE_PAGE.test(item.html_url));

    const open = matches.filter(item => item.state === 'open').sort((a, b) => a.number - b.number)[0];
    if (open) {
      await link(open.html_url);
      return found('existing', { number: open.number, url: open.html_url, closed: false });
    }

    const closed = matches.filter(item => item.state === 'closed').sort((a, b) => b.number - a.number);
    if (storedInfo && CLOSED_AS.includes(storedInfo.reason)) {
      return found('existing', { number: storedInfo.number, url: storedInfo.url, closed: true });
    }
    const dupe = closed.find(item => CLOSED_AS.includes(item.state_reason));
    if (dupe) {
      await link(dupe.html_url);
      return found('existing', { number: dupe.number, url: dupe.html_url, closed: true });
    }
    if (storedInfo) return found('looks', { number: storedInfo.number });
    if (closed.length) return found('looks', { number: closed[0].number });
    return found('new', {});
  }

  // ---- the server log --------------------------------------------------------------------------

  const LOG_API = '/api/admin/logs?lines=500';
  const LOG_ISSUE_API = '/api/admin/logs/for-issue';
  const LOG_EMPTY_WORDS = 'The log has no lines yet.';
  const LOG_PAUSED_WORDS = 'Octo is not writing a log file right now.';
  const LOG_FAILED = 'Octo could not load the log. Try Refresh.';
  // One line under the bar per mode, saying what the text on screen is for.
  const LOG_CAPTIONS = {
    everything: "Not cleaned: holds this server's names and folders. Use Warnings and errors for an issue.",
    issue: "Ready to paste into an issue: only warnings and errors, with this server's names and folders taken out.",
  };
  const LOG_COPIED = 'Copied.';
  const LOG_COPY_BLOCKED = 'Your browser blocked copying. Use Download instead.';

  // Warnings and errors keeps the name it always had; Everything says so in its own.
  function logFileName(ms, mode = 'issue') {
    return mode === 'everything' ? `octo-server-log-everything-${dateOf(ms)}.txt` : `octo-server-log-${dateOf(ms)}.txt`;
  }

  // The Server log tab: Everything (the last lines) or Warnings and errors (only those, with this
  // server's names and folders taken out), with the controls in `bar` and the text in the page's
  // container. Copy and Download take the text on screen, in either mode.
  function serverLogView(env, bar) {
    const st = { mode: 'everything', token: 0, text: '', holder: null, shown: false };

    function drawBar() {
      bar.hidden = !st.shown;
      const seg = (id, label) => {
        const on = st.mode === id;
        return `<button type="button" class="btn cr-log-seg${on ? ' on' : ''}" aria-pressed="${on}" data-cr-log="${id}">`
          + `${ic('i-check')}<span>${esc(label)}</span></button>`;
      };
      const ready = st.text ? '' : ' hidden';
      const actions = '<span class="cr-log-actions">'
        + `<button type="button" class="btn cr-log-copy" data-cr-log="copy"${ready}>Copy</button>`
        + `<button type="button" class="btn cr-log-download" data-cr-log="download"${ready}>Download</button>`
        + '</span>';
      bar.innerHTML = `<span class="cr-log-segs">${seg('everything', 'Everything') + seg('issue', 'Warnings and errors')}</span>${actions}`;
    }

    // The newest lines are at the end, so the log opens there.
    function toNewest(holder) {
      const pre = typeof holder.querySelector === 'function' ? holder.querySelector('.cr-log') : null;
      if (pre) pre.scrollTop = pre.scrollHeight;
    }

    async function load() {
      const holder = st.holder;
      if (!holder) return;
      const token = ++st.token;
      st.text = '';
      holder.innerHTML = stateHtml('loading', 'Loading the log');
      drawBar();
      const issue = st.mode === 'issue';
      let data = null;
      try {
        const r = await env.api(issue ? LOG_ISSUE_API : LOG_API);
        if (token !== st.token) return;
        if (!r.ok) throw await env.failure(r, LOG_FAILED);
        data = await r.json().catch(() => ({}));
        if (token !== st.token) return;
      } catch (error) {
        if (token !== st.token) return;
        holder.innerHTML = stateHtml('error', env.failureWords(error, LOG_FAILED));
        return;
      }
      const caption = `<p class="cr-log-caption">${esc(LOG_CAPTIONS[st.mode])}</p>`;
      if (issue) {
        const text = typeof data.text === 'string' ? data.text : '';
        st.text = data.hasLines === true ? text : '';
        holder.innerHTML = `${caption}<div class="set-card"><pre class="cr-pre cr-log">${esc(text)}</pre></div>`;
      } else {
        const lines = Array.isArray(data.lines) ? data.lines.filter(line => typeof line === 'string') : [];
        st.text = lines.join('\n');
        holder.innerHTML = lines.length
          ? `${caption}<div class="set-card"><pre class="cr-pre cr-log">${esc(st.text)}</pre></div>`
          : stateHtml('empty', data.available === false || data.paused === true ? LOG_PAUSED_WORDS : LOG_EMPTY_WORDS);
      }
      toNewest(holder);
      drawBar();
    }

    function setMode(mode) {
      if ((mode !== 'everything' && mode !== 'issue') || mode === st.mode) return;
      st.mode = mode;
      load();
    }

    function download() {
      if (!st.text) return;
      env.saveBlob(new Blob([st.text], { type: 'text/plain;charset=utf-8' }), logFileName(env.now(), st.mode));
    }

    // Starts inside the click that asked, so the browser lets it write the clipboard.
    async function copy() {
      if (!st.text) return;
      const copied = await within(env, copyText(env, st.text), false);
      env.toast(copied ? LOG_COPIED : LOG_COPY_BLOCKED, copied ? 'ok' : 'error');
    }

    if (typeof bar.addEventListener === 'function') {
      bar.addEventListener('click', event => {
        const target = event.target && typeof event.target.closest === 'function' ? event.target.closest('[data-cr-log]') : null;
        if (!target) return;
        const action = target.getAttribute('data-cr-log');
        if (action === 'download') download();
        else if (action === 'copy') copy();
        else setMode(action);
      });
    }

    return {
      id: 'server',
      label: 'Server log',
      show(holder) {
        st.holder = holder;
        st.shown = true;
        st.mode = 'everything';
        load();
      },
      hide() {
        st.shown = false;
        st.token++;
        st.holder = null;
        bar.hidden = true;
      },
      reload() { load(); },
      setMode,
      download,
      copy,
      state: () => ({ mode: st.mode, text: st.text }),
    };
  }

  // ---- the page --------------------------------------------------------------------------------

  function mount(container, env) {
    const st = { token: 0, active: false, mode: null, sig: null, view: 'crashes', detail: null, reporting: false, list: null };
    const views = [{ id: 'crashes', label: 'Crashes' }];
    const bar = () => container.querySelector('#cr-bar');
    const say = (words, kind) => env.note(bar(), words, kind);

    function drawViews() {
      const bars = env.viewsBar;
      if (!bars) return;
      bars.hidden = views.length < 2;
      bars.innerHTML = views.map(view => {
        const on = view.id === st.view;
        return `<button type="button" role="tab" class="btn${on ? ' on' : ''}" aria-selected="${on}" data-cr-view="${esc(view.id)}">`
          + `${ic('i-check')}<span>${esc(view.label)}</span></button>`;
      }).join('');
    }

    function leaveOther() {
      const view = views.find(v => v.id === st.view);
      if (view && view.id !== 'crashes' && typeof view.hide === 'function') view.hide();
    }

    async function loadList() {
      const token = ++st.token;
      st.mode = 'list';
      st.sig = null;
      st.detail = null;
      env.header.hidden = false;
      drawViews();
      container.innerHTML = stateHtml('loading', 'Loading crashes');
      let data = null;
      try {
        const r = await env.api(API);
        if (token !== st.token) return;
        if (!r.ok) throw await env.failure(r, LIST_FAILED);
        data = await r.json().catch(() => ({}));
        if (token !== st.token) return;
      } catch (error) {
        if (token !== st.token) return;
        container.innerHTML = stateHtml('error', env.failureWords(error, LIST_FAILED));
        return;
      }
      st.list = data;
      container.innerHTML = renderList(data, env.now());
      if ((data.new | 0) > 0) {
        try {
          const r = await env.api(`${API}/viewed`, { method: 'POST', headers: JSON_HEADERS, body: JSON.stringify({ upTo: data.serverTime }) });
          if (token === st.token && r.ok) env.setBadge(0);
        } catch { /* the badge stays until the next visit */ }
      }
    }

    async function loadDetail(sig) {
      const token = ++st.token;
      st.mode = 'detail';
      st.sig = sig;
      st.detail = null;
      env.header.hidden = true;
      // A crash's page starts with Back and its title, so the views row waits for the list.
      if (env.viewsBar) env.viewsBar.hidden = true;
      container.innerHTML = stateHtml('loading', 'Loading this crash');
      const failed = words => `<div class="cr-bar"><button type="button" class="btn btn-ghost" data-cr="back">Back to crashes</button></div>${stateHtml('error', words)}`;
      try {
        const r = await env.api(`${API}/${sig}`);
        if (token !== st.token) return;
        if (r.status === 404) {
          env.toast('That crash is not here anymore.', 'error');
          env.history.replaceState(null, '', '#crashes');
          loadList();
          return;
        }
        if (!r.ok) throw await env.failure(r, DETAIL_FAILED);
        const data = await r.json().catch(() => ({}));
        if (token !== st.token) return;
        st.detail = data;
        container.innerHTML = renderDetail(data, env.now());
      } catch (error) {
        if (token !== st.token) return;
        container.innerHTML = failed(env.failureWords(error, DETAIL_FAILED));
      }
    }

    function go(spot) {
      if (isSig(spot)) {
        if (st.mode === 'detail' && st.sig === spot && st.detail) return;
        loadDetail(spot);
        return;
      }
      if (spot) env.history.replaceState(null, '', '#crashes');
      if (st.mode === 'list' && !spot) return;
      loadList();
    }

    function refreshIssue() {
      const holder = container.querySelector('[data-cr-issue]');
      if (holder && st.detail) holder.innerHTML = issueHtml(st.detail.group);
    }

    async function copyDetails() {
      const d = st.detail;
      if (!d) return;
      const ok = await within(env, copyText(env, d.draft.clipboard), false);
      if (ok) say('Copied. Paste the details where the issue asks for them.', 'ok');
      else say(d.text != null ? COPY_FAILED_TEXT : COPY_FAILED_NO_TEXT, 'error');
    }

    async function askLink(href, label, message) {
      await env.askDialog({
        title: 'Report on GitHub',
        message,
        confirm: 'Open GitHub',
        cancel: 'Close',
        link: { href, label },
      });
    }

    async function report() {
      const d = st.detail;
      if (!d || st.reporting) return;
      st.reporting = true;
      try {
        const draft = d.draft;
        const gate = { cancelled: false };
        const copying = copyText(env, draft.clipboard);
        const tab = openPlaceholder(env, gate, draft);
        env.api(`${API}/${d.group.signature}/opened`, { method: 'POST' }).catch(() => {});
        say('Opening GitHub', 'busy');

        const [copied, found] = await Promise.all([
          within(env, copying, false),
          within(env, findIssue(env, d), { kind: 'new', gone: 0 }),
        ]);
        refreshIssue();

        const copyFailedWords = d.text != null ? COPY_FAILED_TEXT : COPY_FAILED_NO_TEXT;
        if (found.kind === 'existing') {
          const n = found.number;
          let words = `This crash is already on GitHub as #${n}.${found.closed ? ' It is closed.' : ''} `
            + (copied
              ? `The crash details are on your clipboard. Open #${n} and paste them as a comment.`
              : `Copying did not work. ${d.text != null ? 'Use Download .txt and attach the file as a comment.' : 'Copy the message and the top of the stack from this page into a comment.'}`);
          if (found.gone) words += ` The linked issue #${found.gone} is gone.`;
          const href = safeLink(found.url, '', draft.repo);
          const shown = !!href && usable(tab) && paint(tab, placeholderPage(words, href, `Open #${n} on GitHub`));
          say(words, copied ? 'info' : 'error');
          if (!shown && href) await askLink(href, `Open #${n} on GitHub`, `Your browser did not open a new tab. ${words}`);
          return;
        }

        const target = found.kind === 'looks'
          ? looksLikeUrl(draft, found.number, !copied)
          : (copied ? draft.url : draft.urlNoCopy);
        const href = safeLink(target, draft.url, draft.repo);
        const words = (copied ? NEW_COPIED : copyFailedWords) + (found.gone ? ` The linked issue #${found.gone} is gone.` : '');
        say(words, copied ? 'ok' : 'error');
        if (!href) return;
        if (gate.cancelled) return;
        if (usable(tab)) {
          try { tab.location = href; return; } catch { /* fall through to the dialog */ }
        }
        await askLink(href, 'Open GitHub', `Your browser did not open a new tab. ${words}`);
      } finally {
        st.reporting = false;
      }
    }

    async function download() {
      const d = st.detail;
      if (!d || d.text == null) return;
      const row = (d.group.reports || []).find(item => item.text);
      if (!row) return;
      const sig = d.group.signature;
      try {
        const r = await env.api(`${API}/${sig}/reports/${encodeURIComponent(row.id)}`);
        if (!r.ok) { say('That report has no saved text.', 'error'); return; }
        const blob = await r.blob();
        env.saveBlob(blob, fileNameFrom(r.headers.get('Content-Disposition'), sig, row.receivedAt));
      } catch {
        say('Octo did not answer. Try again.', 'error');
      }
    }

    function back() {
      if (env.history.state && env.history.state.crashes === true) { env.history.back(); return; }
      env.history.replaceState(null, '', '#crashes');
      loadList();
    }

    async function remove() {
      const d = st.detail;
      if (!d) return;
      const yes = await env.askConfirm('Remove this crash?',
        'Octo forgets this crash and its saved logs. If it happens again, it shows up here as new.', 'Remove', true);
      if (!yes) return;
      try {
        const r = await env.api(`${API}/${d.group.signature}`, { method: 'DELETE' });
        if (!r.ok) { say('Octo could not remove it. Try again.', 'error'); return; }
      } catch {
        say('Octo did not answer. Try again.', 'error');
        return;
      }
      env.toast('Crash removed.', 'ok');
      back();
    }

    async function saveLink() {
      const d = st.detail;
      const field = container.querySelector('#cr-link');
      if (!d || !field) return;
      const link = String(field.value || '').trim();
      const row = container.querySelector('.cr-link-row');
      if (!link) { env.note(row, 'Paste the issue’s address or its number first.', 'error'); return; }
      try {
        const r = await env.api(`${API}/${d.group.signature}/issue`, { method: 'PUT', headers: JSON_HEADERS, body: JSON.stringify({ link }) });
        if (!r.ok) throw await env.failure(r, LINK_FAILED);
        const body = await r.json().catch(() => ({}));
        d.group.issue = body.issue;
        refreshIssue();
      } catch (error) {
        env.note(row, env.failureWords(error, LINK_FAILED), 'error');
      }
    }

    async function unlink() {
      const d = st.detail;
      if (!d) return;
      const row = container.querySelector('.cr-link-row');
      try {
        const r = await env.api(`${API}/${d.group.signature}/issue`, { method: 'DELETE' });
        if (!r.ok) throw await env.failure(r, UNLINK_FAILED);
        d.group.issue = null;
        refreshIssue();
      } catch (error) {
        env.note(row, env.failureWords(error, UNLINK_FAILED), 'error');
      }
    }

    function open(sig) {
      if (!isSig(sig)) return;
      env.history.pushState({ crashes: true }, '', `#crashes/${sig}`);
      loadDetail(sig);
    }

    function selectView(id) {
      if (!views.some(v => v.id === id) || id === st.view) return;
      leaveOther();
      st.view = id;
      drawViews();
      if (id === 'crashes') { st.mode = null; go(''); return; }
      st.token++;
      st.mode = null;
      const view = views.find(v => v.id === id);
      env.header.hidden = false;
      container.innerHTML = '';
      if (typeof view.show === 'function') view.show(container, { barEnd: env.barEnd || null });
    }

    function registerView(view) {
      if (!view || !view.id || views.some(v => v.id === view.id)) return;
      views.push(view);
      drawViews();
    }

    container.addEventListener('click', event => {
      const target = event.target && typeof event.target.closest === 'function' ? event.target.closest('[data-cr]') : null;
      if (!target) return;
      const action = target.getAttribute('data-cr');
      if (action === 'open') open(target.getAttribute('data-sig'));
      else if (action === 'back') back();
      else if (action === 'report') report();
      else if (action === 'copy') copyDetails();
      else if (action === 'download') download();
      else if (action === 'remove') remove();
      else if (action === 'save') saveLink();
      else if (action === 'unlink') unlink();
    });
    if (env.viewsBar && typeof env.viewsBar.addEventListener === 'function') {
      env.viewsBar.addEventListener('click', event => {
        const target = event.target && typeof event.target.closest === 'function' ? event.target.closest('[data-cr-view]') : null;
        if (target) selectView(target.getAttribute('data-cr-view'));
      });
    }

    drawViews();

    const logBar = env.document && typeof env.document.getElementById === 'function'
      ? env.document.getElementById('crashes-log-bar')
      : null;
    if (logBar) registerView(serverLogView(env, logBar));

    return {
      show(spot) {
        st.active = true;
        if (spot && isSig(spot)) {
          if (st.view !== 'crashes') {
            st.view = 'crashes';
            drawViews();
          }
          st.mode = null;
          go(spot);
          return;
        }
        if (st.view !== 'crashes') {
          const view = views.find(v => v.id === st.view);
          if (view) {
            env.header.hidden = false;
            container.innerHTML = '';
            if (typeof view.show === 'function') view.show(container, { barEnd: env.barEnd || null });
            return;
          }
        }
        st.mode = null;
        go(spot || '');
      },
      route(spot) {
        if (!st.active) return;
        if (st.view !== 'crashes') {
          if (!(spot && isSig(spot))) return;
          leaveOther();
          st.view = 'crashes';
          drawViews();
        }
        go(spot || '');
      },
      hide() {
        st.active = false;
        st.token++;
        st.mode = null;
        leaveOther();
      },
      reload() {
        if (st.view !== 'crashes') {
          const view = views.find(v => v.id === st.view);
          if (view && typeof view.reload === 'function') view.reload();
          return;
        }
        if (st.mode === 'detail' && st.sig) loadDetail(st.sig);
        else loadList();
      },
      open, back, report, copyDetails, download, remove, saveLink, unlink, registerView, selectView,
      state: () => ({ mode: st.mode, sig: st.sig, view: st.view, active: st.active, reporting: st.reporting }),
    };
  }

  root.OctoCrashes = {
    mount, esc, breaks, encode, looksLikeLine, looksLikeUrl, appWords, dateOf, seenWords, summaryRows, relWhen,
    isSig, safeLink, fileNameFrom, stateHtml, renderList, renderDetail, issueHtml, copyText, findIssue,
    placeholderPage, WAIT_MS, serverLogView, logFileName,
  };
})(typeof window !== 'undefined' ? window : globalThis);
