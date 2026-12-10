// Move from Navidrome wizard inside the Music server pane.
// Calls POST /api/admin/migration/inspect (strictly read-only) and POST /api/admin/migration/run.
(function (root) {
  'use strict';

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function fmtNum(n) {
    return Number(n || 0).toLocaleString();
  }

  function buildPayload(fields) {
    const payload = {
      dbPath: String(fields.dbPath || '').trim(),
      switchToOctoMode: !!fields.switchToOctoMode,
    };
    const key = String(fields.passwordKey || '').trim();
    if (key) payload.passwordKey = key;
    const adminUser = String(fields.adminUsername || '').trim();
    if (adminUser) payload.adminUsername = adminUser;
    const adminPass = String(fields.adminPassword || '').trim();
    if (adminPass) payload.adminPassword = adminPass;
    const lfmKey = String(fields.lastFmApiKey || '').trim();
    if (lfmKey) payload.lastFmApiKey = lfmKey;
    const lfmSecret = String(fields.lastFmSecret || '').trim();
    if (lfmSecret) payload.lastFmSecret = lfmSecret;
    return payload;
  }

  function summarizePreviewKpis(preview) {
    const c = preview?.counts || {};
    const totalPlaylists = Number(c.playlists || 0) + Number(c.smartPlaylists || 0);
    const queuesAndShares = Number(c.playQueues || 0) + Number(c.bookmarks || 0) + Number(c.shares || 0);
    const radioAndCaps = Number(c.internetRadios || 0) + Number(c.playerCaps || 0);
    const scrobblers = Number(c.listenBrainzTokens || 0) + Number(c.lastFmSessions || 0);
    return [
      {
        label: 'Accounts',
        value: fmtNum(c.users),
        sub: `${fmtNum(c.libraries)} ${Number(c.libraries) === 1 ? 'library' : 'libraries'} · ${fmtNum(c.userLibraryGrants)} grants`,
      },
      {
        label: 'Stars & plays',
        value: fmtNum(c.annotations),
        sub: `${fmtNum(c.songs)} songs · ${fmtNum(c.albums)} albums`,
      },
      {
        label: 'Playlists',
        value: fmtNum(totalPlaylists),
        sub: `${fmtNum(c.playlists)} manual · ${fmtNum(c.smartPlaylists)} smart`,
      },
      {
        label: 'Queues & shares',
        value: fmtNum(queuesAndShares),
        sub: `${fmtNum(c.playQueues)} queues · ${fmtNum(c.bookmarks)} bookmarks · ${fmtNum(c.shares)} shares`,
      },
      {
        label: 'Radio & caps',
        value: fmtNum(radioAndCaps),
        sub: `${fmtNum(c.internetRadios)} stations · ${fmtNum(c.playerCaps)} player caps`,
      },
      {
        label: 'Scrobblers',
        value: fmtNum(scrobblers),
        sub: `${fmtNum(c.listenBrainzTokens)} ListenBrainz · ${fmtNum(c.lastFmSessions)} Last.fm`,
      },
    ];
  }

  function summarizeReportKpis(report) {
    const r = report || {};
    const totalAccounts = Number(r.usersCreated || 0) + Number(r.usersUpdated || 0);
    const totalPlaylists = Number(r.playlistsImported || 0) + Number(r.smartPlaylistsImported || 0);
    const totalExtras =
      Number(r.playQueuesImported || 0) +
      Number(r.bookmarksImported || 0) +
      Number(r.sharesImported || 0);
    const totalRadioCaps =
      Number(r.internetRadiosImported || 0) + Number(r.playerCapsImported || 0);
    const totalScrobblers =
      Number(r.listenBrainzTokensImported || 0) + Number(r.lastFmSessionsImported || 0);
    return [
      {
        label: 'Accounts',
        value: fmtNum(totalAccounts),
        sub: `${fmtNum(r.usersCreated)} created · ${fmtNum(r.usersUpdated)} updated`,
      },
      {
        label: 'Libraries & IDs',
        value: fmtNum(r.librariesImported),
        sub: `${fmtNum(r.aliasesRecorded)} legacy ID aliases kept`,
      },
      {
        label: 'Stars & plays',
        value: fmtNum(r.annotationsImported),
        sub: 'Ratings, hearts, and play counts',
      },
      {
        label: 'Playlists',
        value: fmtNum(totalPlaylists),
        sub: `${fmtNum(r.playlistsImported)} manual · ${fmtNum(r.smartPlaylistsImported)} smart`,
      },
      {
        label: 'Queues & shares',
        value: fmtNum(totalExtras),
        sub: `${fmtNum(r.playQueuesImported)} queues · ${fmtNum(r.bookmarksImported)} bookmarks · ${fmtNum(r.sharesImported)} shares`,
      },
      {
        label: 'Scrobblers & caps',
        value: fmtNum(totalScrobblers + totalRadioCaps),
        sub: `${fmtNum(r.listenBrainzTokensImported)} LB · ${fmtNum(r.lastFmSessionsImported)} Last.fm · ${fmtNum(r.internetRadiosImported)} radio`,
      },
    ];
  }

  function renderKpiTiles(items) {
    return items
      .map((item) => {
        const isZero = String(item.value ?? '').trim() === '0';
        return `<div class="mig-kpi${isZero ? ' is-zero' : ''}">
          <div class="mig-kpi-label">${esc(item.label)}</div>
          <div class="mig-kpi-val">${esc(item.value)}</div>
          <div class="mig-kpi-sub">${esc(item.sub)}</div>
        </div>`;
      })
      .join('');
  }

  const WAL_WARNING_RE = /active\s+(?:wal|journal|-wal)|-wal\b/i;

  const SERVICE_SLUGS = {
    navidrome: 'navidrome',
    plex: 'plex',
    jellyfin: 'jellyfin',
    emby: 'emby',
  };

  function classifyMigrationWarnings(warnings) {
    const list = Array.isArray(warnings) ? warnings : [];
    const walWarnings = [];
    const otherWarnings = [];
    for (const item of list) {
      const text = String(item ?? '');
      if (WAL_WARNING_RE.test(text)) {
        walWarnings.push(text);
      } else if (text.trim()) {
        otherWarnings.push(text);
      }
    }
    return { walWarnings, otherWarnings };
  }

  function renderPauseServerHelpMarkup(sourceName, serviceSlug) {
    const name = esc(sourceName || 'your server');
    const slug = esc(serviceSlug || 'server');
    const dockerStop = `docker compose stop ${slug}`;
    const systemdStop = `sudo systemctl stop ${slug}`;
    return `
      <details class="mig-disclosure mig-wal-help">
        <summary>How to pause ${name} (optional)</summary>
        <div class="mig-disclosure-body mig-wal-help-body">
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Docker Compose</div>
            <div class="mig-cmd-row">
              <code class="mig-cmd">${dockerStop}</code>
              <button type="button" class="btn btn-ghost btn-sm mig-copy-btn" data-mig-copy="${dockerStop}">Copy</button>
            </div>
            <div class="mig-wal-option-hint">Start it again later with <code>docker compose start ${slug}</code>.</div>
          </div>
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Portainer, Unraid, Docker Desktop, Synology, or CasaOS</div>
            <div class="mig-wal-option-desc">Open your Containers list, find ${slug}, and click Stop.</div>
          </div>
          <div class="mig-wal-option">
            <div class="mig-wal-option-title">Linux service (systemd)</div>
            <div class="mig-cmd-row">
              <code class="mig-cmd">${systemdStop}</code>
              <button type="button" class="btn btn-ghost btn-sm mig-copy-btn" data-mig-copy="${systemdStop}">Copy</button>
            </div>
          </div>
        </div>
      </details>`;
  }

  async function readErrorMessage(response, fallback) {
    try {
      const data = await response.json();
      if (data && typeof data.error === 'string' && data.error.trim()) {
        return data.error.trim();
      }
      if (data && typeof data.message === 'string' && data.message.trim()) {
        return data.message.trim();
      }
    } catch (_) {
      // ignore non-JSON body
    }
    return fallback;
  }

  function mount(opts) {
    const doc = opts.document;
    const api = opts.api;
    const toast = opts.toast || (() => {});
    const onModeSwitched = opts.onModeSwitched || (() => {});
    const onExitFocus = opts.onExitFocus || (() => {});
    const onFocusChange = opts.onFocusChange || (() => {});

    const rootEl = doc.getElementById('navidrome-migration-section');
    if (!rootEl) return null;

    const navCardEl = doc.getElementById('mig-navidrome-card');
    const focusBarEl = doc.getElementById('mig-focus-bar');
    const focusCrumbEl = doc.getElementById('mig-focus-crumb');
    const exitFocusBtn = doc.getElementById('mig-exit-focus-btn');
    const focusAllSourcesBtn = doc.getElementById('mig-focus-all-sources-btn');
    let hub = null;

    const stepPills = [
      doc.getElementById('mig-pill-1'),
      doc.getElementById('mig-pill-2'),
      doc.getElementById('mig-pill-3'),
    ];
    const panelInspect = doc.getElementById('mig-step-inspect');
    const panelReview = doc.getElementById('mig-step-review');
    const panelDone = doc.getElementById('mig-step-done');

    const errorEl = doc.getElementById('mig-error');
    const dbPathInput = doc.getElementById('mig-db-path');
    const passwordKeyInput = doc.getElementById('mig-password-key');
    const adminUserInput = doc.getElementById('mig-admin-user');
    const adminPassInput = doc.getElementById('mig-admin-pass');
    const inspectForm = panelInspect;
    const inspectBtn = doc.getElementById('mig-inspect-btn');
    const inspectStatus = doc.getElementById('mig-inspect-status');

    const reviewPathEl = doc.getElementById('mig-review-path');
    const reviewBadgesEl = doc.getElementById('mig-review-badges');
    const reviewKpisEl = doc.getElementById('mig-review-kpis');
    const reviewWarnBox = doc.getElementById('mig-review-warn');
    const reviewWarnTitle = doc.getElementById('mig-review-warn-title');
    const reviewWarnIcon = doc.getElementById('mig-review-warn-icon');
    const reviewWarnList = doc.getElementById('mig-review-warn-list');
    const reviewWalHelp = doc.getElementById('mig-review-wal-help');
    const reviewKeyWrap = doc.getElementById('mig-review-key-wrap');
    const reviewKeyInput = doc.getElementById('mig-review-password-key');
    const reviewKeyRecheckBtn = doc.getElementById('mig-recheck-key-btn');
    const reviewLfmWrap = doc.getElementById('mig-review-lastfm-wrap');
    const reviewLfmKeyInput = doc.getElementById('mig-lastfm-key');
    const reviewLfmSecretInput = doc.getElementById('mig-lastfm-secret');
    const rollbackListEl = doc.getElementById('mig-rollback-list');
    const switchModeInput = doc.getElementById('mig-switch-mode');
    const changeFileBtn = doc.getElementById('mig-change-file-btn');
    const backBtn = doc.getElementById('mig-back-btn');
    const runBtn = doc.getElementById('mig-run-btn');
    const runStatus = doc.getElementById('mig-run-status');

    const doneBadgesEl = doc.getElementById('mig-done-badges');
    const doneSummaryEl = doc.getElementById('mig-done-summary');
    const doneKpisEl = doc.getElementById('mig-done-kpis');
    const doneNotesBox = doc.getElementById('mig-done-notes');
    const doneNotesList = doc.getElementById('mig-done-notes-list');
    const doneResetBtn = doc.getElementById('mig-done-reset-btn');

    let state = {
      step: 1,
      busy: false,
      preview: null,
      report: null,
      hadWalWarning: false,
    };

    function isMigrationPaneActive() {
      const pane = rootEl.closest?.('section[data-pane="migration"]')
        || doc.querySelector?.('section[data-pane="migration"]');
      if (!pane) return true;
      return Boolean(pane.classList?.contains?.('active'));
    }

    function syncFocusMode() {
      const hubState = hub?.getHubState?.() || { step: 1, selectedSource: null };
      const navVisible = Boolean(navCardEl && !navCardEl.hidden);
      const hubActive = hubState.step > 1;
      const focused = isMigrationPaneActive() && (navVisible || hubActive);
      doc.body?.classList?.toggle?.('mig-focused', focused);
      if (focusBarEl) focusBarEl.hidden = !focused;
      if (focusCrumbEl) {
        if (navVisible) {
          focusCrumbEl.textContent = 'Move from Navidrome';
        } else if (hubActive && hubState.selectedSource?.name) {
          focusCrumbEl.textContent = `Move from ${hubState.selectedSource.name}`;
        } else {
          focusCrumbEl.textContent = 'Move to Octo';
        }
      }
      onFocusChange(focused);
      return focused;
    }

    function fallbackCopy(text, onDone, onFail) {
      let copied = false;
      let ta = null;
      try {
        if (typeof doc.createElement === 'function' && doc.body?.appendChild && typeof doc.execCommand === 'function') {
          ta = doc.createElement('textarea');
          ta.value = text;
          ta.setAttribute?.('readonly', '');
          if (ta.style) {
            ta.style.position = 'fixed';
            ta.style.opacity = '0';
            ta.style.pointerEvents = 'none';
          }
          doc.body.appendChild(ta);
          ta.select?.();
          copied = doc.execCommand('copy') === true;
        }
      } catch (_) {
        copied = false;
      } finally {
        ta?.remove?.();
      }
      if (copied) {
        onDone();
        return;
      }
      if (typeof onFail === 'function') onFail();
      toast('Copy failed. Select and copy the command manually.');
    }

    function copyCommandText(text, btn) {
      const setLabel = (label) => {
        if (!btn) return;
        const prev = btn.dataset?.migCopyLabel || btn.textContent || 'Copy';
        if (btn.dataset) btn.dataset.migCopyLabel = prev;
        btn.textContent = label;
        clearTimeout(btn._migCopyTimer);
        btn._migCopyTimer = setTimeout(() => {
          btn.textContent = prev;
        }, 1600);
      };
      const done = () => setLabel('Copied');
      const fail = () => setLabel('Copy failed');
      const nav = root.navigator || (typeof navigator !== 'undefined' ? navigator : null);
      if (nav?.clipboard && typeof nav.clipboard.writeText === 'function') {
        Promise.resolve(nav.clipboard.writeText(text)).then(done).catch(() => {
          fallbackCopy(text, done, fail);
        });
        return;
      }
      fallbackCopy(text, done, fail);
    }

    function setError(message) {
      if (!errorEl) return;
      if (message) {
        errorEl.textContent = message;
        errorEl.hidden = false;
      } else {
        errorEl.textContent = '';
        errorEl.hidden = true;
      }
    }

    function setStep(step) {
      state.step = step;
      if (panelInspect) panelInspect.hidden = step !== 1;
      if (panelReview) panelReview.hidden = step !== 2;
      if (panelDone) panelDone.hidden = step !== 3;
      stepPills.forEach((pill, idx) => {
        if (!pill) return;
        const n = idx + 1;
        pill.classList.toggle('is-active', n === step);
        pill.classList.toggle('is-done', n < step);
      });
    }

    function setBusy(busy, message) {
      state.busy = busy;
      if (inspectBtn) inspectBtn.disabled = busy;
      if (runBtn) runBtn.disabled = busy;
      if (reviewKeyRecheckBtn) reviewKeyRecheckBtn.disabled = busy;
      const walReinspectBtn = doc.getElementById('mig-wal-reinspect-btn');
      if (walReinspectBtn) walReinspectBtn.disabled = busy;
      if (inspectStatus) inspectStatus.textContent = busy && state.step === 1 ? message || '' : '';
      if (runStatus) runStatus.textContent = busy && state.step === 2 ? message || '' : '';
    }

    function collectFields() {
      const keyVal =
        (state.step === 2 && reviewKeyInput && reviewKeyInput.value.trim()) ||
        (passwordKeyInput ? passwordKeyInput.value : '');
      return {
        dbPath: dbPathInput ? dbPathInput.value : '',
        passwordKey: keyVal,
        adminUsername: adminUserInput ? adminUserInput.value : '',
        adminPassword: adminPassInput ? adminPassInput.value : '',
        lastFmApiKey: reviewLfmKeyInput ? reviewLfmKeyInput.value : '',
        lastFmSecret: reviewLfmSecretInput ? reviewLfmSecretInput.value : '',
        switchToOctoMode: switchModeInput ? !!switchModeInput.checked : true,
      };
    }

    function renderPreview(preview) {
      state.preview = preview;
      const { walWarnings, otherWarnings } = classifyMigrationWarnings(preview.warnings);
      const hasWal = walWarnings.length > 0;
      const walResolved = state.hadWalWarning && !hasWal;
      state.hadWalWarning = hasWal;

      if (reviewPathEl) reviewPathEl.textContent = preview.dbPath || '';
      if (reviewBadgesEl) {
        const badges = [
          `<span class="mig-badge ok">Schema ${esc(preview.schemaVersion)}</span>`,
        ];
        if (preview.customPasswordKeyRequired) {
          badges.push('<span class="mig-badge warn">Password key needed</span>');
        } else if (preview.passwordKeyVerified) {
          badges.push('<span class="mig-badge ok">Passwords verified</span>');
        }
        if (walResolved) {
          badges.push('<span class="mig-badge ok">Flushed and ready</span>');
        }
        reviewBadgesEl.innerHTML = badges.join('');
      }
      if (walResolved) {
        toast('Navidrome is paused and flushed. Ready for a clean import.', 'ok');
      }
      if (reviewKpisEl) {
        reviewKpisEl.innerHTML = renderKpiTiles(summarizePreviewKpis(preview));
      }

      const needKey = !!preview.customPasswordKeyRequired;
      const needLfm = !!preview.needsLastFmKeys;
      const isCalmOnly = hasWal && !needKey && !needLfm && otherWarnings.length === 0;
      const showWarnBox = needKey || needLfm || hasWal || otherWarnings.length > 0;
      if (reviewWarnBox) {
        reviewWarnBox.hidden = !showWarnBox;
        reviewWarnBox.classList?.toggle?.('is-calm', isCalmOnly);
      }
      const warnIconEl = reviewWarnIcon || reviewWarnBox?.querySelector?.('.mig-warn-head use');
      if (isCalmOnly) {
        if (reviewWarnTitle) reviewWarnTitle.textContent = 'Navidrome is still running (safe to continue)';
        if (warnIconEl) warnIconEl.setAttribute?.('href', '#i-info-fill');
        if (reviewWarnList) {
          reviewWarnList.innerHTML = '';
          reviewWarnList.hidden = true;
        }
      } else {
        if (reviewWarnTitle) reviewWarnTitle.textContent = 'Action recommended before importing';
        if (warnIconEl) warnIconEl.setAttribute?.('href', '#i-warning');
        if (reviewWarnList) {
          reviewWarnList.innerHTML = otherWarnings.map((w) => `<li>${esc(w)}</li>`).join('');
          reviewWarnList.hidden = otherWarnings.length === 0;
        }
      }
      const reviewWalReinspectBtn = doc.getElementById('mig-wal-reinspect-btn');
      if (reviewWalReinspectBtn) reviewWalReinspectBtn.hidden = !hasWal;
      if (reviewWalHelp) {
        if (hasWal) {
          reviewWalHelp.hidden = false;
          reviewWalHelp.innerHTML = `
            <p class="mig-wal-note">Your live database is safe. Octo already read a private copy including its active <code>-wal</code> journal and never modifies Navidrome's folder. Pausing Navidrome first is optional and only flushes plays or stars from the last minute. If nobody is listening right now, you can import safely as-is.</p>
            ${renderPauseServerHelpMarkup('Navidrome', 'navidrome')}`;
        } else {
          reviewWalHelp.hidden = true;
          reviewWalHelp.innerHTML = '';
        }
      }
      if (reviewKeyWrap) {
        reviewKeyWrap.hidden = !needKey;
        if (needKey && reviewKeyInput && passwordKeyInput && !reviewKeyInput.value && passwordKeyInput.value) {
          reviewKeyInput.value = passwordKeyInput.value;
        }
      }
      if (reviewLfmWrap) reviewLfmWrap.hidden = !needLfm;

      const rollback = Array.isArray(preview.rollbackNotes) ? preview.rollbackNotes : [];
      if (rollbackListEl) {
        rollbackListEl.innerHTML = rollback.map((line) => `<li>${esc(line)}</li>`).join('');
      }
    }

    function renderReport(report) {
      state.report = report;
      if (doneBadgesEl) {
        const badges = [];
        if (report.preSnapshotTaken) {
          badges.push('<span class="mig-badge ok">Safety snapshot saved</span>');
        }
        if (report.switchedToOctoMode) {
          badges.push('<span class="mig-badge ok">Octo mode enabled (restart to apply)</span>');
        } else {
          badges.push('<span class="mig-badge">Server mode unchanged</span>');
        }
        doneBadgesEl.innerHTML = badges.join('');
      }
      if (doneSummaryEl) {
        doneSummaryEl.textContent = report.switchedToOctoMode
          ? 'Your Navidrome accounts, stars, playlists, queues, and shares are now stored in Octo. Restart Octo to begin serving your library directly without Navidrome.'
          : 'Your Navidrome accounts, stars, playlists, queues, and shares have been imported into Octo. Switch Library backend to Octo (built-in) above whenever you are ready.';
      }
      if (doneKpisEl) {
        doneKpisEl.innerHTML = renderKpiTiles(summarizeReportKpis(report));
      }

      const notes = [];
      if (Array.isArray(report.usersNeedingPasswordReset) && report.usersNeedingPasswordReset.length > 0) {
        notes.push(
          `Set a new password on the Users page for: ${report.usersNeedingPasswordReset.join(', ')}.`
        );
      }
      if (Array.isArray(report.lastFmUsersToRelink) && report.lastFmUsersToRelink.length > 0) {
        notes.push(
          `Last.fm API keys were not provided, so these listeners can relink on the Last.fm page: ${report.lastFmUsersToRelink.join(', ')}.`
        );
      }
      if (Array.isArray(report.smartPlaylistsAsManual) && report.smartPlaylistsAsManual.length > 0) {
        notes.push(
          `These smart playlists use rules Octo can't read, so they came in as regular playlists of the songs Navidrome had in them: ${report.smartPlaylistsAsManual.join(', ')}.`
        );
      }
      if (Array.isArray(report.smartPlaylistsCapped) && report.smartPlaylistsCapped.length > 0) {
        notes.push(`A smart playlist plays up to 2,000 songs. ${report.smartPlaylistsCapped.join(' ')}`);
      }
      if (doneNotesBox && doneNotesList) {
        doneNotesBox.hidden = notes.length === 0;
        doneNotesList.innerHTML = notes.map((n) => `<li>${esc(n)}</li>`).join('');
      }
    }

    async function runInspect() {
      const payload = buildPayload(collectFields());
      if (!payload.dbPath) {
        setError('Enter the path to your navidrome.db file first.');
        dbPathInput?.focus();
        return null;
      }
      setError('');
      setBusy(true, 'Inspecting navidrome.db read-only...');
      try {
        const res = await api('/api/admin/migration/inspect', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          const msg = await readErrorMessage(res, `Inspection failed (${res.status}).`);
          setError(msg);
          return null;
        }
        const preview = await res.json();
        renderPreview(preview);
        setStep(2);
        return preview;
      } catch (err) {
        setError(err?.message || 'Could not reach Octo to inspect the database.');
        return null;
      } finally {
        setBusy(false, '');
      }
    }

    async function runImport() {
      const payload = buildPayload(collectFields());
      if (!payload.dbPath) {
        setError('Database path is missing.');
        return null;
      }
      setError('');
      setBusy(true, 'Taking safety snapshot and importing...');
      try {
        const res = await api('/api/admin/migration/run', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          const msg = await readErrorMessage(res, `Migration failed (${res.status}).`);
          setError(msg);
          return null;
        }
        const report = await res.json();
        renderReport(report);
        setStep(3);
        if (report.switchedToOctoMode) {
          onModeSwitched('Octo');
        }
        toast('Navidrome data imported into Octo.', { source: 'navidrome', iconSymbol: 'b-navidrome' });
        return report;
      } catch (err) {
        setError(err?.message || 'Could not reach Octo to run the migration.');
        return null;
      } finally {
        setBusy(false, '');
      }
    }

    function wireSecretToggles() {
      rootEl.querySelectorAll('.mig-secret-toggle[data-target]').forEach((btn) => {
        btn.addEventListener('click', () => {
          const target = doc.getElementById(btn.getAttribute('data-target'));
          if (!target) return;
          const showing = target.type === 'text';
          target.type = showing ? 'password' : 'text';
          btn.textContent = showing ? 'Show' : 'Hide';
          btn.setAttribute('aria-pressed', String(!showing));
        });
      });
    }

    wireSecretToggles();

    inspectForm?.addEventListener('submit', (e) => {
      e.preventDefault();
      runInspect();
    });

    reviewKeyRecheckBtn?.addEventListener('click', () => {
      if (passwordKeyInput && reviewKeyInput) {
        passwordKeyInput.value = reviewKeyInput.value;
      }
      runInspect();
    });

    changeFileBtn?.addEventListener('click', () => {
      setError('');
      state.hadWalWarning = false;
      setStep(1);
    });

    backBtn?.addEventListener('click', () => {
      setError('');
      state.hadWalWarning = false;
      setStep(1);
    });

    runBtn?.addEventListener('click', () => {
      runImport();
    });

    doneResetBtn?.addEventListener('click', () => {
      setError('');
      state.preview = null;
      state.report = null;
      state.hadWalWarning = false;
      setStep(1);
    });

    rootEl.addEventListener('click', (ev) => {
      const copyBtn = ev.target?.closest?.('[data-mig-copy]');
      if (copyBtn) {
        const cmd = copyBtn.getAttribute('data-mig-copy');
        if (cmd) copyCommandText(cmd, copyBtn);
        return;
      }
      if (ev.target?.closest?.('#mig-wal-reinspect-btn')) {
        runInspect();
      }
    });

    function returnToAllSources() {
      setError('');
      state.hadWalWarning = false;
      if (navCardEl) navCardEl.hidden = true;
      if (hub) {
        hub.returnToSourcePicker();
      } else {
        syncFocusMode();
      }
    }

    focusAllSourcesBtn?.addEventListener('click', () => {
      returnToAllSources();
    });

    exitFocusBtn?.addEventListener('click', () => {
      doc.body?.classList?.remove?.('mig-focused');
      if (focusBarEl) focusBarEl.hidden = true;
      onFocusChange(false);
      onExitFocus();
    });

    setStep(1);

    hub = mountUniversalHub({
      doc,
      api,
      toast,
      onModeSwitched,
      onStateChange: syncFocusMode,
      navCardEl,
      dbPathInput,
    });

    syncFocusMode();

    return {
      getState: () => ({ ...state }),
      runInspect,
      runImport,
      renderPreview,
      renderReport,
      setStep,
      syncFocusMode,
      hub,
    };
  }

  // ── Universal "Move to Octo" 13-Source Migration Hub ───────────────────────

  const DEFAULT_SOURCES = [
    { kind: 'navidrome', id: 'navidrome', name: 'Navidrome', group: 'servers', iconId: 'b-navidrome', brandAccent: '#3B9EFF', pills: ['Users', 'Playlists', 'Ratings & plays'], inputModes: ['db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'plex', id: 'plex', name: 'Plex / Plexamp', group: 'servers', iconId: 'b-mig-plex', brandAccent: '#F5B72F', pills: ['Users', 'Playlists', 'Ratings & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'jellyfin', id: 'jellyfin', name: 'Jellyfin', group: 'servers', iconId: 'b-mig-jellyfin', brandAccent: '#38BDF8', pills: ['Users', 'Playlists', 'Favorites & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'emby', id: 'emby', name: 'Emby', group: 'servers', iconId: 'b-mig-emby', brandAccent: '#6AD063', pills: ['Users', 'Playlists', 'Favorites & plays'], inputModes: ['api', 'db'], isServer: true, supportsHybridStreaming: false },
    { kind: 'open-subsonic', id: 'open-subsonic', name: 'OpenSubsonic', group: 'servers', iconId: 'b-mig-opensubsonic', brandAccent: '#FFD147', pills: ['Playlists', 'Favorites', 'Radios'], inputModes: ['api'], isServer: true, supportsHybridStreaming: false },
    { kind: 'youtube-music', id: 'youtube-music', name: 'YouTube Music', group: 'streaming', iconId: 'b-svc-youtube-music', brandAccent: '#FF4444', pills: ['Playlist URL', 'Takeout', 'Zero-Wait Stream'], inputModes: ['url', 'file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'apple-music', id: 'apple-music', name: 'Apple Music / iTunes', group: 'streaming', iconId: 'b-svc-apple-music', brandAccent: '#FF4D63', pills: ['Library.xml', 'Ratings & plays', 'TuneMyMusic'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'spotify', id: 'spotify', name: 'Spotify', group: 'streaming', iconId: 'b-svc-spotify', brandAccent: '#2EE66E', pills: ['Privacy ZIP', 'CSV / URL', 'Zero-Wait Stream'], inputModes: ['url', 'file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'tidal', id: 'tidal', name: 'TIDAL', group: 'streaming', iconId: 'b-svc-tidal', brandAccent: '#E2E8F0', pills: ['TuneMyMusic CSV', 'ISRC match', 'Zero-Wait Stream'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'qobuz', id: 'qobuz', name: 'Qobuz', group: 'streaming', iconId: 'b-svc-qobuz', brandAccent: '#E2E8F0', pills: ['TuneMyMusic CSV', 'ISRC match', 'Zero-Wait Stream'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
    { kind: 'last-fm', id: 'last-fm', name: 'Last.fm', group: 'history', iconId: 'b-lastfm', brandAccent: '#F03A31', pills: ['Play history', 'Loved tracks', 'Offline CSV / JSON'], inputModes: ['file'], isServer: false, supportsHybridStreaming: false },
    { kind: 'listen-brainz', id: 'listen-brainz', name: 'ListenBrainz', group: 'history', iconId: 'b-listenbrainz', brandAccent: '#F58F5B', pills: ['Play history', 'Loved tracks', 'Keyless API'], inputModes: ['api', 'file'], isServer: false, supportsHybridStreaming: false },
    { kind: 'playlist-files', id: 'playlist-files', name: 'Playlist Files', group: 'history', iconId: 'b-mig-playlist-files', brandAccent: '#5DE4DB', pills: ['M3U / M3U8', 'PLS / XSPF', 'CSV / TXT'], inputModes: ['file'], isServer: false, supportsHybridStreaming: true },
  ];

  const SOURCE_GUIDES = {
    plex: [
      'API mode: Enter your Plex URL (e.g. your LAN IP on port 32400) and X-Plex-Token.',
      'All Plex Home users: Switch to Database file and point to com.plexapp.plugins.library.db (read-only).',
      '10-point Plex ratings automatically convert to Octo 1-5 stars.',
    ],
    jellyfin: [
      'In Jellyfin Dashboard > API Keys, create a key for Octo and paste your server URL + key.',
      'Octo reads every user, playlist, favorite, play count, and MusicBrainz ID without touching Jellyfin.',
      'Already shut down Jellyfin? Switch to Database file and point to jellyfin.db or library.db.',
    ],
    emby: [
      'In Emby Settings > API Keys, create a read key and enter your server URL on the left.',
      'Octo imports playlists, favorites, and play counts cleanly across all users.',
      'Or switch to Database file if you keep a local copy of library.db.',
    ],
    'open-subsonic': [
      'Works with Subsonic, Airsonic-Advanced, Gonic, Ampache, and LMS.',
      'Enter your server URL, username, and password to pull playlists, starred music, and radio stations.',
      'Octo uses standard salted Subsonic token authentication and never changes anything on the remote server.',
    ],
    'youtube-music': [
      'Fastest: Paste any public or unlisted YouTube or YouTube Music playlist URL on the left.',
      'Private playlists or likes: Use TuneMyMusic Export below or drop a Google Takeout ZIP / music-library-songs.csv.',
      'Missing tracks stream immediately via YouTube and can optionally upgrade to owned FLAC in the background.',
    ],
    'apple-music': [
      'In Apple Music or iTunes desktop, choose File > Library > Export Library... to save Library.xml.',
      'Drop Library.xml on the left to keep playlists, 5-star ratings, Loved tracks, and play counts.',
      'On phone only? Click Export via TuneMyMusic below or drop your Apple Data & Privacy ZIP.',
    ],
    spotify: [
      'Fastest for any playlist size: Click Export via TuneMyMusic below and drop the downloaded CSV here.',
      'Full account archive: Drop your Spotify Privacy Export ZIP (YourLibrary.json, Playlist1.json, StreamingHistory).',
      'Or paste a public Spotify playlist URL (up to 100 tracks via public embed).',
    ],
    tidal: [
      'Click Export via TuneMyMusic below (or export from Soundiiz) to save your playlists and favorites as CSV.',
      'Drop the CSV or JSON file on the left; ISRC tags match your local FLACs instantly.',
      'Tracks not on disk stay playable via YouTube and can queue for lossless acquisition in one click.',
    ],
    qobuz: [
      'Click Export via TuneMyMusic below (or export from Soundiiz) to save your Qobuz playlists as CSV.',
      'Drop the CSV or JSON file on the left; ISRC tags match your local FLACs with near-100% precision.',
      'Missing songs stay streamable immediately with zero empty playlist holes.',
    ],
    'last-fm': [
      'Drop an offline Last.fm CSV or JSON export (for example from lastfmstats or scrobble-export).',
      'Octo deduplicates timestamps automatically so re-running an import never double-counts plays.',
      'Matched listens update your Octo play history and loved tracks cleanly.',
    ],
    'listen-brainz': [
      'Enter your ListenBrainz username on the left to pull your recent listens and loved tracks with no API key.',
      'Have 100,000+ historical listens? Drop your ListenBrainz export ZIP/JSONL for an instant offline import.',
      'MusicBrainz Recording IDs match directly against your local Octo library.',
    ],
    'playlist-files': [
      'Drop one or more M3U, M3U8, PLS, XSPF, CSV, or TXT playlist files at once.',
      'Octo matches file paths first (even across Windows/Linux folders), then falls back to title and artist.',
      'Unmatched entries can stream immediately or queue for background download.',
    ],
  };

  function fmtBytes(n) {
    const b = Number(n || 0);
    if (b < 1024) return `${b} B`;
    if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KB`;
    return `${(b / (1024 * 1024)).toFixed(1)} MB`;
  }

  function arrayBufferToBase64(buf) {
    const bytes = new Uint8Array(buf);
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(binary);
  }

  function summarizeUniversalPreviewKpis(preview) {
    const ms = preview?.matchSummary || {};
    const plCount = (preview?.playlists || []).length;
    return [
      { label: 'Matched in library', value: fmtNum(ms.matchedTotal), sub: `${Number(ms.matchPct || 0).toFixed(1)}% of ${fmtNum(ms.total)} tracks` },
      { label: 'Not on disk yet', value: fmtNum(ms.unmatched), sub: ms.unmatched > 0 ? 'Playable immediately via YouTube' : 'Every track already owned' },
      { label: 'Close matches', value: fmtNum(ms.ambiguous), sub: ms.ambiguous > 0 ? 'Flagged for quick review' : 'Zero ambiguous tracks' },
      { label: 'Playlists', value: fmtNum(plCount), sub: plCount === 1 ? '1 playlist ready' : `${fmtNum(plCount)} playlists ready` },
      { label: 'Favorites & ratings', value: fmtNum(preview?.annotationsCount), sub: 'Hearts, stars, and play counts' },
      { label: 'Play history', value: fmtNum(preview?.playEventsCount), sub: `${fmtNum(preview?.radiosCount)} radio stations` },
    ];
  }

  function summarizeUniversalReportKpis(report) {
    const r = report || {};
    const totalPl = Number(r.playlistsImported || 0) + Number(r.playlistsMerged || 0) + Number(r.smartPlaylistsImported || 0);
    return [
      { label: 'Owned matched', value: fmtNum(r.ownedMatched), sub: 'Bound straight to local files' },
      { label: 'Streaming now', value: fmtNum(r.streamingHybridTracks), sub: 'Playable today with zero holes' },
      { label: 'Queued to acquire', value: fmtNum(r.queuedToAcquire), sub: 'Upgrades to local FLAC in place' },
      { label: 'Playlists', value: fmtNum(totalPl), sub: `${fmtNum(r.playlistsImported)} created · ${fmtNum(r.playlistsMerged)} merged` },
      { label: 'Favorites & ratings', value: fmtNum(Number(r.annotationsImported || 0) + Number(r.pendingFavoritesSaved || 0)), sub: `${fmtNum(r.pendingFavoritesSaved)} durable pending hearts` },
      { label: 'History & radios', value: fmtNum(Number(r.playEventsImported || 0) + Number(r.radiosImported || 0)), sub: `${fmtNum(r.playEventsImported)} listens · ${fmtNum(r.radiosImported)} radios` },
    ];
  }

  function mountUniversalHub({ doc, api, toast, onModeSwitched, onStateChange, navCardEl, dbPathInput }) {
    const hubEl = doc.getElementById('move-to-octo-hub');
    if (!hubEl) return null;

    const pills = [
      doc.getElementById('umig-pill-1'),
      doc.getElementById('umig-pill-2'),
      doc.getElementById('umig-pill-3'),
      doc.getElementById('umig-pill-4'),
    ];
    const step1El = doc.getElementById('umig-step-1');
    const step2El = doc.getElementById('umig-step-2');
    const step3El = doc.getElementById('umig-step-3');
    const step4El = doc.getElementById('umig-step-4');
    const groupsEl = doc.getElementById('umig-source-groups');
    const errorEl = doc.getElementById('umig-error');
    const hybridStripEl = doc.getElementById('umig-hybrid-strip');
    const hybridMetaEl = doc.getElementById('umig-hybrid-meta');
    const hybridOwnedBar = doc.getElementById('umig-hybrid-owned-bar');
    const hybridStreamBar = doc.getElementById('umig-hybrid-stream-bar');
    const reconcileBtn = doc.getElementById('umig-reconcile-btn');
    const backToHubBtn = doc.getElementById('mig-back-to-hub-btn');

    const hState = {
      step: 1,
      sources: DEFAULT_SOURCES.slice(),
      detectedPaths: [],
      users: [],
      targetUser: '',
      ownServerMode: true,
      librarySongCount: 0,
      tricklePerHour: 12,
      selectedSource: null,
      inputMode: 'api',
      uploadedFiles: [], // [{ name, size, contentBase64 }]
      preview: null,
      report: null,
      hybridData: null,
      acquireMissing: false,
      hybridStream: true,
      hadWalWarning: false,
    };

    function setHubError(msg) {
      if (!errorEl) return;
      errorEl.textContent = msg || '';
      errorEl.hidden = !msg;
    }

    function syncHybridStripVisibility() {
      if (!hybridStripEl) return;
      const owned = Number(hState.hybridData?.ownedCount || 0);
      const streaming = Number(hState.hybridData?.streamingCount || 0);
      const total = owned + streaming;
      // Hide the upgrade progress strip while Step 4 celebration is shown so the hero + Open Web Player CTA stay above the fold.
      hybridStripEl.hidden = total <= 0 || hState.step === 4;
    }

    function setHubStep(n) {
      hState.step = n;
      if (n === 1 && navCardEl) navCardEl.hidden = true;
      if (step1El) step1El.hidden = n !== 1;
      if (step2El) step2El.hidden = n !== 2;
      if (step3El) step3El.hidden = n !== 3;
      if (step4El) step4El.hidden = n !== 4;
      pills.forEach((p, idx) => {
        if (!p) return;
        const stepNum = idx + 1;
        p.classList.toggle('is-active', stepNum === n);
        p.classList.toggle('is-done', stepNum < n);
      });
      syncHybridStripVisibility();
      onStateChange?.();
      const isNarrow = typeof root.innerWidth === 'number' && root.innerWidth <= 760;
      if (n === 3 && isNarrow && step3El && typeof step3El.scrollIntoView === 'function') {
        step3El.scrollIntoView({ block: 'start', behavior: 'auto' });
      } else if (n > 1 && typeof hubEl.getBoundingClientRect === 'function' && typeof hubEl.scrollIntoView === 'function') {
        const rect = hubEl.getBoundingClientRect();
        if (rect && rect.top < 120) {
          hubEl.scrollIntoView({ block: 'start', behavior: 'smooth' });
        }
      }
    }

    function renderHybridStrip(hybrid) {
      hState.hybridData = hybrid || null;
      if (!hybridStripEl) return;
      const owned = Number(hybrid?.ownedCount || 0);
      const streaming = Number(hybrid?.streamingCount || 0);
      const total = owned + streaming;
      if (total <= 0) {
        hybridStripEl.hidden = true;
        return;
      }
      syncHybridStripVisibility();
      const ownedPct = Math.round((owned / total) * 100);
      if (hybridMetaEl) {
        hybridMetaEl.textContent = `${fmtNum(owned)} of ${fmtNum(total)} streaming tracks upgraded to local files · ${fmtNum(streaming)} still streaming`;
      }
      if (hybridOwnedBar) hybridOwnedBar.style.width = `${ownedPct}%`;
      if (hybridStreamBar) hybridStreamBar.style.width = `${100 - ownedPct}%`;
    }

    function renderSourcePicker() {
      if (!groupsEl) return;
      const groups = [
        { key: 'servers', title: 'Self-hosted music servers' },
        { key: 'streaming', title: 'Streaming platforms' },
        { key: 'history', title: 'Listening history & playlist files' },
      ];
      groupsEl.innerHTML = groups.map((g) => {
        const groupSources = hState.sources.filter((s) => s.group === g.key);
        const cards = groupSources
          .map((s) => `
            <button type="button" class="mig-source-card" data-pick-source="${esc(s.kind)}" style="--brand-accent:${esc(s.brandAccent || 'var(--accent)')}">
              <div class="mig-source-top">
                <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
                <span class="mig-source-name">${esc(s.name)}</span>
              </div>
              <div class="mig-source-pills">
                ${(s.pills || []).map((pill) => `<span class="mig-source-pill">${esc(pill)}</span>`).join('')}
              </div>
            </button>`)
          .join('');
        return `<div class="mig-group"><h4 class="mig-group-title">${esc(g.title)}</h4><div class="mig-source-grid" data-count="${groupSources.length}">${cards}</div></div>`;
      }).join('');
    }

    function openSourceStep2(source) {
      hState.selectedSource = source;
      hState.uploadedFiles = [];
      hState.hadWalWarning = false;
      setHubError('');

      if (source.kind === 'navidrome') {
        hubEl.hidden = true;
        if (navCardEl) navCardEl.hidden = false;
        const detected = hState.detectedPaths.find((d) => d.kind === 'navidrome');
        if (detected && dbPathInput && !dbPathInput.value.trim()) {
          dbPathInput.value = detected.path;
        }
        onStateChange?.();
        return;
      }

      if (navCardEl) navCardEl.hidden = true;
      hubEl.hidden = false;
      hState.inputMode = (source.inputModes || ['file'])[0];
      renderStep2();
      setHubStep(2);
    }

    function renderStep2() {
      const s = hState.selectedSource;
      if (!s || !step2El) return;
      const detected = hState.detectedPaths.filter((d) => d.kind === s.kind);
      const hasDual = s.inputModes.includes('api') && s.inputModes.includes('db');
      const showApi = s.inputModes.includes('api') && (!hasDual || hState.inputMode === 'api');
      const showDb = s.inputModes.includes('db') && (!hasDual || hState.inputMode === 'db');
      const showUrl = s.inputModes.includes('url');
      const showFile = s.inputModes.includes('file');
      const guideSteps = SOURCE_GUIDES[s.kind] || [];

      step2El.innerHTML = `
        <div class="mig-review-head">
          <div style="display:flex;align-items:center;gap:12px">
            <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
            <div>
              <div style="font-size:15px;font-weight:650;color:var(--ink)">Move from ${esc(s.name)}</div>
              <div style="font-size:12px;color:var(--ink-2)">Read-only on ${esc(s.name)} · automatic safety snapshot before saving</div>
            </div>
          </div>
          <button type="button" class="btn btn-ghost btn-sm" id="umig-back-1">All sources</button>
        </div>

        <div class="mig-connect-grid">
          <div class="mig-connect-main">
            ${hasDual ? `
              <div class="mig-mode-seg" role="tablist">
                <button type="button" class="mig-mode-btn${hState.inputMode === 'api' ? ' is-active' : ''}" data-umig-mode="api">Connect to server</button>
                <button type="button" class="mig-mode-btn${hState.inputMode === 'db' ? ' is-active' : ''}" data-umig-mode="db">Read database file</button>
              </div>` : ''}

            ${showDb ? `
              ${detected.length ? `
                <div class="mig-detected-chips">
                  ${detected.map((d) => `<button type="button" class="mig-detected-chip" data-fill-db="${esc(d.path)}">Detected: ${esc(d.label)} (Use)</button>`).join('')}
                </div>` : ''}
              <div class="mig-field">
                <label class="mig-label" for="umig-db-path">Path to ${esc(s.name)} database</label>
                <input class="set-input" id="umig-db-path" type="text" autocomplete="off" spellcheck="false" placeholder="${s.kind === 'plex' ? '/plex/Plug-in Support/Databases/com.plexapp.plugins.library.db' : '/jellyfin/data/jellyfin.db'}" />
              </div>` : ''}

            ${showApi ? `
              ${s.kind !== 'listen-brainz' ? `
                <div class="mig-field">
                  <label class="mig-label" for="umig-server-url">Server URL</label>
                  <input class="set-input" id="umig-server-url" type="text" autocomplete="off" placeholder="${s.kind === 'plex' ? 'http://192.168.1.10:32400' : 'http://192.168.1.10:8096'}" />
                </div>` : ''}
              ${s.kind === 'plex' || s.kind === 'jellyfin' || s.kind === 'emby' ? `
                <div class="mig-field">
                  <label class="mig-label" for="umig-api-token">${s.kind === 'plex' ? 'X-Plex-Token' : 'API Key'}</label>
                  <div class="mig-secret-wrap">
                    <input class="set-input" id="umig-api-token" type="password" autocomplete="off" placeholder="Paste your token or API key" />
                    <button type="button" class="mig-secret-toggle" data-target="umig-api-token" aria-pressed="false">Show</button>
                  </div>
                </div>` : ''}
              ${s.kind === 'open-subsonic' || s.kind === 'listen-brainz' ? `
                <div class="mig-field-grid">
                  <div class="mig-field">
                    <label class="mig-label" for="umig-username">Username</label>
                    <input class="set-input" id="umig-username" type="text" autocomplete="off" placeholder="Your ${esc(s.name)} username" />
                  </div>
                  ${s.kind === 'open-subsonic' ? `
                    <div class="mig-field">
                      <label class="mig-label" for="umig-password">Password</label>
                      <div class="mig-secret-wrap">
                        <input class="set-input" id="umig-password" type="password" autocomplete="off" placeholder="Password" />
                        <button type="button" class="mig-secret-toggle" data-target="umig-password" aria-pressed="false">Show</button>
                      </div>
                    </div>` : ''}
                </div>` : ''}
              <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">
                <button type="button" class="btn btn-ghost btn-sm" id="umig-test-conn">Test connection</button>
                <div id="umig-probe-result" hidden></div>
              </div>` : ''}

            ${showUrl ? `
              <div class="mig-field">
                <label class="mig-label" for="umig-playlist-url">Paste a public or unlisted playlist link</label>
                <input class="set-input" id="umig-playlist-url" type="text" autocomplete="off" placeholder="${s.kind === 'youtube-music' ? 'Paste YouTube or YouTube Music playlist URL (?list=...)' : 'Paste public Spotify playlist link'}" />
              </div>` : ''}

            ${showFile ? `
              <label class="mig-dropzone" id="umig-dropzone">
                <input type="file" id="umig-file-input" multiple hidden accept=".zip,.xml,.plist,.json,.jsonl,.csv,.m3u,.m3u8,.pls,.xspf,.txt" />
                <span class="mig-dropzone-icon" aria-hidden="true">
                  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="17 8 12 3 7 8"/><line x1="12" y1="3" x2="12" y2="15"/></svg>
                </span>
                <div class="mig-dropzone-title">Drop exported files here or click to browse</div>
                <div class="mig-dropzone-sub">Supports ZIP, Library.xml, TuneMyMusic / Soundiiz CSV, JSON, M3U8, PLS, XSPF, and TXT (up to 64 MB)</div>
              </label>
              <div class="mig-file-chips" id="umig-file-chips"></div>` : ''}

            ${s.kind === 'plex' ? `
              <div class="mig-switch-row">
                <div class="mig-switch-text">
                  <div class="mig-switch-title">Treat 4.5-5 star Plex ratings as Loved favorites</div>
                  <div class="mig-switch-desc">Maps Plexamp top ratings straight to Octo hearts alongside 5-star ratings.</div>
                </div>
                <label class="switch"><input type="checkbox" id="umig-plex-love" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
              </div>` : ''}

            ${hState.users.length > 1 ? `
              <div class="mig-field">
                <label class="mig-label" for="umig-step2-target-user">Import into Octo account</label>
                <select class="set-input" id="umig-step2-target-user">
                  ${hState.users.map((u) => `<option value="${esc(u)}"${u === hState.targetUser ? ' selected' : ''}>${esc(u)}</option>`).join('')}
                </select>
              </div>` : ''}
          </div>

          <aside class="mig-guide-card">
            <h4>Where do I get this?</h4>
            <ol class="mig-guide-list">
              ${guideSteps.map((line) => `<li>${esc(line)}</li>`).join('')}
            </ol>
            ${s.tunemymusicUrl ? `
              <div style="padding-top:6px;border-top:1px solid var(--hairline)">
                <a class="btn btn-ghost btn-sm" href="${esc(s.tunemymusicUrl)}" target="_blank" rel="noopener">Export ${esc(s.name)} via TuneMyMusic</a>
              </div>` : ''}
          </aside>
        </div>

        <div class="mig-actions">
          <span class="mig-status-note" id="umig-step2-status" aria-live="polite"></span>
          <div class="mig-actions-group">
            <button type="button" class="btn btn-ghost" id="umig-cancel-2">Back</button>
            <button type="button" class="btn btn-primary" id="umig-scan-btn">Scan &amp; preview</button>
          </div>
        </div>`;

      renderFileChips();
    }

    function renderFileChips() {
      const box = doc.getElementById('umig-file-chips');
      if (!box) return;
      box.innerHTML = hState.uploadedFiles
        .map((f, i) => `<span class="mig-file-chip"><span class="mig-file-dot" aria-hidden="true"></span><span>${esc(f.name)} (${esc(fmtBytes(f.size))})</span><button type="button" data-rm-file="${i}" aria-label="Remove file">&times;</button></span>`)
        .join('');
    }

    const MAX_CLIENT_UPLOAD_BYTES = 64 * 1024 * 1024;

    async function addBrowserFiles(fileList) {
      const arr = Array.from(fileList || []);
      let totalSize = hState.uploadedFiles.reduce((acc, f) => acc + Number(f.size || 0), 0);
      for (const file of arr) {
        if (totalSize + Number(file.size || 0) > MAX_CLIENT_UPLOAD_BYTES) {
          setHubError(`'${file.name}' pushes the upload past the 64 MB safety limit. Split into smaller exports.`);
          continue;
        }
        try {
          const buf = await file.arrayBuffer();
          totalSize += Number(file.size || 0);
          hState.uploadedFiles.push({
            name: file.name,
            size: file.size,
            contentBase64: arrayBufferToBase64(buf),
          });
        } catch (_) {
          toast(`Could not read ${file.name}.`);
        }
      }
      renderFileChips();
    }

    function renderStep3() {
      const p = hState.preview;
      const s = hState.selectedSource;
      if (!p || !s || !step3El) return;

      const ms = p.matchSummary || {};
      const total = Math.max(1, Number(ms.total || 0));
      const matchedPct = Math.round(((ms.matchedTotal || 0) / total) * 100);
      const ambigPct = Math.round(((ms.ambiguous || 0) / total) * 100);
      const unmPct = Math.max(0, 100 - matchedPct - ambigPct);
      const notOwnedCount = Number(ms.unmatched || 0) + Number(ms.ambiguous || 0);
      const hasNotOwned = notOwnedCount > 0;
      const estHours = Math.max(1, Math.ceil(notOwnedCount / Math.max(1, p.tricklePerHour || 12)));
      const ambigSamples = Array.isArray(p.ambiguousSamples) ? p.ambiguousSamples : [];

      hState.hybridStream = true;
      hState.acquireMissing = p.onboardingMode === 'collector_diff' && hasNotOwned;

      const onboardingHtml = !hasNotOwned
        ? ''
        : p.onboardingMode === 'streaming_zero_local'
          ? `
            <div class="mig-group">
              <div class="mig-group-title">Zero-Wait Onboarding (0 local files needed)</div>
              <div class="mig-onboard-grid">
                <button type="button" class="mig-onboard-card${!hState.acquireMissing ? ' is-selected' : ''}" data-onboard-choice="stream">
                  <span class="mig-onboard-radio" aria-hidden="true"></span>
                  <div class="mig-onboard-head">
                    <div class="mig-onboard-title">Stream Immediately</div>
                    <span class="mig-onboard-tag">Instant · 0 disk</span>
                  </div>
                  <div class="mig-onboard-desc">Every playlist and Liked Song plays right away via Octo's YouTube streaming layer. Nothing downloads until you heart a track.</div>
                </button>
                <button type="button" class="mig-onboard-card${hState.acquireMissing ? ' is-selected' : ''}" data-onboard-choice="hybrid-acquire">
                  <span class="mig-onboard-radio" aria-hidden="true"></span>
                  <div class="mig-onboard-head">
                    <div class="mig-onboard-title">Stream Now + Gradually Build My Owned Library</div>
                    <span class="mig-onboard-tag">Recommended</span>
                  </div>
                  <div class="mig-onboard-desc" id="umig-onboard-acquire-desc">Play everything today via YouTube while Octo gently acquires all ${fmtNum(notOwnedCount)} tracks (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each entry to local FLAC in place.</div>
                </button>
              </div>
            </div>`
          : `
            <div class="mig-reassurance">
              <svg class="icon" aria-hidden="true"><use href="#i-check-circle"/></svg>
              <span id="umig-reassure-text">All ${fmtNum(ms.matchedTotal)} local songs bind straight to your owned files. The remaining ${fmtNum(notOwnedCount)} tracks stay playable via YouTube so your playlists have zero empty holes.</span>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title" id="umig-acquire-title">Curate &amp; acquire the missing diff (${fmtNum(notOwnedCount)} tracks)</div>
                <div class="mig-switch-desc">Queues only missing tracks via your Soulseek / Lidarr pipeline (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each playlist entry to local FLAC automatically as files land.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-acquire-toggle"${hState.acquireMissing ? ' checked' : ''} /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Keep missing tracks streamable via YouTube until downloaded</div>
                <div class="mig-switch-desc">Keeps every imported playlist 100% playable immediately with zero dead gaps.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-hybrid-toggle" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>`;

      const ambigReviewHtml = ambigSamples.length
        ? `
          <details class="mig-review-disclosure">
            <summary>Review ${fmtNum(ambigSamples.length)} close matches (optional)</summary>
            <div class="mig-ambig-list">
              ${ambigSamples.map((row) => `
                <div class="mig-ambig-row">
                  <div class="mig-ambig-src">
                    <div class="mig-ambig-title">${esc(row.importedTitle)}</div>
                    <div class="mig-ambig-artist">${esc(row.importedArtist)}</div>
                  </div>
                  <select class="set-input mig-ambig-select" data-umig-override="${esc(row.trackIdx)}">
                    <option value="">Leave unmatched (stream via YouTube)</option>
                    ${(row.candidates || []).map((c) => `
                      <option value="${esc(c.songId)}">${esc(c.artist)} - ${esc(c.title)} (${esc((c.suffix || '').toUpperCase())}, ${Math.round((c.score || 0) * 100)}%)</option>`).join('')}
                  </select>
                </div>`).join('')}
            </div>
          </details>`
        : '';

      const sourceUsersHtml = (p.sourceUsers || []).length > 1
        ? `
          <div class="mig-field">
            <label class="mig-label" for="umig-source-user">Source ${esc(s.name)} account to import</label>
            <select class="set-input" id="umig-source-user">
              ${p.sourceUsers.map((u) => `<option value="${esc(u)}">${esc(u)}</option>`).join('')}
            </select>
          </div>`
        : '';

      const switchModeHtml = !hState.ownServerMode && s.isServer
        ? `
          <div class="mig-switch-row">
            <div class="mig-switch-text">
              <div class="mig-switch-title">Switch Octo to Own Server mode after importing</div>
              <div class="mig-switch-desc">Serves your music library, playlists, and accounts directly from Octo.</div>
            </div>
            <label class="switch"><input type="checkbox" id="umig-switch-octo" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
          </div>`
        : '';

      const matchedCount = Number(ms.matchedTotal || 0);
      const matchedBadgeHtml = p.onboardingMode === 'streaming_zero_local' && matchedCount === 0
        ? `<span class="mig-badge" id="umig-matched-badge">Zero-Wait ready · ${fmtNum(ms.total)} tracks</span>`
        : `<span class="mig-badge${matchedCount > 0 ? ' ok' : ''}" id="umig-matched-badge">Matched ${fmtNum(matchedCount)} / ${fmtNum(ms.total)} in ${fmtNum(ms.elapsedMs)} ms</span>`;

      const { walWarnings, otherWarnings } = classifyMigrationWarnings(p.warnings);
      const hasWal = walWarnings.length > 0;
      const walResolved = hState.hadWalWarning && !hasWal;
      hState.hadWalWarning = hasWal;
      if (walResolved) {
        toast(`${s.name} is paused and flushed. Ready for a clean import.`, 'ok');
      }
      const isCalmWalOnly = hasWal && otherWarnings.length === 0;
      const serviceSlug = SERVICE_SLUGS[s.kind] || s.kind;
      const walHelpHtml = hasWal
        ? `
          <p class="mig-wal-note">Your live database is safe. Octo already read a private copy including its active <code>-wal</code> journal and never modifies ${esc(s.name)}'s folder. Pausing ${esc(s.name)} first is optional and only flushes plays or stars from the last minute. If nobody is listening right now, you can import safely as-is.</p>
          ${renderPauseServerHelpMarkup(s.name, serviceSlug)}`
        : '';
      const warningsHtml = hasWal || otherWarnings.length
        ? `
          <div class="mig-warn-box${isCalmWalOnly ? ' is-calm' : ''}">
            <div class="mig-warn-head">
              <svg class="icon" aria-hidden="true"><use href="#${isCalmWalOnly ? 'i-info-fill' : 'i-warning'}"/></svg>
              <span>${isCalmWalOnly ? `${esc(s.name)} is still running (safe to continue)` : 'Notes before importing'}</span>
              ${hasWal ? '<button type="button" class="btn btn-ghost btn-sm mig-warn-head-action" id="umig-wal-reinspect-btn">Re-inspect now</button>' : ''}
            </div>
            ${otherWarnings.length ? `<ul class="mig-bullet-list">${otherWarnings.map((w) => `<li>${esc(w)}</li>`).join('')}</ul>` : ''}
            ${walHelpHtml}
          </div>`
        : '';

      step3El.innerHTML = `
        <div class="mig-review-head">
          <div style="display:flex;align-items:center;gap:12px">
            <span class="mig-source-logo"><svg aria-hidden="true"><use href="#${esc(s.iconId)}"/></svg></span>
            <div>
              <div style="font-size:15px;font-weight:650;color:var(--ink)">${esc(p.sourceLabel)}</div>
              <div class="mig-review-badges" style="margin-top:4px">
                ${matchedBadgeHtml}
                ${notOwnedCount > 0 ? `<span class="mig-badge" id="umig-not-owned-badge">${fmtNum(notOwnedCount)} streaming / missing</span>` : ''}
                ${walResolved ? '<span class="mig-badge ok">Flushed and ready</span>' : ''}
              </div>
            </div>
          </div>
          <button type="button" class="btn btn-ghost btn-sm" id="umig-change-input">Change input</button>
        </div>

        <div class="mig-hybrid-bar-card">
          <div class="mig-hybrid-head">
            <span class="mig-hybrid-title">Library match accuracy</span>
            <span class="mig-hybrid-meta">${matchedPct}% owned · ${ambigPct}% close · ${unmPct}% not on disk</span>
          </div>
          <div class="mig-seg-bar">
            <div class="mig-seg-good" style="width:${matchedPct}%"></div>
            <div class="mig-seg-warn" style="width:${ambigPct}%"></div>
            <div class="mig-seg-accent" style="width:${unmPct}%"></div>
          </div>
        </div>

        ${onboardingHtml}
        ${ambigReviewHtml}

        <div class="mig-kpi-grid">${renderKpiTiles(summarizeUniversalPreviewKpis(p))}</div>

        ${warningsHtml}

        ${(p.playlists || []).length ? `
          <div class="mig-group">
            <div class="mig-group-title">Playlists to import (${p.playlists.length})</div>
            <div class="mig-pl-list">
              ${p.playlists.map((pl) => `
                <label class="mig-pl-row">
                  <span class="mig-pl-left">
                    <input type="checkbox" data-umig-pl="${esc(pl.id)}" checked />
                    <span class="mig-pl-name">${esc(pl.name)}${pl.owner ? ` <span class="mig-pl-owner">(${esc(pl.owner)})</span>` : ''}</span>
                  </span>
                  <span class="mig-pl-counts">${fmtNum(pl.matchedCount)} / ${fmtNum(pl.trackCount)} owned</span>
                </label>`).join('')}
            </div>
          </div>` : ''}

        ${sourceUsersHtml}

        ${hState.users.length > 1 ? `
          <div class="mig-field">
            <label class="mig-label" for="umig-target-user">Import into Octo account</label>
            <select class="set-input" id="umig-target-user">
              ${hState.users.map((u) => `<option value="${esc(u)}"${u === hState.targetUser ? ' selected' : ''}>${esc(u)}</option>`).join('')}
            </select>
          </div>` : ''}

        <details class="mig-disclosure">
          <summary>Merge &amp; safety options (defaults: merge playlists, keep highest plays)</summary>
          <div class="mig-disclosure-body">
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Merge into existing playlists</div>
                <div class="mig-switch-desc">Appends newly matched tracks to same-name playlists instead of creating duplicates.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-merge-pl" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
            <div class="mig-switch-row">
              <div class="mig-switch-text">
                <div class="mig-switch-title">Keep highest play count &amp; preserve existing ratings</div>
                <div class="mig-switch-desc">Safely merges listening history without overwriting ratings you already set in Octo.</div>
              </div>
              <label class="switch"><input type="checkbox" id="umig-keep-best" checked /><span class="sw-track"></span><span class="sw-thumb"></span></label>
            </div>
          </div>
        </details>
        ${switchModeHtml}

        <div class="mig-actions">
          <span class="mig-status-note" id="umig-step3-status" aria-live="polite">Automatic safety snapshot saved before writing.</span>
          <div class="mig-actions-group">
            <button type="button" class="btn btn-ghost" id="umig-back-2">Back</button>
            <button type="button" class="btn btn-primary" id="umig-run-btn">Start migration</button>
          </div>
        </div>`;
    }

    function renderStep4() {
      const r = hState.report;
      const s = hState.selectedSource;
      if (!r || !s || !step4El) return;
      const hasErrors = r.status === 'completed_with_errors' || (r.itemErrors || []).length > 0;
      const headline = hasErrors
        ? `Migration finished with ${(r.itemErrors || []).length || 'some'} items skipped`
        : `All set! Your ${s.name} music is now in Octo.`;

      step4El.innerHTML = `
        <div class="mig-done-banner${hasErrors ? ' is-warn' : ''}">
          <div class="mig-done-head">
            <div class="mig-done-title">
              <span class="mig-done-medallion" aria-hidden="true">
                <svg class="icon" aria-hidden="true"><use href="#${hasErrors ? 'i-warning' : 'i-check-circle'}"/></svg>
              </span>
              <span>${esc(headline)}</span>
            </div>
            <div class="mig-review-badges">
              ${r.preSnapshotTaken ? '<span class="mig-badge ok">Safety snapshot saved</span>' : ''}
              ${r.streamingHybridTracks > 0 ? `<span class="mig-badge ok">${fmtNum(r.ownedMatched + r.streamingHybridTracks)} playable now</span>` : ''}
              ${r.queuedToAcquire > 0 ? `<span class="mig-badge">${fmtNum(r.queuedToAcquire)} queued to acquire</span>` : ''}
            </div>
          </div>
          <p class="mig-done-text">Imported for account <strong>${esc(r.targetUsername)}</strong>. ${(r.notes || []).map((n) => esc(n)).join(' ')}</p>
          <div class="mig-done-cta-row">
            <div class="mig-actions-group">
              <a class="btn btn-primary" href="/player/" target="_blank" rel="noopener">Open Web Player</a>
              <button type="button" class="btn btn-ghost btn-sm" id="umig-import-another">Import another source</button>
              ${r.unmatchedCount > 0 ? `<button type="button" class="btn btn-ghost btn-sm" id="umig-download-csv" data-umig-csv-job="${esc(r.jobId)}">Download unmatched.csv</button>` : ''}
            </div>
          </div>
        </div>

        <div class="mig-kpi-grid">${renderKpiTiles(summarizeUniversalReportKpis(r))}</div>

        ${hasErrors ? `
          <div class="mig-warn-box">
            <div class="mig-warn-head"><svg class="icon" aria-hidden="true"><use href="#i-warning"/></svg><span>Skipped items</span></div>
            <ul class="mig-bullet-list">${(r.itemErrors || []).map((e) => `<li><strong>${esc(e.itemLabel)}</strong> (${esc(e.phase)}): ${esc(e.errorMessage)}</li>`).join('')}</ul>
          </div>` : ''}`;
    }

    async function loadSourcesAndProgress() {
      try {
        const [srcRes, progRes] = await Promise.all([
          api('/api/admin/migration/sources'),
          api('/api/admin/migration/progress'),
        ]);
        if (srcRes?.ok) {
          const data = await srcRes.json();
          if (Array.isArray(data.sources) && data.sources.length) hState.sources = data.sources;
          hState.detectedPaths = data.detectedPaths || [];
          hState.users = data.users || [];
          if (!hState.targetUser && hState.users.length) {
            hState.targetUser = hState.users[0];
          }
          hState.ownServerMode = Boolean(data.ownServerMode);
          hState.librarySongCount = Number(data.librarySongCount || 0);
          hState.tricklePerHour = Number(data.tricklePerHour || 12);
          renderSourcePicker();
        }
        if (progRes?.ok) {
          const pdata = await progRes.json();
          renderHybridStrip(pdata.hybrid);
        }
      } catch (_) {
        // Fallback DEFAULT_SOURCES already rendered.
      }
    }

    async function runUniversalTestConnection() {
      const s = hState.selectedSource;
      if (!s) return;
      const out = doc.getElementById('umig-probe-result');
      if (out) { out.hidden = false; out.className = 'mig-probe-pill'; out.textContent = 'Checking connection…'; }
      try {
        const res = await api('/api/admin/migration/test-connection', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            sourceKind: s.kind,
            dbPath: doc.getElementById('umig-db-path')?.value || '',
            serverUrl: doc.getElementById('umig-server-url')?.value || '',
            apiToken: doc.getElementById('umig-api-token')?.value || '',
            username: doc.getElementById('umig-username')?.value || '',
            password: doc.getElementById('umig-password')?.value || '',
          }),
        });
        if (!res.ok) {
          const msg = await readErrorMessage(res, 'Connection test failed.');
          if (out) { out.className = 'mig-probe-pill err'; out.textContent = msg; }
          return;
        }
        const data = await res.json();
        if (out) {
          out.className = `mig-probe-pill ${data.ok ? 'ok' : 'err'}`;
          out.textContent = data.summary || (data.ok ? 'Connected.' : 'Connection failed.');
        }
      } catch (err) {
        if (out) { out.className = 'mig-probe-pill err'; out.textContent = err?.message || 'Connection test failed.'; }
      }
    }

    async function runUniversalInspect() {
      const s = hState.selectedSource;
      if (!s) return null;
      setHubError('');
      const fromStep3 = hState.step === 3;
      const statusEl = doc.getElementById('umig-step2-status');
      const step3StatusEl = fromStep3 ? doc.getElementById('umig-step3-status') : null;
      const prevStep3Status = step3StatusEl ? step3StatusEl.textContent : '';
      const btn = doc.getElementById('umig-scan-btn');
      const walReinspectBtn = doc.getElementById('umig-wal-reinspect-btn');
      const runBtn = doc.getElementById('umig-run-btn');
      if (btn) btn.disabled = true;
      if (walReinspectBtn) walReinspectBtn.disabled = true;
      if (runBtn) runBtn.disabled = true;
      if (statusEl) statusEl.textContent = `Scanning ${s.name} and matching against your library…`;
      if (step3StatusEl) step3StatusEl.textContent = `Re-inspecting ${s.name}…`;
      try {
        const targetUsername =
          (fromStep3 ? doc.getElementById('umig-target-user')?.value : null)
          || doc.getElementById('umig-step2-target-user')?.value
          || hState.targetUser
          || null;
        if (targetUsername) hState.targetUser = targetUsername;
        const payload = {
          sourceKind: s.kind,
          dbPath: doc.getElementById('umig-db-path')?.value?.trim() || null,
          serverUrl: doc.getElementById('umig-server-url')?.value?.trim() || null,
          apiToken: doc.getElementById('umig-api-token')?.value?.trim() || null,
          username: doc.getElementById('umig-username')?.value?.trim() || null,
          password: doc.getElementById('umig-password')?.value || null,
          playlistUrl: doc.getElementById('umig-playlist-url')?.value?.trim() || null,
          targetUsername,
          treatHighRatingsAsLoved: Boolean(doc.getElementById('umig-plex-love')?.checked),
          files: hState.uploadedFiles.map((f) => ({ name: f.name, contentBase64: f.contentBase64 })),
        };
        const res = await api('/api/admin/migration/universal/inspect', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          setHubError(await readErrorMessage(res, `Could not inspect ${s.name}.`));
          return null;
        }
        hState.preview = await res.json();
        renderStep3();
        setHubStep(3);
        return hState.preview;
      } catch (err) {
        setHubError(err?.message || 'Could not reach Octo.');
        return null;
      } finally {
        if (btn) btn.disabled = false;
        if (walReinspectBtn) walReinspectBtn.disabled = false;
        if (runBtn) runBtn.disabled = false;
        if (statusEl) statusEl.textContent = '';
        if (step3StatusEl) step3StatusEl.textContent = prevStep3Status;
      }
    }

    async function runUniversalCommit() {
      if (!hState.preview) return null;
      setHubError('');
      const btn = doc.getElementById('umig-run-btn');
      const statusEl = doc.getElementById('umig-step3-status');
      if (btn) btn.disabled = true;
      if (statusEl) statusEl.textContent = 'Saving safety snapshot and importing into Octo…';
      try {
        const plBoxes = Array.from(step3El.querySelectorAll('[data-umig-pl]'));
        const selectedPlaylistIds = plBoxes.length
          ? plBoxes.filter((cb) => cb.checked).map((cb) => cb.dataset.umigPl)
          : null;
        const trackOverrides = {};
        for (const sel of Array.from(step3El.querySelectorAll('[data-umig-override]'))) {
          const songId = (sel.value || '').trim();
          if (songId) trackOverrides[Number(sel.dataset.umigOverride)] = songId;
        }
        const keepBest = doc.getElementById('umig-keep-best')?.checked !== false;
        const acquireEl = doc.getElementById('umig-acquire-toggle');
        const hybridEl = doc.getElementById('umig-hybrid-toggle');
        const switchEl = doc.getElementById('umig-switch-octo');
        const payload = {
          sessionId: hState.preview.sessionId,
          targetUsername: doc.getElementById('umig-target-user')?.value || null,
          sourceUsername: doc.getElementById('umig-source-user')?.value || null,
          selectedPlaylistIds,
          mergePlaylists: doc.getElementById('umig-merge-pl')?.checked !== false,
          keepHighestPlayCount: keepBest,
          keepExistingRatings: keepBest,
          hybridStreamUnmatched: hybridEl ? hybridEl.checked : hState.hybridStream,
          acquireMissing: acquireEl ? acquireEl.checked : hState.acquireMissing,
          trackOverrides,
          switchToOctoMode: Boolean(switchEl?.checked),
        };
        const res = await api('/api/admin/migration/universal/run', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
        });
        if (!res.ok) {
          setHubError(await readErrorMessage(res, 'Migration could not complete.'));
          return null;
        }
        hState.report = await res.json();
        renderStep4();
        setHubStep(4);
        if (hState.report.status === 'completed_with_errors') {
          toast(`Imported from ${hState.selectedSource?.name || 'source'} with some skipped items.`, {
            source: hState.selectedSource?.kind,
            iconSymbol: hState.selectedSource?.iconId,
          });
        } else {
          toast(`Imported from ${hState.selectedSource?.name || 'source'}.`, {
            source: hState.selectedSource?.kind,
            iconSymbol: hState.selectedSource?.iconId,
          });
        }
        loadSourcesAndProgress();
        if (hState.report.switchedToOctoMode) onModeSwitched('Octo');
        return hState.report;
      } catch (err) {
        setHubError(err?.message || 'Could not reach Octo.');
        return null;
      } finally {
        if (btn) btn.disabled = false;
        if (statusEl) statusEl.textContent = '';
      }
    }

    hubEl.addEventListener('click', (ev) => {
      const secretToggle = ev.target.closest('.mig-secret-toggle[data-target]');
      if (secretToggle) {
        const target = doc.getElementById(secretToggle.getAttribute('data-target'));
        if (target) {
          const showing = target.type === 'text';
          target.type = showing ? 'password' : 'text';
          secretToggle.textContent = showing ? 'Show' : 'Hide';
          secretToggle.setAttribute('aria-pressed', String(!showing));
        }
        return;
      }
      const pick = ev.target.closest('[data-pick-source]');
      if (pick) {
        const src = hState.sources.find((s) => s.kind === pick.dataset.pickSource);
        if (src) openSourceStep2(src);
        return;
      }
      const modeBtn = ev.target.closest('[data-umig-mode]');
      if (modeBtn) {
        hState.inputMode = modeBtn.dataset.umigMode;
        renderStep2();
        return;
      }
      const fillDb = ev.target.closest('[data-fill-db]');
      if (fillDb) {
        const inp = doc.getElementById('umig-db-path');
        if (inp) inp.value = fillDb.dataset.fillDb;
        return;
      }
      const rmFile = ev.target.closest('[data-rm-file]');
      if (rmFile) {
        hState.uploadedFiles.splice(Number(rmFile.dataset.rmFile), 1);
        renderFileChips();
        return;
      }
      const onboardBtn = ev.target.closest('[data-onboard-choice]');
      if (onboardBtn) {
        hState.acquireMissing = onboardBtn.dataset.onboardChoice === 'hybrid-acquire';
        hState.hybridStream = true;
        step3El.querySelectorAll('[data-onboard-choice]').forEach((b) => {
          b.classList.toggle('is-selected', b === onboardBtn);
        });
        return;
      }
      if (ev.target.closest('#umig-back-1') || ev.target.closest('#umig-cancel-2') || ev.target.closest('#umig-import-another')) {
        returnToSourcePicker();
        return;
      }
      if (ev.target.closest('#umig-change-input') || ev.target.closest('#umig-back-2')) {
        setHubError('');
        hState.preview = null;
        hState.hadWalWarning = false;
        setHubStep(2);
        return;
      }
      if (ev.target.closest('#umig-wal-reinspect-btn')) {
        runUniversalInspect();
        return;
      }
      const csvBtn = ev.target.closest('[data-umig-csv-job]');
      if (csvBtn) {
        downloadUnmatchedCsv(csvBtn.dataset.umigCsvJob, csvBtn);
        return;
      }
      if (ev.target.closest('#umig-test-conn')) {
        runUniversalTestConnection();
        return;
      }
      if (ev.target.closest('#umig-scan-btn')) {
        runUniversalInspect();
        return;
      }
      if (ev.target.closest('#umig-run-btn')) {
        runUniversalCommit();
      }
    });

    async function downloadUnmatchedCsv(jobId, btn) {
      if (!jobId) return;
      if (btn) btn.disabled = true;
      try {
        const res = await api(`/api/admin/migration/jobs/${encodeURIComponent(jobId)}/unmatched.csv`);
        if (!res.ok) {
          toast(await readErrorMessage(res, 'Unmatched CSV expired or was not found.'));
          return;
        }
        const csvText = await res.text();
        if (typeof Blob !== 'undefined' && typeof URL !== 'undefined' && URL.createObjectURL) {
          const blob = new Blob([csvText], { type: 'text/csv;charset=utf-8' });
          const url = URL.createObjectURL(blob);
          const a = doc.createElement('a');
          a.href = url;
          a.download = 'octo-unmatched-tracks.csv';
          doc.body?.appendChild(a);
          a.click();
          a.remove();
          URL.revokeObjectURL(url);
        }
      } catch (err) {
        toast(err?.message || 'Could not download unmatched.csv.');
      } finally {
        if (btn) btn.disabled = false;
      }
    }

    function updateMatchReviewCounts() {
      const p = hState.preview;
      if (!p || !step3El) return;
      const ms = p.matchSummary || {};
      const resolvedOverrides = Array.from(step3El.querySelectorAll('[data-umig-override]'))
        .filter((sel) => (sel.value || '').trim().length > 0).length;
      const baseNotOwned = Number(ms.unmatched || 0) + Number(ms.ambiguous || 0);
      const remaining = Math.max(0, baseNotOwned - resolvedOverrides);
      const matched = Number(ms.matchedTotal || 0) + resolvedOverrides;
      const estHours = Math.max(1, Math.ceil(remaining / Math.max(1, p.tricklePerHour || 12)));

      const matchedBadge = doc.getElementById('umig-matched-badge');
      if (matchedBadge) {
        matchedBadge.classList?.toggle?.('ok', matched > 0);
        matchedBadge.textContent = p.onboardingMode === 'streaming_zero_local' && matched === 0
          ? `Zero-Wait ready · ${fmtNum(ms.total)} tracks`
          : `Matched ${fmtNum(matched)} / ${fmtNum(ms.total)} in ${fmtNum(ms.elapsedMs)} ms`;
      }
      const notOwnedBadge = doc.getElementById('umig-not-owned-badge');
      if (notOwnedBadge) {
        notOwnedBadge.hidden = remaining === 0;
        notOwnedBadge.textContent = `${fmtNum(remaining)} streaming / missing`;
      }
      const acquireTitle = doc.getElementById('umig-acquire-title');
      if (acquireTitle) {
        acquireTitle.textContent = `Curate & acquire the missing diff (${fmtNum(remaining)} tracks)`;
      }
      const reassureText = doc.getElementById('umig-reassure-text');
      if (reassureText) {
        reassureText.textContent = remaining === 0
          ? `All ${fmtNum(matched)} tracks now bind straight to your owned files.`
          : `All ${fmtNum(matched)} local songs bind straight to your owned files. The remaining ${fmtNum(remaining)} tracks stay playable via YouTube so your playlists have zero empty holes.`;
      }
      const onboardDesc = doc.getElementById('umig-onboard-acquire-desc');
      if (onboardDesc) {
        onboardDesc.textContent = `Play everything today via YouTube while Octo gently acquires all ${fmtNum(remaining)} tracks (~${estHours}h at ${p.tricklePerHour}/hr) and upgrades each entry to local FLAC in place.`;
      }
    }

    hubEl.addEventListener('change', (ev) => {
      if (ev.target?.id === 'umig-file-input') {
        addBrowserFiles(ev.target.files);
        ev.target.value = '';
        return;
      }
      if (ev.target?.id === 'umig-step2-target-user' || ev.target?.id === 'umig-target-user') {
        hState.targetUser = ev.target.value || '';
        return;
      }
      if (ev.target?.matches?.('[data-umig-override]') || ev.target?.dataset?.umigOverride !== undefined) {
        updateMatchReviewCounts();
      }
    });

    hubEl.addEventListener('dragover', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) {
        ev.preventDefault();
        dz.classList.add('is-dragover');
      }
    });
    hubEl.addEventListener('dragleave', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) dz.classList.remove('is-dragover');
    });
    hubEl.addEventListener('drop', (ev) => {
      const dz = ev.target.closest?.('#umig-dropzone');
      if (dz) {
        ev.preventDefault();
        dz.classList.remove('is-dragover');
        addBrowserFiles(ev.dataTransfer?.files);
      }
    });

    function returnToSourcePicker() {
      setHubError('');
      hState.preview = null;
      hState.report = null;
      hState.uploadedFiles = [];
      hState.selectedSource = null;
      hState.hadWalWarning = false;
      if (navCardEl) navCardEl.hidden = true;
      hubEl.hidden = false;
      setHubStep(1);
    }

    backToHubBtn?.addEventListener('click', () => {
      returnToSourcePicker();
    });

    reconcileBtn?.addEventListener('click', async () => {
      reconcileBtn.disabled = true;
      try {
        const res = await api('/api/admin/migration/reconcile', { method: 'POST' });
        if (!res.ok) {
          toast(await readErrorMessage(res, 'Could not check library for upgraded files.'));
          return;
        }
        const data = await res.json();
        renderHybridStrip(data.hybrid);
        toast(
          data.upgraded > 0
            ? `Upgraded ${data.upgraded} streaming ${data.upgraded === 1 ? 'track' : 'tracks'} to owned local files.`
            : 'Checked library: all landed files are already up to date.',
          { source: 'octo' },
        );
      } catch (err) {
        toast(err?.message || 'Could not reach Octo to check library.');
      } finally {
        reconcileBtn.disabled = false;
      }
    });

    renderSourcePicker();
    setHubStep(1);
    loadSourcesAndProgress();

    return {
      getHubState: () => ({ ...hState }),
      openSourceStep2,
      returnToSourcePicker,
      runUniversalInspect,
      runUniversalCommit,
      updateMatchReviewCounts,
      refresh: loadSourcesAndProgress,
      setHubStep,
    };
  }

  root.OctoMigration = {
    DEFAULT_SOURCES,
    buildPayload,
    classifyMigrationWarnings,
    renderPauseServerHelpMarkup,
    summarizePreviewKpis,
    summarizeReportKpis,
    summarizeUniversalPreviewKpis,
    summarizeUniversalReportKpis,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
