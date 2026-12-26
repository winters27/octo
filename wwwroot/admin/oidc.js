// OpenID Connect (OIDC) / SSO settings card inside the Users tab.
// Reads and saves the `Oidc` section through `/api/admin/settings` (secrets stay masked)
// and offers a live discovery check via `/api/admin/auth/oidc/test`.
(function () {
  'use strict';

  const SETTINGS_API = '/api/admin/settings';
  const TEST_API = '/api/admin/auth/oidc/test';
  const STATUS_API = '/api/admin/auth/oidc/status';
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
      <div class="set-section" style="margin-top: 28px;">
        <div class="set-head">
          <h3 class="set-title">Single Sign-On (OIDC)</h3>
          <p class="set-desc">Sign in to the web player and admin dashboard through Authelia, Authentik, Keycloak, Pocket ID, or any OpenID Connect provider using Authorization Code Flow with PKCE.</p>
        </div>

        <form class="set-card" id="oidc-settings-form" autocomplete="off">
          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Enable OIDC sign-in</div>
              <div class="set-info-d">Shows the SSO button on both the web player and admin sign-in screens.</div>
            </div>
            <label class="switch" aria-label="Enable OIDC sign-in">
              <input type="checkbox" id="oidc-enabled" />
              <span class="sw-track"></span>
              <span class="sw-thumb"></span>
            </label>
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Provider name</div>
              <div class="set-info-d">Shown on the sign-in button (e.g. Authelia, Authentik).</div>
            </div>
            <input class="set-input" id="oidc-provider-name" type="text" placeholder="SSO" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Issuer URL</div>
              <div class="set-info-d">Base URL serving <code>/.well-known/openid-configuration</code>.</div>
            </div>
            <input class="set-input" id="oidc-issuer-url" type="url" placeholder="https://auth.example.com" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Client ID</div>
              <div class="set-info-d">OAuth2 / OIDC client identifier configured in your provider.</div>
            </div>
            <input class="set-input" id="oidc-client-id" type="text" placeholder="octo" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Client secret</div>
              <div class="set-info-d">Leave blank for public PKCE clients. Saved secrets are never shown.</div>
            </div>
            <input class="set-input" id="oidc-client-secret" type="password" placeholder="Optional" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Client auth method</div>
              <div class="set-info-d"><code>Auto</code> tries HTTP Basic (RFC 6749 default) and falls back to POST body.</div>
            </div>
            <select class="set-input" id="oidc-client-auth-method">
              <option value="auto">Auto (Basic → POST)</option>
              <option value="basic">HTTP Basic (client_secret_basic)</option>
              <option value="post">POST body (client_secret_post)</option>
            </select>
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Redirect URI (optional)</div>
              <div class="set-info-d">Defaults to <code>${esc(callbackUrl())}</code>.</div>
            </div>
            <div style="display:flex; gap:8px; align-items:center; width:100%; max-width:420px;">
              <input class="set-input" id="oidc-redirect-uri" type="url" placeholder="${esc(callbackUrl())}" style="flex:1; min-width:0;" />
              <button type="button" class="btn btn-ghost" id="oidc-copy-callback" style="flex-shrink:0;">Copy callback</button>
            </div>
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Scopes</div>
              <div class="set-info-d">Space-separated scopes requested from the provider.</div>
            </div>
            <input class="set-input" id="oidc-scopes" type="text" placeholder="openid profile email groups" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Username claim</div>
              <div class="set-info-d">Falls back to <code>preferred_username</code>, <code>email</code>, then <code>sub</code>.</div>
            </div>
            <input class="set-input" id="oidc-username-claim" type="text" placeholder="preferred_username" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Groups claim</div>
              <div class="set-info-d">Claim carrying group memberships (usually <code>groups</code>).</div>
            </div>
            <input class="set-input" id="oidc-groups-claim" type="text" placeholder="groups" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Admin groups</div>
              <div class="set-info-d">Comma-separated groups allowed to open the dashboard. If empty, only matching Octo admin accounts are allowed.</div>
            </div>
            <input class="set-input" id="oidc-admin-groups" type="text" placeholder="admins" />
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Auto-create user accounts</div>
              <div class="set-info-d">Automatically create an Octo account on first web-player SSO sign-in (Octo server mode). Admin rights still require matching Admin groups.</div>
            </div>
            <label class="switch" aria-label="Auto-create user accounts on first SSO sign-in">
              <input type="checkbox" id="oidc-auto-create" />
              <span class="sw-track"></span>
              <span class="sw-thumb"></span>
            </label>
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-t">Disable password login</div>
              <div class="set-info-d">Hide username/password fields on the web player and admin login screens while SSO is active. Recovery code and API-key sign-in stay available.</div>
            </div>
            <label class="switch" aria-label="Disable password login while SSO is active">
              <input type="checkbox" id="oidc-disable-password" />
              <span class="sw-track"></span>
              <span class="sw-thumb"></span>
            </label>
          </div>

          <div class="set-row">
            <div class="set-info">
              <div class="set-info-d" id="oidc-status-msg" role="status" aria-live="polite"></div>
            </div>
            <div style="display:flex; gap:8px; align-items:center; flex-wrap:wrap; flex-shrink:0;">
              <button type="button" class="btn btn-ghost" id="oidc-test-btn">Test discovery</button>
              <button type="submit" class="btn btn-primary" id="oidc-save-btn">Save SSO settings</button>
            </div>
          </div>
        </form>
      </div>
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
    if (enabled) enabled.checked = Boolean(v.enabled ?? v.Enabled);
    set('oidc-provider-name', v.providerName ?? v.ProviderName ?? 'SSO');
    set('oidc-issuer-url', v.issuerUrl ?? v.IssuerUrl ?? '');
    set('oidc-client-id', v.clientId ?? v.ClientId ?? '');
    set('oidc-client-secret', v.clientSecret ?? v.ClientSecret ?? '');
    set('oidc-client-auth-method', v.clientAuthMethod ?? v.ClientAuthMethod ?? 'auto');
    set('oidc-redirect-uri', v.redirectUri ?? v.RedirectUri ?? '');
    set('oidc-scopes', v.scopes ?? v.Scopes ?? 'openid profile email groups');
    set('oidc-username-claim', v.usernameClaim ?? v.UsernameClaim ?? 'preferred_username');
    set('oidc-groups-claim', v.groupsClaim ?? v.GroupsClaim ?? 'groups');
    set('oidc-admin-groups', v.adminGroups ?? v.AdminGroups ?? '');
    const autoCreate = document.getElementById('oidc-auto-create');
    if (autoCreate) autoCreate.checked = Boolean(v.autoCreateUsers ?? v.AutoCreateUsers);
    const disablePwd = document.getElementById('oidc-disable-password');
    if (disablePwd) disablePwd.checked = Boolean(v.disablePasswordLogin ?? v.DisablePasswordLogin);
  }

  async function load() {
    const r = await fetch(SETTINGS_API, { credentials: 'same-origin' }).catch(() => null);
    if (r?.ok) {
      const data = await r.json().catch(() => ({}));
      const section = data?.Oidc || data?.oidc || data?.settings?.oidc || null;
      if (section) {
        fillForm(section);
        return;
      }
    }
    const sr = await fetch(STATUS_API, { credentials: 'same-origin' }).catch(() => null);
    if (sr?.ok) {
      const info = await sr.json().catch(() => ({}));
      const enabled = document.getElementById('oidc-enabled');
      if (enabled && typeof info.enabled === 'boolean') enabled.checked = info.enabled;
      const name = document.getElementById('oidc-provider-name');
      if (name && info.providerName) name.value = info.providerName;
      if (info.enabled) {
        say(`Active via environment config (${info.providerName || 'SSO'}).`, false);
      }
    }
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
      ClientAuthMethod: val('oidc-client-auth-method') || 'auto',
      RedirectUri: val('oidc-redirect-uri'),
      Scopes: val('oidc-scopes') || 'openid profile email groups',
      UsernameClaim: val('oidc-username-claim') || 'preferred_username',
      GroupsClaim: val('oidc-groups-claim') || 'groups',
      AdminGroups: val('oidc-admin-groups'),
      AutoCreateUsers: Boolean(document.getElementById('oidc-auto-create')?.checked),
      DisablePasswordLogin: Boolean(document.getElementById('oidc-disable-password')?.checked),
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
    document.querySelector('[data-tab="users"]')?.addEventListener('click', load);

    const secretInput = document.getElementById('oidc-client-secret');
    if (secretInput) {
      let hadSavedSecret = false;
      secretInput.addEventListener('focus', () => {
        if (secretInput.value === MASKED) {
          hadSavedSecret = true;
          secretInput.value = '';
          secretInput.placeholder = 'Saved — enter a new secret to replace, or leave blank to keep';
        }
      });
      secretInput.addEventListener('blur', () => {
        if (hadSavedSecret && secretInput.value === '') {
          secretInput.value = MASKED;
          secretInput.placeholder = 'Optional';
        }
        hadSavedSecret = false;
      });
    }
    load();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
