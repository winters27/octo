// Octo's own library on the Status page: one card drawn from GET /api/admin/own-library/status.
// The server decides every word and button; this file lays them out, runs the buttons, opens a
// line's report, and asks again every 2 s while the library is busy.
(function (root) {
  'use strict';

  const API = '/api/admin/own-library';
  const BUSY_MS = 2000;
  const TONES = ['ok', 'warn', 'bad', 'off', 'pending'];
  const KINDS = { primary: 'btn-primary', quiet: 'btn-ghost', danger: 'btn-ghost btn-danger' };
  const NO_ANSWER = 'Octo did not answer. Try again in a moment.';

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  const tone = value => (TONES.includes(value) ? value : 'pending');

  function progressHtml(progress) {
    if (!progress) return '';
    const known = Number.isFinite(progress.total) && progress.total > 0;
    const percent = known ? Math.min(100, Math.round((progress.done / progress.total) * 100)) : null;
    const bar = known
      ? `<div class="own-library-bar"><span style="width:${percent}%"></span></div>`
      : '<div class="own-library-bar is-open"><span></span></div>';
    const value = known ? ` aria-valuemin="0" aria-valuemax="100" aria-valuenow="${percent}"` : '';
    return `<div class="own-library-progress" role="progressbar"${value} aria-label="${esc(progress.words)}">`
      + `${bar}<div class="own-library-progress-words">${esc(progress.words)}</div></div>`;
  }

  function factsHtml(facts) {
    if (!facts?.length) return '';
    return '<dl class="own-library-facts">'
      + facts.map(f => `<div class="own-library-fact"><dt>${esc(f.label)}</dt><dd>${esc(f.value)}</dd></div>`).join('')
      + '</dl>';
  }

  function waitingDetailsHtml(waiting) {
    if (!waiting || !(waiting.total > 0)) return '';
    const rows = (waiting.targets || []).map(target => {
      const status = [
        target.count > 0 ? `${target.count} waiting` : '',
        target.closedFor || '',
      ].filter(Boolean).join(' · ');
      return `<li><span class="own-library-waiting-summary-k">${esc(target.label)}</span>`
        + `<span class="own-library-waiting-summary-v">${esc(status || 'Waiting')}</span>`
        + '</li>';
    });
    if ((waiting.origins || []).length) {
      const breakdown = waiting.origins.map(o => `${o.count} ${o.label}`).join(', ');
      rows.push(
        `<li><span class="own-library-waiting-summary-k">Queued work</span>`
        + `<span class="own-library-waiting-summary-v">${esc(breakdown)}</span></li>`
      );
    }
    return `<ul class="own-library-waiting-summary-list">${rows.join('')}</ul>`
      + '<p class="own-library-waiting-note">Octo retries automatically as soon as each folder answers.</p>';
  }

  function waitingHtml(waiting, waitingOpen = false) {
    if (!waiting || (!waiting.targets?.length && !waiting.origins?.length)) return '';
    const targets = (waiting.targets || []).map(target => {
      const count = target.count > 0
        ? `<span class="own-library-waiting-count">${esc(target.count)} waiting</span>`
        : '';
      const clock = target.closedFor
        ? `<span class="own-library-waiting-clock">${esc(target.closedFor)}</span>`
        : '';
      const line = target.line
        ? `<div class="own-library-waiting-line">${esc(target.line)}</div>`
        : '';
      return `<li class="own-library-waiting-target ${tone(target.state)}" data-target="${esc(target.id)}">`
        + '<div class="own-library-waiting-target-top">'
        + `<span class="own-library-waiting-name">${esc(target.label)}</span>`
        + `<span class="own-library-waiting-meta">${count}${clock}</span>`
        + '</div>'
        + line
        + '</li>';
    }).join('');
    const origins = (waiting.origins || []).length
      ? '<div class="own-library-waiting-origins">'
        + waiting.origins.map(o => `<span class="own-library-chip" data-origin="${esc(o.id)}"><span class="own-library-chip-n">${esc(o.count)}</span> ${esc(o.label)}</span>`).join('')
        + '</div>'
      : '';
    const toggle = waiting.total > 0
      ? ` <button type="button" class="link-button own-library-show" data-waiting-toggle="1" aria-expanded="${waitingOpen ? 'true' : 'false'}">${waitingOpen ? 'Hide waiting items' : 'Show waiting items'}</button>`
      : '';
    const details = waiting.total > 0
      ? `<div class="own-library-waiting-details"${waitingOpen ? '' : ' hidden'}>${waitingDetailsHtml(waiting)}</div>`
      : '';
    return '<section class="own-library-waiting" aria-label="Waiting work">'
      + `<div class="own-library-waiting-head"><span class="own-library-waiting-title">${esc(waiting.summary)}</span>${toggle}</div>`
      + (targets ? `<ul class="own-library-waiting-targets">${targets}</ul>` : '')
      + origins
      + details
      + '</section>';
  }

  function linesHtml(lines, openReport = null) {
    if (!lines?.length) return '';
    return '<ul class="own-library-lines">'
      + lines.map(line => {
        const expanded = openReport && openReport.kind === line.report ? 'true' : 'false';
        const link = line.report
          ? ` <button type="button" class="link-button own-library-show" data-report="${esc(line.report)}" aria-expanded="${expanded}">Show files</button>`
          : '';
        return `<li class="own-library-line ${tone(line.tone)}">${esc(line.text)}${link}</li>`;
      }).join('')
      + '</ul>';
  }

  function actionsHtml(actions, lastActionError = null) {
    const buttons = (actions || []).map((a, i) => `<button type="button" class="btn btn-sm ${KINDS[a.kind] || KINDS.quiet}" data-action-index="${i}">${esc(a.label)}</button>`).join('');
    const err = lastActionError?.message
      ? `<span class="inline-note error own-library-action-error" role="alert"><span>${esc(lastActionError.message)}</span> <button type="button" class="link-button own-library-dismiss-error" data-dismiss-error="1" aria-label="Dismiss error">Dismiss</button></span>`
      : '';
    if (!buttons && !err) return '';
    return `<div class="own-library-actions">${buttons}${err}</div>`;
  }

  function defaultFoot(status) {
    if (status.enabled) {
      return status.root ? `Your music folder, ${status.root}` : 'Your music folder';
    }
    const targets = status.card?.waiting?.targets || [];
    const hasMusic = targets.some(target => target.id === 'music');
    const hasPool = targets.some(target => target.id === 'pool');
    if (hasMusic && hasPool) return 'Music and members folders';
    if (hasMusic) return 'Music folder';
    if (hasPool) return 'Members folder';
    return 'Config folder';
  }

  function needsAttention(status) {
    const card = status?.card;
    if (!card || (!status.enabled && !card.showWhenOff)) return false;
    const t = tone(card.tone);
    return t === 'bad' || t === 'warn';
  }

  // The card's markup for one status answer; empty when the library is off and nothing is waiting.
  function render(status, viewState = {}) {
    const card = status?.card;
    if (!card || (!status.enabled && !card.showWhenOff)) return '';
    const t = tone(card.tone);
    const title = status.enabled ? "Octo's own library" : 'Waiting work';
    const foot = card.foot || defaultFoot(status);
    const openReport = viewState.openReport || null;
    const waitingOpen = Boolean(viewState.waitingOpen);
    const lastActionError = viewState.lastActionError || null;
    const reportAttrs = openReport ? ` data-kind="${esc(openReport.kind)}"` : ' hidden';
    return `<article class="status-card own-library-card ${t}" data-svc="own-library" aria-live="polite">`
      + '<div class="status-card-head">'
      + '<span class="status-card-mark"><svg class="icon" aria-hidden="true"><use href="#i-hard-drives"/></svg></span>'
      + `<span class="status-card-title">${esc(title)}</span>`
      + `<span class="status-dot ${t}"></span>`
      + '</div>'
      + '<div class="own-library-main">'
      + `<div class="own-library-headline">${esc(card.headline)}</div>`
      + (card.detail ? `<div class="own-library-detail">${esc(card.detail)}</div>` : '')
      + progressHtml(card.progress)
      + '</div>'
      + factsHtml(card.facts)
      + waitingHtml(card.waiting, waitingOpen)
      + linesHtml(card.lines, openReport)
      + actionsHtml(card.actions, lastActionError)
      + `<div class="own-library-report"${reportAttrs}>${openReport ? openReport.html : ''}</div>`
      + `<div class="status-card-foot">${esc(foot)}</div>`
      + '</article>';
  }

  // One report's body as a list: the unreadable files with their error, the cut files, or the
  // held songs with their sample file paths.
  function reportHtml(kind, reports) {
    const body = reports?.[0]?.body;
    if (!body) return '<p class="own-library-report-empty">Nothing to show yet.</p>';
    if (kind === 'held') {
      const files = Array.isArray(body.files) ? body.files : [];
      if (files.length > 0) {
        const more = body.held > files.length ? `<p class="own-library-report-more">And ${esc(body.held - files.length)} more.</p>` : '';
        const items = files.map(f => `<li><span class="own-library-path">${esc(f)}</span></li>`);
        return `<ul class="own-library-report-list">${items.join('')}</ul>${more}`;
      }
      return `<p class="own-library-report-empty">${esc(body.held)} ${body.held === 1 ? 'song looks' : 'songs look'} gone; the next folder check decides.</p>`;
    }
    const files = Array.isArray(body.files) ? body.files : [];
    const more = body.count > files.length ? `<p class="own-library-report-more">And ${esc(body.count - files.length)} more.</p>` : '';
    const items = files.map(f => (typeof f === 'string'
      ? `<li><span class="own-library-path">${esc(f)}</span></li>`
      : `<li><span class="own-library-path">${esc(f.path)}</span><span class="own-library-why">${esc(f.error)}</span></li>`));
    return `<ul class="own-library-report-list">${items.join('')}</ul>${more}`;
  }

  function mount(holder, deps) {
    let status = null;
    let timer = null;
    let stopped = false;
    let lastActionError = null;
    let openReport = null;
    let waitingOpen = false;

    const schedule = () => {
      if (timer !== null) deps.clearTimeout(timer);
      timer = null;
      if (!stopped && status?.card?.busy) timer = deps.setTimeout(refresh, BUSY_MS);
    };

    function syncReportPanel() {
      const panel = holder.querySelector('.own-library-report');
      if (!panel) return;
      if (openReport) {
        panel.dataset.kind = openReport.kind;
        panel.innerHTML = openReport.html;
        panel.hidden = false;
      } else {
        delete panel.dataset.kind;
        panel.innerHTML = '';
        panel.hidden = true;
      }
    }

    function draw() {
      if (openReport && !status?.card?.lines?.some(line => line.report === openReport.kind)) {
        openReport = null;
      }
      if (waitingOpen && !(status?.card?.waiting?.total > 0)) {
        waitingOpen = false;
      }
      const html = render(status, { lastActionError, openReport, waitingOpen });
      if (!html) {
        lastActionError = null;
        openReport = null;
        waitingOpen = false;
      }
      holder.hidden = !html;
      holder.innerHTML = html;
      syncReportPanel();
      schedule();
      deps.onStatus?.(status);
    }

    async function refresh() {
      timer = null;
      try {
        const r = await deps.api(`${API}/status`, { cache: 'no-store' });
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        status = await r.json();
      } catch {
        // Keep the last card; the Status page's own refresh asks again.
        schedule();
        return status;
      }
      draw();
      return status;
    }

    async function send(path, body, button, actionId) {
      button.disabled = true;
      lastActionError = null;
      try {
        const r = await deps.api(`${API}/${path}`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body ?? {}),
        });
        const answer = await r.json().catch(() => ({}));
        if (!r.ok) {
          const message = answer.error || NO_ANSWER;
          lastActionError = { actionId, message };
          deps.note(button, message, 'error');
        }
      } catch {
        lastActionError = { actionId, message: NO_ANSWER };
        deps.note(button, NO_ANSWER, 'error');
      } finally {
        button.disabled = false;
      }
      await refresh();
    }

    async function run(action, button) {
      if (action.confirm && !(await deps.askConfirm(action.confirm.title, action.confirm.body, action.confirm.ok, action.kind === 'danger'))) return;
      if (action.id === 'scan') return send('scan', { full: false }, button, action.id);
      if (action.id === 'accept-preview') return send('accept-root', { mode: 'preview' }, button, action.id);
      if (action.id === 'accept-apply') return send('accept-root', { mode: 'apply', expect: action.expect }, button, action.id);
      if (action.id === 'rebuild') return send('rebuild', {}, button, action.id);
      if (action.id === 'retry') return send('retry', {}, button, action.id);
      return undefined;
    }

    async function show(kind, button) {
      const panel = holder.querySelector('.own-library-report');
      if (!panel) return;
      if (openReport && openReport.kind === kind) {
        openReport = null;
        button.setAttribute('aria-expanded', 'false');
        draw();
        return;
      }
      let html;
      try {
        const r = await deps.api(`${API}/report?kind=${encodeURIComponent(kind)}&limit=1`, { cache: 'no-store' });
        const answer = await r.json().catch(() => ({}));
        if (!r.ok) throw new Error(answer.error || NO_ANSWER);
        html = reportHtml(kind, answer.reports);
      } catch (e) {
        html = `<p class="own-library-report-empty">${esc(e?.message || NO_ANSWER)}</p>`;
      }
      openReport = { kind, html };
      button.setAttribute('aria-expanded', 'true');
      draw();
    }

    holder.addEventListener('click', event => {
      const button = event.target.closest?.('button');
      if (!button || !holder.contains(button)) return;
      if (button.dataset.dismissError) {
        lastActionError = null;
        draw();
        return;
      }
      if (button.dataset.waitingToggle) {
        waitingOpen = !waitingOpen;
        button.setAttribute('aria-expanded', String(waitingOpen));
        draw();
        return;
      }
      if (button.dataset.report) {
        show(button.dataset.report, button);
        return;
      }
      const action = status?.card?.actions?.[Number(button.dataset.actionIndex)];
      if (action) run(action, button);
    });

    return {
      refresh,
      status: () => status,
      stop() {
        stopped = true;
        if (timer !== null) deps.clearTimeout(timer);
        timer = null;
      },
    };
  }

  root.OctoOwnLibrary = { render, waitingHtml, reportHtml, needsAttention, mount, BUSY_MS };
})(typeof window !== 'undefined' ? window : globalThis);
