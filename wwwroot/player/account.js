// Your account (#/account): who is signed in, self-service App API keys for mobile/desktop
// OpenSubsonic apps, SSO app-password setup, and standard password change.
(function (root) {
  'use strict';

  const MIN_LENGTH = 8;
  const TOO_MANY = /^Too many (sign-in|password) attempts/i;
  const ME_KEYS_API = '/api/auth/me/api-keys';
  const ME_PASSWORD_API = '/api/auth/me/password';

  const WORDS = Object.freeze({
    title: 'Your account',
    currentMissing: 'Type your current password.',
    currentWrong: "That isn't your current password.",
    tooShort: `Use at least ${MIN_LENGTH} characters.`,
    same: 'Pick a password different from the one you have now.',
    mismatch: "The two new passwords don't match.",
    editingOff: "This server doesn't let people change their own password. Ask the person who runs it.",
    noUsername: 'This browser is signed in with an API key and no username. Sign in with your username and password to change your password here.',
    changed: 'Password changed. You are still signed in here.',
    signInAgain: 'Password changed. Sign out and sign in again with the new one.',
    tooMany: 'Too many password attempts. Wait 15 minutes, then try again. Your password has not changed.',
    tooManyNavidrome: 'Too many password attempts. Wait a minute, then try again. Your password has not changed.',
    elsewhere: 'Apps and devices signed in with your old password will ask for the new one.',
    appPasswordSaved: 'App password saved. You can now sign in with your username and this password in Subsonic apps.',
  });

  function pagesKit() {
    return root.OctoPlayerPages;
  }

  function hexOf(text) {
    return Array.from(new TextEncoder().encode(String(text)), b => b.toString(16).padStart(2, '0')).join('');
  }

  // The form's problems, one line per field, or null when it can be sent
  function checkForm({ current = '', next = '', confirm = '' } = {}) {
    const problems = {};
    if (!current) problems.current = WORDS.currentMissing;
    if (next.length < MIN_LENGTH || !next.trim()) problems.next = WORDS.tooShort;
    else if (current && next === current) problems.next = WORDS.same;
    if (!problems.next && confirm !== next) problems.confirm = WORDS.mismatch;
    return Object.keys(problems).length ? problems : null;
  }

  function checkAppPasswordForm({ next = '', confirm = '' } = {}) {
    const problems = {};
    if (next.length < MIN_LENGTH || !next.trim()) problems.next = WORDS.tooShort;
    if (!problems.next && confirm !== next) problems.confirm = WORDS.mismatch;
    return Object.keys(problems).length ? problems : null;
  }

  async function readJson(res) {
    try {
      return await res.json();
    } catch {
      return null;
    }
  }

  function meAuthHeaders(session) {
    const headers = {};
    if (!session) return headers;
    if (session.mode === 'apiKey' && session.apiKey) {
      headers['X-Octo-Api-Key'] = session.apiKey;
    } else if (session.mode === 'token' && session.username && session.token && session.salt) {
      headers['X-Octo-User'] = session.username;
      headers['X-Octo-Token'] = session.token;
      headers['X-Octo-Salt'] = session.salt;
    }
    return headers;
  }

  async function fetchMeKeys(ctx) {
    if (typeof ctx.fetch !== 'function') return null;
    const headers = meAuthHeaders(ctx.client?.getSession?.());
    if (!Object.keys(headers).length) return null;
    try {
      const res = await ctx.fetch(ME_KEYS_API, { credentials: 'same-origin', headers });
      if (!res?.ok) return null;
      return await readJson(res);
    } catch {
      return null;
    }
  }

  function formatDate(iso) {
    if (!iso) return 'Never';
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return String(iso);
    try {
      return d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
    } catch {
      return String(iso).slice(0, 10);
    }
  }

  // Navidrome's web app flow: sign in with the current password, read the person's record,
  // and send it back with the new password, which Navidrome checks against the current one
  async function changeOnNavidrome(fetchImpl, { username, current, next }, deviceHeaders = {}) {
    const kit = pagesKit();
    const login = await fetchImpl('/auth/login', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { ...deviceHeaders, 'Content-Type': 'application/json' },
      body: JSON.stringify({ username, password: current }),
    });
    if (login.status === 401) return { ok: false, field: 'current', words: WORDS.currentWrong };
    if (login.status === 429) return { ok: false, words: WORDS.tooManyNavidrome };
    if (!login.ok) return { ok: false, words: kit.WORDS.noAnswer };
    const signedIn = await readJson(login);
    if (!signedIn?.id || !signedIn?.token) return { ok: false, words: kit.WORDS.noAnswer };
    const address = `/api/user/${encodeURIComponent(signedIn.id)}`;
    const auth = { 'X-ND-Authorization': `Bearer ${signedIn.token}` };
    const read = await fetchImpl(address, { credentials: 'same-origin', headers: auth });
    if (read.status === 403) return { ok: false, words: WORDS.editingOff };
    if (!read.ok) return { ok: false, words: kit.WORDS.noAnswer };
    const record = await readJson(read);
    if (!record) return { ok: false, words: kit.WORDS.noAnswer };
    const saved = await fetchImpl(address, {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { ...auth, 'Content-Type': 'application/json' },
      body: JSON.stringify({ ...record, changePassword: true, currentPassword: current, password: next }),
    });
    if (saved.ok) return { ok: true, via: 'navidrome' };
    if (saved.status === 403) return { ok: false, words: WORDS.editingOff };
    const refused = await readJson(saved);
    if (refused?.errors?.currentPassword) return { ok: false, field: 'current', words: WORDS.currentWrong };
    if (refused?.errors?.password) return { ok: false, field: 'next', words: WORDS.tooShort };
    return { ok: false, words: kit.WORDS.noAnswer };
  }

  // Changes the signed-in person's password and says how it went:
  // { ok, via: 'octo' | 'navidrome' } or { ok: false, field?, words }
  async function changePassword({ client, subsonic, fetchImpl, deviceHeaders = {} }, { username, current, next }) {
    const kit = pagesKit();
    const session = subsonic.buildAuthSession({ mode: 'token', username, password: current });
    try {
      await client.postForm('changePassword', { username, password: `enc:${hexOf(next)}` }, { customSession: session });
      return { ok: true, via: 'octo' };
    } catch (err) {
      if (err?.code === 40) return { ok: false, field: 'current', words: WORDS.currentWrong };
      if (TOO_MANY.test(String(err?.message || ''))) return { ok: false, words: WORDS.tooMany };
      if (kit.httpStatus(err) !== 501) return { ok: false, words: kit.errorWords(err) || kit.WORDS.noAnswer };
    }
    try {
      return await changeOnNavidrome(fetchImpl, { username, current, next }, deviceHeaders);
    } catch (err) {
      return { ok: false, words: kit.errorWords(err) || kit.WORDS.noAnswer };
    }
  }

  function fieldHtml(esc, { key, label, autocomplete, hint = '' }) {
    return `
      <label class="field acct-field">
        <span>${esc(label)}</span>
        <input type="password" name="${key}" autocomplete="${autocomplete}" spellcheck="false" aria-describedby="acct-${key}-note" />
        <span class="pp-hint${hint ? '' : ' is-empty'}" id="acct-${key}-note" data-acct-note="${key}" data-hint="${esc(hint)}">${esc(hint)}</span>
      </label>`;
  }

  function keysListHtml(esc, keys, currentKeyId) {
    const active = (Array.isArray(keys) ? keys : []).filter(k => !k.revokedUtc);
    if (!active.length) {
      return '<p class="pp-note">No active app keys yet.</p>';
    }
    return `<div class="acct-keys-list">${active.map(k => {
      const isCurrent = currentKeyId && k.id === currentKeyId;
      return `
        <div class="acct-key-row">
          <div class="acct-key-meta">
            <div class="acct-key-title">
              <span>${esc(k.label)}</span>
              ${isCurrent ? '<span class="acct-key-badge">This browser</span>' : ''}
            </div>
            <div class="acct-key-sub"><code>${esc(k.keyPrefix)}…</code> · Created ${esc(formatDate(k.createdUtc))} · Last used ${esc(formatDate(k.lastUsedUtc))}</div>
          </div>
          <button type="button" class="btn btn-ghost acct-revoke-btn" data-revoke-key="${esc(k.id)}">Revoke</button>
        </div>`;
    }).join('')}</div>`;
  }

  function appKeysSectionHtml(esc, meData) {
    const serverUrl = typeof location !== 'undefined' && location.origin ? location.origin : '';
    return `
      <section class="pp-section" aria-labelledby="acct-keys-title">
        <h2 class="settings-group-title" id="acct-keys-title">App keys (mobile &amp; desktop apps)</h2>
        <div class="settings-card acct-card">
          <p class="pp-note">Create a dedicated OpenSubsonic API key to connect Octo Player, Symfonium, Feishin, Amperfy, or other apps to <code>${esc(serverUrl)}</code> without a password.</p>
          <form class="acct-key-create" data-acct-key-form novalidate>
            <input type="text" name="label" class="acct-key-input" placeholder="Device name (e.g. iPhone, Android, Feishin)" maxlength="100" autocomplete="off" />
            <button type="submit" class="btn btn-primary" data-acct-key-submit>Create key</button>
          </form>
          <div class="pp-alert" data-acct-key-alert role="alert" hidden></div>
          <div class="acct-key-reveal" data-acct-key-reveal hidden>
            <div class="acct-key-reveal-head">Copy this key now — it will not be shown again:</div>
            <div class="acct-key-reveal-row">
              <code class="acct-key-secret" data-acct-key-value></code>
              <button type="button" class="btn btn-primary" data-acct-key-copy>Copy</button>
            </div>
          </div>
          <div data-acct-keys-root>${keysListHtml(esc, meData.keys, meData.currentKeyId)}</div>
        </div>
      </section>`;
  }

  function ssoAppPasswordSectionHtml(esc, username) {
    return `
      <section class="pp-section" aria-labelledby="acct-app-pw-title">
        <h2 class="settings-group-title" id="acct-app-pw-title">App password (legacy Subsonic apps)</h2>
        <form class="settings-card acct-card" data-acct-sso-pw-form novalidate>
          <p class="pp-note">Optional: set a password for apps that do not support API keys yet. Your web SSO sign-in is unchanged. Use username <strong>${esc(username)}</strong> in those apps.</p>
          <input type="text" name="username" autocomplete="username" value="${esc(username)}" hidden readonly />
          <div class="acct-fields">
            ${fieldHtml(esc, { key: 'next', label: 'New app password', autocomplete: 'new-password', hint: `At least ${MIN_LENGTH} characters.` })}
            ${fieldHtml(esc, { key: 'confirm', label: 'New app password again', autocomplete: 'new-password' })}
          </div>
          <label class="acct-show">
            <span class="switch"><input type="checkbox" data-acct-show /><span class="switch-track"></span></span>
            <span>Show passwords</span>
          </label>
          <div class="pp-alert" data-acct-alert role="alert" hidden></div>
          <div class="acct-foot">
            <p class="pp-note">${esc(WORDS.elsewhere)}</p>
            <button type="submit" class="btn btn-primary" data-acct-submit>Save app password</button>
          </div>
        </form>
      </section>`;
  }

  function passwordSectionHtml(esc, username) {
    return `
      <section class="pp-section" aria-labelledby="acct-password-title">
        <h2 class="settings-group-title" id="acct-password-title">Password</h2>
        <form class="settings-card acct-card" data-acct-form novalidate>
          <input type="text" name="username" autocomplete="username" value="${esc(username)}" hidden readonly />
          <div class="acct-fields">
            ${fieldHtml(esc, { key: 'current', label: 'Current password', autocomplete: 'current-password' })}
            ${fieldHtml(esc, { key: 'next', label: 'New password', autocomplete: 'new-password', hint: `At least ${MIN_LENGTH} characters.` })}
            ${fieldHtml(esc, { key: 'confirm', label: 'New password again', autocomplete: 'new-password' })}
          </div>
          <label class="acct-show">
            <span class="switch"><input type="checkbox" data-acct-show /><span class="switch-track"></span></span>
            <span>Show passwords</span>
          </label>
          <div class="pp-alert" data-acct-alert role="alert" hidden></div>
          <div class="acct-foot">
            <p class="pp-note">${esc(WORDS.elsewhere)}</p>
            <button type="submit" class="btn btn-primary" data-acct-submit>Change password</button>
          </div>
        </form>
      </section>`;
  }

  function pageHtml(esc, { username, meData }) {
    const keysHtml = meData ? appKeysSectionHtml(esc, meData) : '';
    const pwHtml = meData?.canSetAppPassword
      ? ssoAppPasswordSectionHtml(esc, username)
      : passwordSectionHtml(esc, username);
    return `
      <div class="pp-page acct-page">
        <header class="page-head pp-head">
          <h1>${esc(WORDS.title)}</h1>
          <p class="pp-sub">Signed in as <strong>${esc(username)}</strong></p>
        </header>
        ${keysHtml}
        ${pwHtml}
      </div>`;
  }

  function showProblems(form, problems) {
    form.querySelectorAll('[data-acct-note]').forEach(note => {
      const key = note.dataset.acctNote;
      const words = problems?.[key] || '';
      const input = form.querySelector(`input[name="${key}"]`);
      note.textContent = words || note.dataset.hint || '';
      note.classList.toggle('is-error', Boolean(words));
      note.classList.toggle('is-empty', !words && !note.dataset.hint);
      if (input) input.setAttribute('aria-invalid', words ? 'true' : 'false');
    });
  }

  function showAlert(form, words) {
    const alert = form.querySelector('[data-acct-alert]');
    if (!alert) return;
    alert.textContent = words || '';
    alert.hidden = !words;
  }

  function wireAppKeys(ctx, stage, initialData) {
    let state = initialData;
    const form = stage.querySelector('[data-acct-key-form]');
    const listRoot = stage.querySelector('[data-acct-keys-root]');
    const alertEl = stage.querySelector('[data-acct-key-alert]');
    const revealBox = stage.querySelector('[data-acct-key-reveal]');
    const revealVal = stage.querySelector('[data-acct-key-value]');
    const copyBtn = stage.querySelector('[data-acct-key-copy]');
    const submitBtn = stage.querySelector('[data-acct-key-submit]');

    const setErr = msg => {
      if (!alertEl) return;
      alertEl.textContent = msg || '';
      alertEl.hidden = !msg;
    };

    const refreshList = async () => {
      const fresh = await fetchMeKeys(ctx);
      if (!fresh || !ctx.live()) return;
      state = fresh;
      if (listRoot) listRoot.innerHTML = keysListHtml(ctx.esc, state.keys, state.currentKeyId);
    };

    copyBtn?.addEventListener('click', async () => {
      const text = revealVal?.textContent || '';
      if (!text) return;
      try {
        await navigator.clipboard.writeText(text);
        ctx.toast?.('API key copied.');
      } catch {
        ctx.toast?.('Select and copy the key manually.');
      }
    });

    form?.addEventListener('submit', async ev => {
      ev.preventDefault();
      setErr('');
      const input = form.querySelector('input[name="label"]');
      const label = (input?.value || '').trim();
      if (!label) {
        setErr('Enter a device name first.');
        input?.focus();
        return;
      }
      if (submitBtn) {
        submitBtn.disabled = true;
        submitBtn.textContent = 'Creating…';
      }
      const headers = { ...meAuthHeaders(ctx.client?.getSession?.()), 'Content-Type': 'application/json' };
      const res = await ctx.fetch(ME_KEYS_API, {
        method: 'POST',
        credentials: 'same-origin',
        headers,
        body: JSON.stringify({ label }),
      }).catch(() => null);
      const data = res ? await readJson(res) : null;
      if (submitBtn) {
        submitBtn.disabled = false;
        submitBtn.textContent = 'Create key';
      }
      if (!ctx.live()) return;
      if (!res?.ok || !data?.key?.rawKey) {
        setErr(data?.error || 'Could not create API key.');
        return;
      }
      if (input) input.value = '';
      if (revealVal) revealVal.textContent = data.key.rawKey;
      if (revealBox) revealBox.hidden = false;
      ctx.toast?.('App key created.');
      await refreshList();
    });

    listRoot?.addEventListener('click', async ev => {
      const btn = ev.target?.closest?.('[data-revoke-key]');
      if (!btn) return;
      const keyId = btn.dataset.revokeKey;
      if (!keyId) return;
      setErr('');
      btn.disabled = true;
      const headers = meAuthHeaders(ctx.client?.getSession?.());
      const res = await ctx.fetch(`${ME_KEYS_API}/${encodeURIComponent(keyId)}`, {
        method: 'DELETE',
        credentials: 'same-origin',
        headers,
      }).catch(() => null);
      if (!ctx.live()) return;
      if (!res?.ok) {
        btn.disabled = false;
        const data = res ? await readJson(res) : null;
        setErr(data?.error || 'Could not revoke API key.');
        return;
      }
      ctx.toast?.('App key revoked.');
      await refreshList();
    });
  }

  function wireSsoAppPassword(ctx, form) {
    const value = name => form.querySelector(`input[name="${name}"]`)?.value || '';
    const submit = form.querySelector('[data-acct-submit]');
    let busy = false;

    form.querySelector('[data-acct-show]')?.addEventListener('change', ev => {
      const type = ev.target.checked ? 'text' : 'password';
      form.querySelectorAll('.acct-field input').forEach(input => { input.type = type; });
    });

    form.addEventListener('input', ev => {
      const key = ev.target?.name;
      const note = key && form.querySelector(`[data-acct-note="${key}"]`);
      if (note?.classList.contains('is-error')) {
        note.textContent = note.dataset.hint || '';
        note.classList.remove('is-error');
        note.classList.toggle('is-empty', !note.dataset.hint);
        ev.target.setAttribute('aria-invalid', 'false');
      }
      showAlert(form, '');
    });

    form.addEventListener('submit', async ev => {
      ev.preventDefault();
      if (busy) return;
      const values = { next: value('next'), confirm: value('confirm') };
      const problems = checkAppPasswordForm(values);
      showProblems(form, problems || {});
      showAlert(form, '');
      if (problems) {
        form.querySelector(`input[name="${Object.keys(problems)[0]}"]`)?.focus();
        return;
      }
      busy = true;
      if (submit) {
        submit.disabled = true;
        submit.textContent = 'Saving…';
      }
      const headers = { ...meAuthHeaders(ctx.client?.getSession?.()), 'Content-Type': 'application/json' };
      const res = await ctx.fetch(ME_PASSWORD_API, {
        method: 'POST',
        credentials: 'same-origin',
        headers,
        body: JSON.stringify({ newPassword: values.next }),
      }).catch(() => null);
      const data = res ? await readJson(res) : null;
      busy = false;
      if (submit) {
        submit.disabled = false;
        submit.textContent = 'Save app password';
      }
      if (!ctx.live()) return;
      if (!res?.ok) {
        showAlert(form, data?.error || 'Could not save app password.');
        return;
      }
      form.reset();
      form.querySelectorAll('.acct-field input').forEach(input => { input.type = 'password'; });
      showProblems(form, {});
      ctx.toast?.(WORDS.appPasswordSaved);
      ctx.announce?.(WORDS.appPasswordSaved);
    });
  }

  function wire(ctx, form, username) {
    const value = name => form.querySelector(`input[name="${name}"]`)?.value || '';
    const submit = form.querySelector('[data-acct-submit]');
    let busy = false;

    form.querySelector('[data-acct-show]')?.addEventListener('change', ev => {
      const type = ev.target.checked ? 'text' : 'password';
      form.querySelectorAll('.acct-field input').forEach(input => { input.type = type; });
    });

    form.addEventListener('input', ev => {
      const key = ev.target?.name;
      const note = key && form.querySelector(`[data-acct-note="${key}"]`);
      if (note?.classList.contains('is-error')) {
        note.textContent = note.dataset.hint || '';
        note.classList.remove('is-error');
        note.classList.toggle('is-empty', !note.dataset.hint);
        ev.target.setAttribute('aria-invalid', 'false');
      }
      showAlert(form, '');
    });

    form.addEventListener('submit', async ev => {
      ev.preventDefault();
      if (busy) return;
      const values = { current: value('current'), next: value('next'), confirm: value('confirm') };
      const problems = checkForm(values);
      showProblems(form, problems || {});
      showAlert(form, '');
      if (problems) {
        form.querySelector(`input[name="${Object.keys(problems)[0]}"]`)?.focus();
        return;
      }
      busy = true;
      if (submit) {
        submit.disabled = true;
        submit.textContent = 'Changing…';
      }
      const result = await changePassword(
        { client: ctx.client, subsonic: root.OctoSubsonic, fetchImpl: ctx.fetch, deviceHeaders: ctx.deviceHeaders?.() || {} },
        { username, current: values.current, next: values.next },
      );
      busy = false;
      if (submit) {
        submit.disabled = false;
        submit.textContent = 'Change password';
      }
      if (!ctx.live()) return;
      if (!result.ok) {
        if (result.field) {
          showProblems(form, { [result.field]: result.words });
          form.querySelector(`input[name="${result.field}"]`)?.focus();
        } else {
          showAlert(form, result.words);
        }
        return;
      }
      form.reset();
      form.querySelectorAll('.acct-field input').forEach(input => { input.type = 'password'; });
      showProblems(form, {});
      let words = WORDS.changed;
      if (ctx.client.getSession()?.mode === 'token') {
        try {
          await ctx.client.signIn({ mode: 'token', username, password: values.next });
        } catch {
          words = WORDS.signInAgain;
        }
      }
      ctx.toast(words);
      ctx.announce?.(words);
    });
  }

  async function render(ctx) {
    const stage = ctx.stage();
    if (!stage) return;
    const session = ctx.client.getSession() || {};
    const meData = await fetchMeKeys(ctx);
    if (typeof ctx.live === 'function' && !ctx.live()) return;
    const username = String(meData?.username || session.username || '').trim();
    if (!meData && (!username || (session.mode === 'apiKey' && (username === 'API Key' || username === 'Listener')))) {
      stage.innerHTML = `<div class="pp-page acct-page">
        <header class="page-head pp-head"><h1>${ctx.esc(WORDS.title)}</h1></header>
        ${ctx.stateCard('Sign in with your password', WORDS.noUsername, { icon: 'pi-signout' })}
      </div>`;
      ctx.animateStage();
      return;
    }
    stage.innerHTML = pageHtml(ctx.esc, { username, meData });
    ctx.animateStage();
    if (meData) wireAppKeys(ctx, stage, meData);
    const ssoPwForm = stage.querySelector('[data-acct-sso-pw-form]');
    if (ssoPwForm) wireSsoAppPassword(ctx, ssoPwForm);
    const form = stage.querySelector('[data-acct-form]');
    if (form) wire(ctx, form, username);
  }

  const page = { render, nav: 'account' };
  root.OctoAccountPage = { WORDS, MIN_LENGTH, checkForm, checkAppPasswordForm, changePassword, changeOnNavidrome, hexOf, render };
  pagesKit()?.define('account', page);
})(typeof window !== 'undefined' ? window : globalThis);
