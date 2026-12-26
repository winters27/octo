//! OpenID Connect (OIDC) single sign-on settings (the `Oidc` section).

use serde::{Deserialize, Serialize};

/// Optional OpenID Connect (OIDC) configuration for signing in to Octo's dashboard through an
/// external identity provider such as Authelia, Authentik, Keycloak, or Pocket ID.
///
/// Off by default (`enabled = false`), leaving existing installs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct OidcSettings {
    /// Enable OIDC sign-in on `/api/admin/auth/oidc/*`.
    /// Environment variable: `OIDC__ENABLED` (docker-compose maps `OIDC_ENABLED`)
    pub enabled: bool,

    /// Display name shown by clients for the sign-in button (e.g. "Authelia", "Authentik", "SSO").
    /// Environment variable: `OIDC__PROVIDERNAME` (docker-compose maps `OIDC_PROVIDER_NAME`)
    pub provider_name: String,

    /// Base issuer URL used for OIDC discovery (`{issuer_url}/.well-known/openid-configuration`).
    /// Environment variable: `OIDC__ISSUERURL` (docker-compose maps `OIDC_ISSUER_URL`)
    pub issuer_url: String,

    /// OAuth2 / OIDC client ID registered at the identity provider.
    /// Environment variable: `OIDC__CLIENTID` (docker-compose maps `OIDC_CLIENT_ID`)
    pub client_id: String,

    /// Optional client secret for confidential clients. Leave blank for public clients using PKCE.
    /// Environment variable: `OIDC__CLIENTSECRET` (docker-compose maps `OIDC_CLIENT_SECRET`)
    pub client_secret: String,

    /// Optional explicit callback URL registered at the identity provider. When blank, Octo builds
    /// it from the incoming request's scheme and host (`{origin}/api/admin/auth/oidc/callback`).
    /// Environment variable: `OIDC__REDIRECTURI` (docker-compose maps `OIDC_REDIRECT_URI`)
    pub redirect_uri: String,

    /// Space-separated OAuth2 scopes requested during sign-in.
    /// Environment variable: `OIDC__SCOPES` (docker-compose maps `OIDC_SCOPES`)
    pub scopes: String,

    /// UserInfo / ID-token claim used as the Octo username. Falls back to `preferred_username`,
    /// `email`, and finally `sub`.
    /// Environment variable: `OIDC__USERNAMECLAIM` (docker-compose maps `OIDC_USERNAME_CLAIM`)
    pub username_claim: String,

    /// Comma-separated list of group names allowed to open the admin dashboard. When empty, Octo
    /// requires the authenticated username or email to match an existing Octo admin account (or
    /// trusts any user only when an explicit group list matches).
    /// Environment variable: `OIDC__ADMINGROUPS` (docker-compose maps `OIDC_ADMIN_GROUPS`)
    pub admin_groups: String,

    /// Claim name holding the user's groups (usually `groups`).
    /// Environment variable: `OIDC__GROUPSCLAIM` (docker-compose maps `OIDC_GROUPS_CLAIM`)
    pub groups_claim: String,

    /// Automatically create an Octo account on first web-player OIDC sign-in when `Server:Mode`
    /// is `Octo`. Grants admin only if `admin_groups` matches the user's groups.
    /// Environment variable: `OIDC__AUTOCREATEUSERS` (docker-compose maps `OIDC_AUTO_CREATE_USERS`)
    pub auto_create_users: bool,
}

impl Default for OidcSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider_name: "SSO".to_string(),
            issuer_url: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            scopes: "openid profile email groups".to_string(),
            username_claim: "preferred_username".to_string(),
            admin_groups: String::new(),
            groups_claim: "groups".to_string(),
            auto_create_users: false,
        }
    }
}

impl OidcSettings {
    /// True when OIDC is turned on and the minimum required fields (`issuer_url` and `client_id`)
    /// are configured.
    pub fn is_configured(&self) -> bool {
        self.enabled && !self.issuer_url.trim().is_empty() && !self.client_id.trim().is_empty()
    }

    /// Display label with a non-empty fallback.
    pub fn effective_provider_name(&self) -> &str {
        let name = self.provider_name.trim();
        if name.is_empty() { "SSO" } else { name }
    }

    /// Parsed, trimmed list of configured admin group names.
    pub fn admin_group_list(&self) -> Vec<String> {
        self.admin_groups
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Configured scopes with a safe default containing `openid`.
    pub fn effective_scopes(&self) -> &str {
        let scopes = self.scopes.trim();
        if scopes.is_empty() {
            "openid profile email groups"
        } else {
            scopes
        }
    }

    /// Configured username claim name with a fallback.
    pub fn effective_username_claim(&self) -> &str {
        let claim = self.username_claim.trim();
        if claim.is_empty() {
            "preferred_username"
        } else {
            claim
        }
    }

    /// Configured groups claim name with a fallback.
    pub fn effective_groups_claim(&self) -> &str {
        let claim = self.groups_claim.trim();
        if claim.is_empty() { "groups" } else { claim }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigTree;
    use crate::settings::AppSettings;

    #[test]
    fn defaults_are_disabled_and_safe() {
        let s = OidcSettings::default();
        assert!(!s.enabled);
        assert!(!s.is_configured());
        assert_eq!(s.effective_provider_name(), "SSO");
        assert_eq!(s.effective_username_claim(), "preferred_username");
        assert_eq!(s.effective_groups_claim(), "groups");
        assert!(s.admin_group_list().is_empty());
    }

    #[test]
    fn is_configured_requires_enabled_issuer_and_client_id() {
        let mut s = OidcSettings {
            enabled: true,
            issuer_url: "https://auth.example.com".into(),
            client_id: "octo".into(),
            ..Default::default()
        };
        assert!(s.is_configured());
        s.client_id = "  ".into();
        assert!(!s.is_configured());
        s.client_id = "octo".into();
        s.issuer_url = "".into();
        assert!(!s.is_configured());
    }

    #[test]
    fn admin_groups_are_trimmed_and_empty_entries_ignored() {
        let s = OidcSettings {
            admin_groups: " admins , , octo-admins, ".into(),
            ..Default::default()
        };
        assert_eq!(s.admin_group_list(), vec!["admins", "octo-admins"]);
    }

    #[test]
    fn binds_from_config_tree_and_normalizes_issuer_url() {
        assert!(AppSettings::SECTIONS.contains(&"Oidc"));
        let mut tree = ConfigTree::new();
        tree.set("Oidc:Enabled", Some("true".into()));
        tree.set("Oidc:IssuerUrl", Some(" https://auth.example.com/// ".into()));
        tree.set("Oidc:ClientId", Some("octo-client".into()));
        tree.set("Oidc:ProviderName", Some("Authelia".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty());
        assert!(settings.oidc.is_configured());
        assert_eq!(settings.oidc.issuer_url, "https://auth.example.com");
        assert_eq!(settings.oidc.effective_provider_name(), "Authelia");
    }
}
