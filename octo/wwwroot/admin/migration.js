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
      .map(
        (item) => `<div class="mig-kpi">
          <div class="mig-kpi-label">${esc(item.label)}</div>
          <div class="mig-kpi-val">${esc(item.value)}</div>
          <div class="mig-kpi-sub">${esc(item.sub)}</div>
        </div>`
      )
      .join('');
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

    const rootEl = doc.getElementById('navidrome-migration-section');
    if (!rootEl) return null;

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
    const reviewWarnList = doc.getElementById('mig-review-warn-list');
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
    };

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
        reviewBadgesEl.innerHTML = badges.join('');
      }
      if (reviewKpisEl) {
        reviewKpisEl.innerHTML = renderKpiTiles(summarizePreviewKpis(preview));
      }

      const warnings = Array.isArray(preview.warnings) ? preview.warnings : [];
      const needKey = !!preview.customPasswordKeyRequired;
      const needLfm = !!preview.needsLastFmKeys;
      const showWarnBox = needKey || needLfm || warnings.length > 0;
      if (reviewWarnBox) reviewWarnBox.hidden = !showWarnBox;
      if (reviewKeyWrap) {
        reviewKeyWrap.hidden = !needKey;
        if (needKey && reviewKeyInput && passwordKeyInput && !reviewKeyInput.value && passwordKeyInput.value) {
          reviewKeyInput.value = passwordKeyInput.value;
        }
      }
      if (reviewLfmWrap) reviewLfmWrap.hidden = !needLfm;
      if (reviewWarnList) {
        reviewWarnList.innerHTML = warnings.map((w) => `<li>${esc(w)}</li>`).join('');
        reviewWarnList.hidden = warnings.length === 0;
      }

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
        toast('Navidrome data imported into Octo.');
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
      setStep(1);
    });

    backBtn?.addEventListener('click', () => {
      setError('');
      setStep(1);
    });

    runBtn?.addEventListener('click', () => {
      runImport();
    });

    doneResetBtn?.addEventListener('click', () => {
      setError('');
      state.preview = null;
      state.report = null;
      setStep(1);
    });

    setStep(1);

    return {
      getState: () => ({ ...state }),
      runInspect,
      runImport,
      renderPreview,
      renderReport,
      setStep,
    };
  }

  root.OctoMigration = {
    buildPayload,
    summarizePreviewKpis,
    summarizeReportKpis,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
