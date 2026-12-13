// Users & API keys management page for Octo's admin UI.
// Talks to /api/admin/accounts/*, renders account rows, summary counters,
// create/edit/password/API-key modals, and enforces last-admin guards in the UI.
(function (root) {
  'use strict';

  const API = '/api/admin/accounts';
  const LIBRARIES_API = '/api/admin/libraries';
  const MIN_PASSWORD_LEN = 8;
  const NO_ANSWER = 'Octo did not answer. Try again in a moment.';

  const DEFAULT_ROLES = {
    downloadRole: true,
    uploadRole: false,
    playlistRole: true,
    coverArtRole: true,
    commentRole: false,
    podcastRole: false,
    streamRole: true,
    jukeboxRole: false,
    shareRole: true,
    videoConversionRole: false,
    scrobblingEnabled: true,
    maxBitRate: 0,
  };

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function formatUtc(iso) {
    if (!iso) return 'Never';
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return String(iso);
    try {
      return date.toLocaleString(undefined, {
        year: 'numeric',
        month: 'short',
        day: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
      });
    } catch {
      return date.toISOString();
    }
  }

  function initials(user) {
    const label = (user?.displayName || user?.username || '?').trim();
    const parts = label.split(/\s+/).filter(Boolean);
    if (parts.length >= 2) return `${parts[0][0]}${parts[1][0]}`.toUpperCase();
    return label.slice(0, 2).toUpperCase();
  }

  function plural(count, singular, pluralWord = `${singular}s`) {
    return `${count} ${count === 1 ? singular : pluralWord}`;
  }

  function countActiveAdmins(users) {
    return (Array.isArray(users) ? users : []).filter(u => u.isAdmin && !u.disabled).length;
  }

  function isLastActiveAdmin(user, users) {
    return Boolean(user?.isAdmin && !user?.disabled && countActiveAdmins(users) <= 1);
  }

  function validatePasswordPair(pass, confirm) {
    const p = String(pass ?? '');
    const c = String(confirm ?? '');
    if (!p) return { ok: false, state: 'idle', message: `Use at least ${MIN_PASSWORD_LEN} characters.` };
    if (p.length < MIN_PASSWORD_LEN) {
      const left = MIN_PASSWORD_LEN - p.length;
      return {
        ok: false,
        state: 'warn',
        message: `${left} more ${left === 1 ? 'character' : 'characters'} needed (minimum ${MIN_PASSWORD_LEN}).`,
      };
    }
    if (!c) return { ok: false, state: 'idle', message: 'Confirm the password to continue.' };
    if (p !== c) return { ok: false, state: 'warn', message: 'Passwords do not match.' };
    return { ok: true, state: 'ok', message: 'Password looks good.' };
  }

  function renderModeBanner(payload) {
    if (!payload) return { html: '', warn: false };
    const mode = payload.serverMode || 'navidrome';
    const users = Array.isArray(payload.users) ? payload.users : [];
    if (mode === 'octo' && users.length === 0) {
      return {
        warn: true,
        html: '<div class="users-mode-banner-text">'
          + '<svg class="icon" aria-hidden="true"><use href="#i-warning-circle-fill"/></svg>'
          + '<span><strong>No owner account yet.</strong> Create your first Octo administrator account so apps and this dashboard can sign in.</span>'
          + '</div>'
          + '<button type="button" class="btn btn-primary btn-sm" data-users-action="open-create">Create owner account</button>',
      };
    }
    if (mode === 'navidrome') {
      return {
        warn: false,
        html: '<div class="users-mode-banner-text">'
          + '<svg class="icon" aria-hidden="true"><use href="#i-info-fill"/></svg>'
          + '<span>Octo is currently running in <strong>Navidrome mode</strong>. Accounts created here are saved in Octo\'s encrypted store and are ready whenever you switch to Octo mode.</span>'
          + '</div>',
      };
    }
    return { html: '', warn: false };
  }

  function renderStats(users) {
    const list = Array.isArray(users) ? users : [];
    const total = list.length;
    const admins = countActiveAdmins(list);
    const keys = list.reduce((sum, u) => sum + (Number(u.apiKeyCount) || 0), 0);
    return '<div class="users-stat"><span class="users-stat-label">Total accounts</span>'
      + `<span class="users-stat-value">${esc(total)}</span></div>`
      + '<div class="users-stat"><span class="users-stat-label">Active admins</span>'
      + `<span class="users-stat-value">${esc(admins)}</span></div>`
      + '<div class="users-stat"><span class="users-stat-label">Active API keys</span>'
      + `<span class="users-stat-value">${esc(keys)}</span></div>`;
  }

  function libraryList(libs) {
    return Array.isArray(libs?.libraries) ? libs.libraries : [];
  }

  function libraryWords(user, libs) {
    const all = libraryList(libs);
    if (all.length < 2) return '';
    if (user?.isAdmin) return 'Every library';
    const ids = Array.isArray(user?.libraryIds) ? user.libraryIds.map(Number) : [];
    const names = all.filter(lib => ids.includes(Number(lib.id))).map(lib => lib.name);
    if (!names.length) return 'No libraries';
    if (names.length === all.length) return 'Every library';
    return names.length === 1 ? `Library: ${names[0]}` : `Libraries: ${names.join(', ')}`;
  }

  function renderLibraryPicker(opts) {
    const all = libraryList(opts?.libs);
    if (all.length < 2) return '';
    const head = '<div class="users-libs-head"><span class="users-switch-title">Libraries</span>';
    if (opts.isAdmin) {
      return `${head}<span class="users-switch-desc">Admins can play every library.</span></div>`;
    }
    if (opts.family) {
      const names = all.filter(lib => (opts.chosen || []).map(Number).includes(Number(lib.id))).map(lib => lib.name);
      return `${head}<span class="users-switch-desc">${esc(opts.username || 'This person')} is in your Family, so their libraries are set on the Family page.</span></div>`
        + `<div class="users-libs-now">${esc(names.join(', ') || 'No libraries')}</div>`;
    }
    const chosen = (opts.chosen || []).map(Number);
    const boxes = all.map(lib => {
      const kind = lib.kind === 'main' ? 'Music folder' : lib.kind === 'member' ? (lib.owner ? `Family: ${lib.owner}` : 'Family') : '';
      return '<label class="users-lib-check">'
        + `<input type="checkbox" data-lib-pick="${esc(lib.id)}"${chosen.includes(Number(lib.id)) ? ' checked' : ''} />`
        + `<span class="users-lib-name">${esc(lib.name)}</span>`
        + (kind ? `<span class="users-lib-kind">${esc(kind)}</span>` : '')
        + '</label>';
    }).join('');
    return `${head}<span class="users-switch-desc">What this person sees in their apps. Pick at least one.</span></div>`
      + `<div class="users-libs-grid">${boxes}</div>`;
  }

  function renderUsersList(users, libs, familyUserIds = []) {
    const list = Array.isArray(users) ? users : [];
    if (!list.length) {
      return '<div class="users-empty">'
        + '<div class="users-empty-title">No Octo accounts yet</div>'
        + '<div>Add an account to sign in from Subsonic apps, generate OpenSubsonic API keys, or manage this server in Octo mode.</div>'
        + '<button type="button" class="btn btn-primary btn-sm" data-users-action="open-create">Create first user</button>'
        + '</div>';
    }
    const rows = list.map(user => {
      const display = (user.displayName || '').trim() || user.username;
      const lastAdmin = isLastActiveAdmin(user, list);
      const familyPill = familyUserIds.includes(user.id) ? '<span class="users-pill">Family</span>' : '';
      const rolePill = user.isAdmin
        ? `<span class="users-pill admin">Admin</span>${familyPill}`
        : familyPill || '<span class="users-pill">Listener</span>';
      const disabledPill = user.disabled
        ? '<span class="users-pill disabled">Disabled</span>'
        : '';
      const emailPart = user.email ? `<span>${esc(user.email)}</span>` : '';
      const keyPart = plural(Number(user.apiKeyCount) || 0, 'API key');
      const loginPart = user.lastLoginUtc ? `Last sign-in ${formatUtc(user.lastLoginUtc)}` : 'Never signed in';
      const libWords = libraryWords(user, libs);
      const libPart = libWords ? `<span class="users-libs-meta">${esc(libWords)}</span>` : '';
      const deleteTitle = lastAdmin ? ' title="Cannot delete the last active administrator"' : '';

      return `<li class="users-row${user.disabled ? ' is-disabled' : ''}" data-user-id="${esc(user.id)}">`
        + '<div class="users-identity">'
        + `<span class="users-avatar${user.isAdmin ? ' is-admin' : ''}" aria-hidden="true">${esc(initials(user))}</span>`
        + '<div class="users-who">'
        + '<div class="users-name-line">'
        + `<span class="users-display-name">${esc(display)}</span>`
        + `<span class="users-handle">@${esc(user.username)}</span>`
        + rolePill
        + disabledPill
        + '</div>'
        + `<div class="users-meta-line">${emailPart}${libPart}<span>${esc(keyPart)}</span><span>${esc(loginPart)}</span></div>`
        + '</div>'
        + '</div>'
        + '<div class="users-row-actions">'
        + `<button type="button" class="btn btn-ghost btn-sm" data-users-action="edit" data-user-id="${esc(user.id)}">Edit</button>`
        + `<button type="button" class="btn btn-ghost btn-sm" data-users-action="keys" data-user-id="${esc(user.id)}">API keys</button>`
        + `<button type="button" class="btn btn-ghost btn-sm" data-users-action="password" data-user-id="${esc(user.id)}">Password</button>`
        + `<button type="button" class="btn btn-ghost btn-danger btn-sm" data-users-action="delete" data-user-id="${esc(user.id)}"${lastAdmin ? ' disabled' : ''}${deleteTitle}>Delete</button>`
        + '</div>'
        + '</li>';
    }).join('');
    return `<ul class="users-list">${rows}</ul>`;
  }

  function renderApiKeysList(keys) {
    const list = Array.isArray(keys) ? keys : [];
    if (!list.length) {
      return '<div class="users-key-empty">No API keys created for this user yet.</div>';
    }
    const items = list.map(k => {
      const revoked = Boolean(k.revokedUtc);
      const meta = revoked
        ? `${k.keyPrefix}… · Revoked ${formatUtc(k.revokedUtc)}`
        : `${k.keyPrefix}… · Created ${formatUtc(k.createdUtc)}${k.lastUsedUtc ? ` · Last used ${formatUtc(k.lastUsedUtc)}` : ' · Never used'}`;
      return `<li class="users-key-row${revoked ? ' revoked' : ''}">`
        + '<div class="users-key-main">'
        + `<span class="users-key-label">${esc(k.label || 'API key')}</span>`
        + `<span class="users-key-meta">${esc(meta)}</span>`
        + '</div>'
        + (revoked
          ? '<span class="users-pill disabled">Revoked</span>'
          : `<button type="button" class="btn btn-ghost btn-danger btn-sm" data-key-revoke="${esc(k.id)}">Revoke</button>`)
        + '</li>';
    }).join('');
    return `<ul class="users-key-list">${items}</ul>`;
  }

  function mount(deps) {
    const doc = deps.document;
    const byId = id => doc.getElementById(id);

    let payload = { serverMode: 'navidrome', needsBootstrap: false, users: [] };
    let libs = null;
    let editingUserId = null;
    let passwordUserId = null;
    let keysUserId = null;
    let currentKeys = [];
    let revealedKey = null;
    let openId = null;
    let openedFrom = null;

    function findUser(id) {
      return (payload.users || []).find(u => u.id === id) || null;
    }

    function setAppInert(on) {
      const app = doc.querySelector('.app');
      if (app) app.inert = on;
    }

    // Heard on the whole page: a button switched off while it sends drops the keyboard there. A new
    // API key on screen is never shown again, so only Done puts it away.
    function onKey(event) {
      if (event.key !== 'Escape' || event.defaultPrevented || revealedKey) return;
      event.preventDefault?.();
      closeModal(openId);
    }

    // The button in the list as it is now: a save draws the list again.
    function listButton(btn) {
      if (!btn || btn.isConnected !== false) return btn;
      const { usersAction, userId } = btn.dataset;
      return Array.from(byId('users-list-root')?.querySelectorAll?.('[data-users-action]') || [])
        .find(now => now.dataset.usersAction === usersAction && now.dataset.userId === userId) || null;
    }

    function openModal(id) {
      const modal = byId(id);
      if (!modal) return;
      openedFrom = doc.activeElement?.dataset?.usersAction || doc.activeElement?.id ? doc.activeElement : null;
      if (!openId) doc.addEventListener?.('keydown', onKey);
      openId = id;
      setAppInert(true);
      modal.hidden = false;
      const firstInput = modal.querySelector('input:not([disabled]):not([type="hidden"])');
      firstInput?.focus?.();
    }

    function closeModal(id) {
      const modal = byId(id);
      if (!modal) return;
      modal.hidden = true;
      setAppInert(false);
      if (openId) doc.removeEventListener?.('keydown', onKey);
      openId = null;
      listButton(openedFrom)?.focus?.({ preventScroll: true });
    }

    function draw() {
      const bannerEl = byId('users-mode-banner');
      if (bannerEl) {
        const banner = renderModeBanner(payload);
        bannerEl.innerHTML = banner.html;
        bannerEl.className = `users-mode-banner${banner.warn ? ' warn' : ''}`;
        bannerEl.hidden = !banner.html;
      }
      const statsEl = byId('users-stats');
      if (statsEl) statsEl.innerHTML = renderStats(payload.users);

      const listEl = byId('users-list-root');
      const onList = listEl?.contains?.(doc.activeElement) ? doc.activeElement : null;
      if (listEl) listEl.innerHTML = renderUsersList(payload.users, libs, payload.familyUserIds || []);
      if (onList) (listButton(onList) || byId('users-add-btn'))?.focus?.({ preventScroll: true });
    }

    async function loadLibraries() {
      try {
        const r = await deps.api(LIBRARIES_API, { cache: 'no-store' });
        libs = r?.ok ? await r.json() : null;
      } catch {
        libs = null;
      }
    }

    async function refresh() {
      try {
        const [r] = await Promise.all([deps.api(API, { cache: 'no-store' }), loadLibraries()]);
        if (!r?.ok) return payload;
        payload = await r.json();
        draw();
        return payload;
      } catch {
        return payload;
      }
    }

    function isFamily(user) {
      return Boolean(user && (payload.familyUserIds || []).includes(user.id));
    }

    function pickerChosen() {
      return Array.from(doc.querySelectorAll('#ue-libs-section input[data-lib-pick]'))
        .filter(box => box.checked)
        .map(box => Number(box.dataset.libPick));
    }

    function drawLibraryPicker(chosen) {
      const section = byId('ue-libs-section');
      if (!section) return;
      const user = editingUserId ? findUser(editingUserId) : null;
      const html = renderLibraryPicker({
        libs,
        chosen,
        isAdmin: Boolean(byId('ue-is-admin')?.checked),
        family: isFamily(user),
        username: user?.username,
      });
      section.innerHTML = html;
      section.hidden = !html;
    }

    function pickerSends() {
      const section = byId('ue-libs-section');
      if (!section || section.hidden || !section.querySelector('input[data-lib-pick]')) return false;
      return !byId('ue-is-admin')?.checked;
    }

    function readRolesFromForm() {
      const checked = id => Boolean(byId(id)?.checked);
      const bitrate = Math.max(0, parseInt(byId('ue-max-bitrate')?.value || '0', 10) || 0);
      return {
        streamRole: checked('ue-role-stream'),
        downloadRole: checked('ue-role-download'),
        playlistRole: checked('ue-role-playlist'),
        shareRole: checked('ue-role-share'),
        scrobblingEnabled: checked('ue-role-scrobble'),
        coverArtRole: checked('ue-role-cover'),
        jukeboxRole: checked('ue-role-jukebox'),
        podcastRole: checked('ue-role-podcast'),
        uploadRole: checked('ue-role-upload'),
        commentRole: checked('ue-role-comment'),
        videoConversionRole: false,
        maxBitRate: bitrate,
      };
    }

    function fillRolesInForm(roles) {
      const r = { ...DEFAULT_ROLES, ...(roles || {}) };
      const set = (id, val) => { const el = byId(id); if (el) el.checked = Boolean(val); };
      set('ue-role-stream', r.streamRole);
      set('ue-role-download', r.downloadRole);
      set('ue-role-playlist', r.playlistRole);
      set('ue-role-share', r.shareRole);
      set('ue-role-scrobble', r.scrobblingEnabled);
      set('ue-role-cover', r.coverArtRole);
      set('ue-role-jukebox', r.jukeboxRole);
      set('ue-role-podcast', r.podcastRole);
      set('ue-role-upload', r.uploadRole);
      set('ue-role-comment', r.commentRole);
      const bitrateEl = byId('ue-max-bitrate');
      if (bitrateEl) bitrateEl.value = String(Number(r.maxBitRate) || 0);
    }

    function syncCreatePasswordHint() {
      if (editingUserId) return;
      const check = validatePasswordPair(byId('ue-pass')?.value, byId('ue-pass-confirm')?.value);
      const hint = byId('ue-pass-hint');
      if (hint) {
        hint.textContent = check.message;
        hint.className = `users-hint${check.state === 'ok' ? ' ok' : check.state === 'warn' ? ' warn' : ''}`;
      }
    }

    function openCreateModal() {
      editingUserId = null;
      const title = byId('ue-title');
      if (title) title.textContent = 'Create user';
      const saveBtn = byId('ue-submit');
      if (saveBtn) saveBtn.textContent = 'Create user';
      const userEl = byId('ue-username');
      if (userEl) { userEl.value = ''; userEl.disabled = false; }
      if (byId('ue-display-name')) byId('ue-display-name').value = '';
      if (byId('ue-email')) byId('ue-email').value = '';
      if (byId('ue-pass')) byId('ue-pass').value = '';
      if (byId('ue-pass-confirm')) byId('ue-pass-confirm').value = '';
      if (byId('ue-pass-section')) byId('ue-pass-section').hidden = false;
      if (byId('ue-disabled-row')) byId('ue-disabled-row').hidden = true;
      const adminEl = byId('ue-is-admin');
      if (adminEl) {
        adminEl.checked = (payload.users || []).length === 0;
        adminEl.disabled = false;
      }
      if (byId('ue-admin-note')) byId('ue-admin-note').textContent = 'Can sign in to this dashboard, manage users, and run library actions.';
      if (byId('ue-error')) byId('ue-error').textContent = '';
      fillRolesInForm(DEFAULT_ROLES);
      drawLibraryPicker(libs?.sharedIds || []);
      syncCreatePasswordHint();
      openModal('user-editor-modal');
    }

    function openEditModal(userId) {
      const user = findUser(userId);
      if (!user) return;
      editingUserId = user.id;
      const lastAdmin = isLastActiveAdmin(user, payload.users);
      const title = byId('ue-title');
      if (title) title.textContent = `Edit ${user.username}`;
      const saveBtn = byId('ue-submit');
      if (saveBtn) saveBtn.textContent = 'Save changes';
      const userEl = byId('ue-username');
      if (userEl) { userEl.value = user.username; userEl.disabled = true; }
      if (byId('ue-display-name')) byId('ue-display-name').value = user.displayName || '';
      if (byId('ue-email')) byId('ue-email').value = user.email || '';
      if (byId('ue-pass-section')) byId('ue-pass-section').hidden = true;
      if (byId('ue-disabled-row')) byId('ue-disabled-row').hidden = false;
      const adminEl = byId('ue-is-admin');
      if (adminEl) {
        adminEl.checked = Boolean(user.isAdmin);
        adminEl.disabled = lastAdmin;
      }
      const disabledEl = byId('ue-disabled');
      if (disabledEl) {
        disabledEl.checked = Boolean(user.disabled);
        disabledEl.disabled = lastAdmin;
      }
      if (byId('ue-admin-note')) {
        byId('ue-admin-note').textContent = lastAdmin
          ? 'This is the last active administrator and cannot be demoted or disabled.'
          : 'Can sign in to this dashboard, manage users, and run library actions.';
      }
      if (byId('ue-error')) byId('ue-error').textContent = '';
      fillRolesInForm(user.roles);
      drawLibraryPicker(user.libraryIds || []);
      openModal('user-editor-modal');
    }

    async function handleEditorSubmit(event) {
      event?.preventDefault();
      const errEl = byId('ue-error');
      if (errEl) errEl.textContent = '';
      const saveBtn = byId('ue-submit');
      const sendsLibraries = pickerSends();
      const libraryIds = sendsLibraries ? pickerChosen() : null;
      if (sendsLibraries && !libraryIds.length) {
        if (errEl) errEl.textContent = 'Pick at least one library this person can play.';
        return;
      }
      const withLibraries = body => (libraryIds ? { ...body, libraryIds } : body);
      if (saveBtn) saveBtn.disabled = true;

      try {
        if (!editingUserId) {
          const username = (byId('ue-username')?.value || '').trim();
          const pass = byId('ue-pass')?.value || '';
          const confirm = byId('ue-pass-confirm')?.value || '';
          if (!username) {
            if (errEl) errEl.textContent = 'Username is required.';
            return;
          }
          const check = validatePasswordPair(pass, confirm);
          if (!check.ok) {
            if (errEl) errEl.textContent = check.message;
            return;
          }
          const r = await deps.api(API, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(withLibraries({
              username,
              password: pass,
              displayName: (byId('ue-display-name')?.value || '').trim(),
              email: (byId('ue-email')?.value || '').trim(),
              isAdmin: Boolean(byId('ue-is-admin')?.checked),
              roles: readRolesFromForm(),
            })),
          });
          const data = r ? await r.json().catch(() => ({})) : {};
          if (!r?.ok) {
            if (errEl) errEl.textContent = data.error || NO_ANSWER;
            return;
          }
          closeModal('user-editor-modal');
          deps.toast?.(`Created account ${data.user?.username || username}.`, 'ok');
          await refresh();
        } else {
          const r = await deps.api(`${API}/${encodeURIComponent(editingUserId)}`, {
            method: 'PUT',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(withLibraries({
              displayName: (byId('ue-display-name')?.value || '').trim(),
              email: (byId('ue-email')?.value || '').trim(),
              isAdmin: Boolean(byId('ue-is-admin')?.checked),
              disabled: Boolean(byId('ue-disabled')?.checked),
              roles: readRolesFromForm(),
            })),
          });
          const data = r ? await r.json().catch(() => ({})) : {};
          if (!r?.ok) {
            if (errEl) errEl.textContent = data.error || NO_ANSWER;
            return;
          }
          closeModal('user-editor-modal');
          deps.toast?.(`Updated ${data.user?.username || 'account'}.`, 'ok');
          await refresh();
        }
      } catch {
        if (errEl) errEl.textContent = NO_ANSWER;
      } finally {
        if (saveBtn) saveBtn.disabled = false;
      }
    }

    function openPasswordModal(userId) {
      const user = findUser(userId);
      if (!user) return;
      passwordUserId = user.id;
      if (byId('up-title')) byId('up-title').textContent = `Reset password for ${user.username}`;
      if (byId('up-pass')) byId('up-pass').value = '';
      if (byId('up-confirm')) byId('up-confirm').value = '';
      if (byId('up-error')) byId('up-error').textContent = '';
      syncResetPasswordHint();
      openModal('user-password-modal');
    }

    function syncResetPasswordHint() {
      const check = validatePasswordPair(byId('up-pass')?.value, byId('up-confirm')?.value);
      const hint = byId('up-hint');
      if (hint) {
        hint.textContent = check.message;
        hint.className = `users-hint${check.state === 'ok' ? ' ok' : check.state === 'warn' ? ' warn' : ''}`;
      }
      const btn = byId('up-submit');
      if (btn) btn.disabled = !check.ok;
    }

    async function handlePasswordSubmit(event) {
      event?.preventDefault();
      if (!passwordUserId) return;
      const errEl = byId('up-error');
      if (errEl) errEl.textContent = '';
      const pass = byId('up-pass')?.value || '';
      const confirm = byId('up-confirm')?.value || '';
      const check = validatePasswordPair(pass, confirm);
      if (!check.ok) {
        if (errEl) errEl.textContent = check.message;
        return;
      }
      const btn = byId('up-submit');
      if (btn) btn.disabled = true;
      try {
        const r = await deps.api(`${API}/${encodeURIComponent(passwordUserId)}/password`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ password: pass }),
        });
        const data = r ? await r.json().catch(() => ({})) : {};
        if (!r?.ok) {
          if (errEl) errEl.textContent = data.error || NO_ANSWER;
          return;
        }
        closeModal('user-password-modal');
        deps.toast?.('Password updated and existing sessions signed out.', 'ok');
      } catch {
        if (errEl) errEl.textContent = NO_ANSWER;
      } finally {
        if (btn) btn.disabled = false;
      }
    }

    async function handleDeleteUser(userId) {
      const user = findUser(userId);
      if (!user || isLastActiveAdmin(user, payload.users)) return;
      if (typeof deps.confirm === 'function') {
        const ok = await deps.confirm(
          `Delete ${user.username}?`,
          'This removes the account and revokes all of its API keys and active sessions. This cannot be undone.',
          'Delete account',
          true
        );
        if (!ok) return;
      }
      try {
        const r = await deps.api(`${API}/${encodeURIComponent(user.id)}`, { method: 'DELETE' });
        const data = r ? await r.json().catch(() => ({})) : {};
        if (!r?.ok) {
          deps.toast?.(data.error || NO_ANSWER, 'error');
          return;
        }
        deps.toast?.(`Deleted ${user.username}.`, 'ok');
        await refresh();
      } catch {
        deps.toast?.(NO_ANSWER, 'error');
      }
    }

    function drawKeysModal() {
      const reveal = byId('uk-reveal');
      if (reveal) {
        if (revealedKey) {
          reveal.hidden = false;
          reveal.innerHTML = '<div class="users-key-reveal-head">New API key created</div>'
            + '<div class="users-key-reveal-box">'
            + `<code id="uk-raw-code">${esc(revealedKey.rawKey)}</code>`
            + '<button type="button" class="btn btn-ghost btn-sm" data-key-copy="1">Copy</button>'
            + '</div>'
            + '<div class="users-hint">Copy this key now. Octo only stores its hash and will never show it again.</div>';
        } else {
          reveal.hidden = true;
          reveal.innerHTML = '';
        }
      }
      const listEl = byId('uk-list');
      if (listEl) listEl.innerHTML = renderApiKeysList(currentKeys);
    }

    async function loadApiKeys(userId) {
      try {
        const r = await deps.api(`${API}/${encodeURIComponent(userId)}/api-keys`, { cache: 'no-store' });
        if (!r?.ok) return;
        const data = await r.json();
        currentKeys = Array.isArray(data.apiKeys) ? data.apiKeys : [];
        drawKeysModal();
      } catch { /* keep current */ }
    }

    async function openKeysModal(userId) {
      const user = findUser(userId);
      if (!user) return;
      keysUserId = user.id;
      currentKeys = [];
      revealedKey = null;
      if (byId('uk-title')) byId('uk-title').textContent = `API keys for ${user.username}`;
      if (byId('uk-label')) byId('uk-label').value = '';
      if (byId('uk-error')) byId('uk-error').textContent = '';
      drawKeysModal();
      openModal('user-keys-modal');
      await loadApiKeys(user.id);
    }

    async function handleCreateApiKey(event) {
      event?.preventDefault();
      if (!keysUserId) return;
      const errEl = byId('uk-error');
      if (errEl) errEl.textContent = '';
      const label = (byId('uk-label')?.value || '').trim();
      if (!label) {
        if (errEl) errEl.textContent = 'Enter a short label for this key (for example, Symfonium on phone).';
        return;
      }
      try {
        const r = await deps.api(`${API}/${encodeURIComponent(keysUserId)}/api-keys`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ label }),
        });
        const data = r ? await r.json().catch(() => ({})) : {};
        if (!r?.ok) {
          if (errEl) errEl.textContent = data.error || NO_ANSWER;
          return;
        }
        revealedKey = data.apiKey || null;
        if (byId('uk-label')) byId('uk-label').value = '';
        await loadApiKeys(keysUserId);
        await refresh();
      } catch {
        if (errEl) errEl.textContent = NO_ANSWER;
      }
    }

    async function handleRevokeApiKey(keyId) {
      if (!keysUserId || !keyId) return;
      try {
        const r = await deps.api(
          `${API}/${encodeURIComponent(keysUserId)}/api-keys/${encodeURIComponent(keyId)}`,
          { method: 'DELETE' }
        );
        if (!r?.ok) {
          deps.toast?.(NO_ANSWER, 'error');
          return;
        }
        deps.toast?.('API key revoked.', 'ok');
        await loadApiKeys(keysUserId);
        await refresh();
      } catch {
        deps.toast?.(NO_ANSWER, 'error');
      }
    }

    function wireSecretToggle(toggleId, inputId) {
      const btn = byId(toggleId);
      const input = byId(inputId);
      if (!btn || !input) return;
      btn.addEventListener('click', () => {
        const showing = input.type === 'text';
        input.type = showing ? 'password' : 'text';
        btn.textContent = showing ? 'Show' : 'Hide';
        btn.setAttribute('aria-pressed', showing ? 'false' : 'true');
      });
    }

    // Wire events once.
    wireSecretToggle('ue-pass-toggle', 'ue-pass');
    wireSecretToggle('ue-pass-confirm-toggle', 'ue-pass-confirm');
    wireSecretToggle('up-pass-toggle', 'up-pass');
    wireSecretToggle('up-confirm-toggle', 'up-confirm');

    byId('users-add-btn')?.addEventListener('click', openCreateModal);
    byId('users-refresh')?.addEventListener('click', () => refresh());
    byId('ue-pass')?.addEventListener('input', syncCreatePasswordHint);
    byId('ue-pass-confirm')?.addEventListener('input', syncCreatePasswordHint);
    byId('ue-form')?.addEventListener('submit', handleEditorSubmit);
    byId('ue-is-admin')?.addEventListener('change', () => {
      const user = editingUserId ? findUser(editingUserId) : null;
      const chosen = pickerChosen();
      drawLibraryPicker(chosen.length ? chosen : (user?.libraryIds || libs?.sharedIds || []));
    });
    byId('ue-cancel')?.addEventListener('click', () => closeModal('user-editor-modal'));

    byId('up-pass')?.addEventListener('input', syncResetPasswordHint);
    byId('up-confirm')?.addEventListener('input', syncResetPasswordHint);
    byId('up-form')?.addEventListener('submit', handlePasswordSubmit);
    byId('up-cancel')?.addEventListener('click', () => closeModal('user-password-modal'));

    byId('uk-form')?.addEventListener('submit', handleCreateApiKey);
    byId('uk-close')?.addEventListener('click', () => {
      revealedKey = null;
      closeModal('user-keys-modal');
    });

    const pane = doc.querySelector('section[data-pane="users"]');
    pane?.addEventListener('click', event => {
      const btn = event.target.closest?.('[data-users-action]');
      if (!btn) return;
      const action = btn.dataset.usersAction;
      const userId = btn.dataset.userId;
      if (action === 'open-create') openCreateModal();
      else if (action === 'edit') openEditModal(userId);
      else if (action === 'keys') openKeysModal(userId);
      else if (action === 'password') openPasswordModal(userId);
      else if (action === 'delete') handleDeleteUser(userId);
    });

    const keysModal = byId('user-keys-modal');
    keysModal?.addEventListener('click', async event => {
      const copyBtn = event.target.closest?.('[data-key-copy]');
      if (copyBtn && revealedKey?.rawKey) {
        try {
          await deps.copyText?.(revealedKey.rawKey);
          deps.toast?.('API key copied.', 'ok');
        } catch {
          deps.toast?.('Could not copy to clipboard.', 'error');
        }
        return;
      }
      const revokeBtn = event.target.closest?.('[data-key-revoke]');
      if (revokeBtn) {
        handleRevokeApiKey(revokeBtn.dataset.keyRevoke);
      }
    });

    return {
      refresh,
      openCreateModal,
      openEditModal,
      handleEditorSubmit,
      openPasswordModal,
      handlePasswordSubmit,
      handleDeleteUser,
      openKeysModal,
      handleCreateApiKey,
      handleRevokeApiKey,
      getState: () => ({ payload, libs, currentKeys, revealedKey }),
    };
  }

  root.OctoUsers = {
    DEFAULT_ROLES,
    esc,
    formatUtc,
    initials,
    countActiveAdmins,
    isLastActiveAdmin,
    validatePasswordPair,
    renderModeBanner,
    renderStats,
    renderUsersList,
    renderApiKeysList,
    libraryWords,
    renderLibraryPicker,
    mount,
  };
})(typeof window !== 'undefined' ? window : globalThis);
