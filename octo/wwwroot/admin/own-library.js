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

  function waitingHtml(waiting) {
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
    return '<section class="own-library-waiting" aria-label="Waiting work">'
      + `<div class="own-library-waiting-head"><span class="own-library-waiting-title">${esc(waiting.summary)}</span></div>`
      + (targets ? `<ul class="own-library-waiting-targets">${targets}</ul>` : '')
      + origins
      + '</section>';
  }

  function linesHtml(lines) {
    if (!lines?.length) return '';
    return '<ul class="own-library-lines">'
      + lines.map(line => {
        const link = line.report
          ? ` <button type="button" class="link-button own-library-show" data-report="${esc(line.report)}">Show files</button>`
          : '';
        return `<li class="own-library-line ${tone(line.tone)}">${esc(line.text)}${link}</li>`;
      }).join('')
      + '</ul>';
  }

  function actionsHtml(actions) {
    if (!actions?.length) return '';
    return '<div class="own-library-actions">'
      + actions.map((a, i) => `<button type="button" class="btn btn-sm ${KINDS[a.kind] || KINDS.quiet}" data-action-index="${i}">${esc(a.label)}</button>`).join('')
      + '</div>';
  }

  // The card's markup for one status answer; empty when the library is off and nothing is waiting.
  function render(status) {
    const card = status?.card;
    if (!card || (!status.enabled && !card.showWhenOff)) return '';
    const t = tone(card.tone);
    const title = status.enabled ? "Octo's own library" : 'Waiting work';
    const foot = status.enabled
      ? (status.root ? `Your music folder, ${status.root}` : 'Your music folder')
      : 'Members folder';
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
      + waitingHtml(card.waiting)
      + linesHtml(card.lines)
      + actionsHtml(card.actions)
      + '<div class="own-library-report" hidden></div>'
      + `<div class="status-card-foot">${esc(foot)}</div>`
      + '</article>';
  }

  // One report's body as a list: the unreadable files with their error, the cut files, or the
  // count of songs held.
  function reportHtml(kind, reports) {
    const body = reports?.[0]?.body;
    if (!body) return '<p class="own-library-report-empty">Nothing to show yet.</p>';
    if (kind === 'held') {
      return `<p class="own-library-report-empty">${esc(body.held)} ${body.held === 1 ? 'song looks' : 'songs look'} gone; the next full check decides.</p>`;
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

    const schedule = () => {
      if (timer !== null) deps.clearTimeout(timer);
      timer = null;
      if (!stopped && status?.card?.busy) timer = deps.setTimeout(refresh, BUSY_MS);
    };

    function draw() {
      const html = render(status);
      holder.hidden = !html;
      holder.innerHTML = html;
      schedule();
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

    async function send(path, body, button) {
      button.disabled = true;
      try {
        const r = await deps.api(`${API}/${path}`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body ?? {}),
        });
        const answer = await r.json().catch(() => ({}));
        if (!r.ok) deps.note(button, answer.error || NO_ANSWER, 'error');
      } catch {
        deps.note(button, NO_ANSWER, 'error');
      } finally {
        button.disabled = false;
      }
      await refresh();
    }

    async function run(action, button) {
      if (action.confirm && !(await deps.askConfirm(action.confirm.title, action.confirm.body, action.confirm.ok, action.kind === 'danger'))) return;
      if (action.id === 'scan') return send('scan', { full: false }, button);
      if (action.id === 'accept-preview') return send('accept-root', { mode: 'preview' }, button);
      if (action.id === 'accept-apply') return send('accept-root', { mode: 'apply', expect: action.expect }, button);
      if (action.id === 'rebuild') return send('rebuild', {}, button);
      return undefined;
    }

    async function show(kind, button) {
      const panel = holder.querySelector('.own-library-report');
      if (!panel) return;
      if (!panel.hidden && panel.dataset.kind === kind) {
        panel.hidden = true;
        button.setAttribute('aria-expanded', 'false');
        return;
      }
      try {
        const r = await deps.api(`${API}/report?kind=${encodeURIComponent(kind)}&limit=1`, { cache: 'no-store' });
        const answer = await r.json().catch(() => ({}));
        if (!r.ok) throw new Error(answer.error || NO_ANSWER);
        panel.innerHTML = reportHtml(kind, answer.reports);
      } catch (e) {
        panel.innerHTML = `<p class="own-library-report-empty">${esc(e?.message || NO_ANSWER)}</p>`;
      }
      panel.dataset.kind = kind;
      panel.hidden = false;
      button.setAttribute('aria-expanded', 'true');
    }

    holder.addEventListener('click', event => {
      const button = event.target.closest?.('button');
      if (!button || !holder.contains(button)) return;
      if (button.dataset.report) {
        show(button.dataset.report, button);
        return;
      }
      const action = status?.card?.actions?.[Number(button.dataset.actionIndex)];
      if (action) run(action, button);
    });

    return {
      refresh,
      stop() {
        stopped = true;
        if (timer !== null) deps.clearTimeout(timer);
        timer = null;
      },
    };
  }

  root.OctoOwnLibrary = { render, waitingHtml, reportHtml, mount, BUSY_MS };
})(typeof window !== 'undefined' ? window : globalThis);
