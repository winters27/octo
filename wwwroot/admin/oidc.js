// OpenID Connect (OIDC) / SSO settings card inside the Users tab.
// Reads and saves the `Oidc` section through `/api/admin/settings` (secrets stay masked)
// and offers a live discovery check via `/api/admin/auth/oidc/test`.
(function () {
  'use strict';

  const SETTINGS_API = '/api/admin/settings';
  const TEST_API = '/api/admin/auth/oidc/test';
  const MASKED = '(saved, not shown)';

  function esc(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function callbackUrl() {
    return `${location.origin}/api/auth/oidc/callback`;
  }

  function render(slot) {
    slot.innerHTML = `
      <form class="set-card" id="oidc-settings-form" style="margin-top: 18px;" autocomplete="off">
        <div class="set-card-head">
          <div>
            <h2>Single Sign-On (OIDC)</h2>
            <p class="set-card-desc">Sign in to the admin dashboard through Authelia, Authentik, Keycloak, Pocket ID, or any OpenID Connect provider using Authorization Code Flow with PKCE.</p>
          </div>
          <label class="switch" aria-label="Enable OIDC sign-in">
            <input type="checkbox" id="oidc-enabled" />
            <span class="switch-track"></span>
          </label>
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-provider-name">Provider name</label>
            <div class="set-hint">Shown on the sign-in button (e.g. Authelia, Authentik).</div>
          </div>
          <input class="set-input" id="oidc-provider-name" type="text" placeholder="SSO" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-issuer-url">Issuer URL</label>
            <div class="set-hint">Base URL serving <code>/.well-known/openid-configuration</code>.</div>
          </div>
          <input class="set-input" id="oidc-issuer-url" type="url" placeholder="https://auth.example.com" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-client-id">Client ID</label>
            <div class="set-hint">OAuth2 / OIDC client identifier configured in your provider.</div>
          </div>
          <input class="set-input" id="oidc-client-id" type="text" placeholder="octo" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-client-secret">Client secret</label>
            <div class="set-hint">Leave blank for public PKCE clients. Saved secrets are never shown.</div>
          </div>
          <input class="set-input" id="oidc-client-secret" type="password" placeholder="Optional" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-redirect-uri">Redirect URI (optional)</label>
            <div class="set-hint">Defaults to <code>${esc(callbackUrl())}</code>.</div>
          </div>
          <div style="display:flex; gap:8px; width:100%;">
            <input class="set-input" id="oidc-redirect-uri" type="url" placeholder="${esc(callbackUrl())}" style="flex:1;" />
            <button type="button" class="btn btn-ghost btn-sm" id="oidc-copy-callback">Copy callback</button>
          </div>
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-scopes">Scopes</label>
            <div class="set-hint">Space-separated scopes requested from the provider.</div>
          </div>
          <input class="set-input" id="oidc-scopes" type="text" placeholder="openid profile email groups" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-username-claim">Username claim</label>
            <div class="set-hint">Falls back to <code>preferred_username</code>, <code>email</code>, then <code>sub</code>.</div>
          </div>
          <input class="set-input" id="oidc-username-claim" type="text" placeholder="preferred_username" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-groups-claim">Groups claim</label>
            <div class="set-hint">Claim carrying group memberships (usually <code>groups</code>).</div>
          </div>
          <input class="set-input" id="oidc-groups-claim" type="text" placeholder="groups" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-admin-groups">Admin groups</label>
            <div class="set-hint">Comma-separated groups allowed to open the dashboard. If empty, only matching Octo admin accounts are allowed.</div>
          </div>
          <input class="set-input" id="oidc-admin-groups" type="text" placeholder="admins" />
        </div>

        <div class="set-row">
          <div class="set-label">
            <label for="oidc-auto-create">Auto-create user accounts</label>
            <div class="set-hint">Automatically create an Octo account on first web-player SSO sign-in (Octo server mode). Admin rights still require matching Admin groups.</div>
          </div>
          <label class="switch" aria-label="Auto-create user accounts on first SSO sign-in">
            <input type="checkbox" id="oidc-auto-create" />
            <span class="switch-track"></span>
          </label>
        </div>

        <div class="set-card-foot" style="display:flex; gap:10px; align-items:center; flex-wrap:wrap; margin-top:12px;">
          <button type="submit" class="btn btn-primary btn-sm" id="oidc-save-btn">Save SSO settings</button>
          <button type="button" class="btn btn-ghost btn-sm" id="oidc-test-btn">Test discovery</button>
          <span id="oidc-status-msg" role="status" aria-live="polite" style="font-size:13px; opacity:0.85;"></span>
        </div>
      </form>
    `;
  }

  function say(msg, isError) {
    const el = document.getElementById('oidc-status-msg');
    if (!el) return;
    el.textContent = msg || '';
    el.style.color = isError ? 'var(--danger, #f87171)' : '';
  }

  function fillForm(oidc) {
    const v = oidc || {};
    const set = (id, val) => { const el = document.getElementById(id); if (el) el.value = val ?? ''; };
    const enabled = document.getElementById('oidc-enabled');
    if (enabled) enabled.checked = Boolean(v.enabled);
    set('oidc-provider-name', v.providerName || 'SSO');
    set('oidc-issuer-url', v.issuerUrl || '');
    set('oidc-client-id', v.clientId || '');
    set('oidc-client-secret', v.clientSecret || '');
    set('oidc-redirect-uri', v.redirectUri || '');
    set('oidc-scopes', v.scopes || 'openid profile email groups');
    set('oidc-username-claim', v.usernameClaim || 'preferred_username');
    set('oidc-groups-claim', v.groupsClaim || 'groups');
    set('oidc-admin-groups', v.adminGroups || '');
    const autoCreate = document.getElementById('oidc-auto-create');
    if (autoCreate) autoCreate.checked = Boolean(v.autoCreateUsers);
  }

  async function load() {
    const r = await fetch(SETTINGS_API, { credentials: 'same-origin' }).catch(() => null);
    if (!r?.ok) return;
    const data = await r.json().catch(() => ({}));
    const section = data?.oidc || data?.settings?.oidc || data?.Oidc || null;
    if (section) fillForm(section);
  }

  async function save(event) {
    event.preventDefault();
    say('Saving…', false);
    const val = id => (document.getElementById(id)?.value || '').trim();
    const secretRaw = document.getElementById('oidc-client-secret')?.value || '';
    const oidc = {
      Enabled: Boolean(document.getElementById('oidc-enabled')?.checked),
      ProviderName: val('oidc-provider-name') || 'SSO',
      IssuerUrl: val('oidc-issuer-url'),
      ClientId: val('oidc-client-id'),
      ClientSecret: secretRaw === MASKED ? MASKED : secretRaw.trim(),
      RedirectUri: val('oidc-redirect-uri'),
      Scopes: val('oidc-scopes') || 'openid profile email groups',
      UsernameClaim: val('oidc-username-claim') || 'preferred_username',
      GroupsClaim: val('oidc-groups-claim') || 'groups',
      AdminGroups: val('oidc-admin-groups'),
      AutoCreateUsers: Boolean(document.getElementById('oidc-auto-create')?.checked),
    };
    const r = await fetch(SETTINGS_API, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', 'X-Octo-Admin': '1' },
      body: JSON.stringify({ Oidc: oidc }),
    }).catch(() => null);
    const data = r ? await r.json().catch(() => ({})) : {};
    if (!r?.ok) {
      say(data?.error || 'Could not save SSO settings.', true);
      return;
    }
    say('Saved. OIDC settings apply immediately.', false);
    await load();
  }

  async function testDiscovery() {
    const issuerUrl = (document.getElementById('oidc-issuer-url')?.value || '').trim();
    if (!issuerUrl) {
      say('Enter an Issuer URL first.', true);
      return;
    }
    say('Testing discovery…', false);
    const r = await fetch(TEST_API, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', 'X-Octo-Admin': '1' },
      body: JSON.stringify({ issuerUrl }),
    }).catch(() => null);
    const data = r ? await r.json().catch(() => ({})) : {};
    if (!r?.ok) {
      say(data?.error || 'Discovery check failed.', true);
      return;
    }
    say(`Connected to ${data.issuer || issuerUrl}`, false);
  }

  function init() {
    const slot = document.getElementById('users-oidc-slot');
    if (!slot) return;
    render(slot);
    document.getElementById('oidc-settings-form')?.addEventListener('submit', save);
    document.getElementById('oidc-test-btn')?.addEventListener('click', testDiscovery);
    document.getElementById('oidc-copy-callback')?.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(callbackUrl());
        say('Callback URL copied.', false);
      } catch {
        say(callbackUrl(), false);
      }
    });
    const refreshBtn = document.getElementById('users-refresh');
    refreshBtn?.addEventListener('click', load);
    load();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
