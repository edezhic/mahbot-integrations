//! What the package knows about each provider it ships a backend for.

use crate::services::contract::GOOGLE;
use std::collections::BTreeMap;

/// One permission a mail action may need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permission {
    MailRead,
    MailWrite,
}

/// What the package knows about one provider.
pub(crate) trait ProviderProfile: Send + Sync {
    /// The provider's identifier, as a registration spells it.
    fn id(&self) -> &'static str;

    /// The deployment values the person must supply beyond the client itself.
    fn values(&self) -> &'static [&'static str] {
        &[]
    }

    fn authorization_endpoint(&self, values: &BTreeMap<String, String>) -> anyhow::Result<String>;

    fn token_endpoint(&self, values: &BTreeMap<String, String>) -> anyhow::Result<String>;

    fn revocation_endpoint(
        &self,
        _values: &BTreeMap<String, String>,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// The permissions the backend asks for.
    fn scopes(&self) -> &'static [&'static str];

    /// The scope one permission is asked for under.
    fn scope_for(&self, permission: Permission) -> &'static str;

    /// Whether what the provider granted covers `permission`.
    fn grants(&self, granted: &[String], permission: Permission) -> bool {
        let required = self.scope_for(permission);
        granted.iter().any(|scope| scope == required)
    }

    /// Authorization parameters the provider needs beyond the standard ones.
    fn extra_authorization_params(
        &self,
        _values: &BTreeMap<String, String>,
    ) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The claim in the identity token that names the account's address.
    fn address_claim(&self) -> &'static str;

    /// The hint a revocation sends with the token.
    fn revocation_hint(&self) -> &'static str {
        "refresh_token"
    }
}

const GMAIL_READONLY: &str = "https://www.googleapis.com/auth/gmail.readonly";
const GMAIL_MODIFY: &str = "https://www.googleapis.com/auth/gmail.modify";
const GMAIL_FULL: &str = "https://mail.google.com/";

/// Google's profile: OAuth over the host's HTTP port, one Gmail grant covering reading and writing,
/// and the account's address in the identity token's `email` claim.
pub(crate) struct Google;

impl ProviderProfile for Google {
    fn id(&self) -> &'static str {
        GOOGLE
    }

    fn authorization_endpoint(&self, _values: &BTreeMap<String, String>) -> anyhow::Result<String> {
        Ok("https://accounts.google.com/o/oauth2/v2/auth".to_string())
    }

    fn token_endpoint(&self, _values: &BTreeMap<String, String>) -> anyhow::Result<String> {
        Ok("https://oauth2.googleapis.com/token".to_string())
    }

    fn revocation_endpoint(
        &self,
        _values: &BTreeMap<String, String>,
    ) -> anyhow::Result<Option<String>> {
        Ok(Some("https://oauth2.googleapis.com/revoke".to_string()))
    }

    fn scopes(&self) -> &'static [&'static str] {
        &["openid", "email", GMAIL_MODIFY]
    }

    fn scope_for(&self, permission: Permission) -> &'static str {
        match permission {
            // One consent covers the whole tool: the write scope reads as well.
            Permission::MailRead | Permission::MailWrite => GMAIL_MODIFY,
        }
    }

    /// A grant made before the write scope existed covers reading only.
    fn grants(&self, granted: &[String], permission: Permission) -> bool {
        let required = self.scope_for(permission);
        granted.iter().any(|scope| {
            scope == required
                || scope == GMAIL_FULL
                || (permission == Permission::MailRead && scope == GMAIL_READONLY)
        })
    }

    fn extra_authorization_params(
        &self,
        _values: &BTreeMap<String, String>,
    ) -> Vec<(String, String)> {
        // Without these Google issues no refresh token, or none on a re-authorization.
        vec![
            ("access_type".to_string(), "offline".to_string()),
            ("prompt".to_string(), "consent".to_string()),
        ]
    }

    fn address_claim(&self) -> &'static str {
        "email"
    }
}

/// Google's profile.
pub(crate) fn google() -> &'static dyn ProviderProfile {
    static PROFILE: Google = Google;
    &PROFILE
}
