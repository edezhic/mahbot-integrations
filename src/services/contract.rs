//! The services vocabulary: the ports a host implements and the values it hands over or reads back.
//!
//! Everything here is spelled in this package's own types. A host supplies the storage, the HTTP
//! port, the clock and the provider registrations; it reads the tool surface, the authorization
//! outcome and the account records. No host type appears in this interface, and the interface
//! assumes neither HTTP nor a REST server beyond the one port that is explicitly HTTP.
//!
//! Every struct with public fields is `#[non_exhaustive]`: the ports are assembled through
//! [`ServiceBundle::builder`], and records are built by the service or read back from the host's
//! storage. The fieldless enums are closed sets on purpose, so a new variant is a compile error at
//! every match; [`AuthorizationOutcome`]'s six endings are a closed set too.

pub use super::authorize::Authorization;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The identifier of the Google provider, as a [`ProviderRegistration`] names it.
pub const GOOGLE: &str = "google";

/// One provider the service may act through, as the person who created the client supplies it.
///
/// This is the application, not the provider: the identifier and secret of the OAuth client the
/// person created, the redirect as a path (the port is only known once the listener is bound), and
/// the deployment values the provider's profile asks for — Google needs none beyond its client,
/// Microsoft needs a tenant. The provider's endpoints and the permissions its backend asks for
/// belong to the package's own profile for that provider; a person never types in a URL or a scope.
#[derive(Clone)]
#[non_exhaustive]
pub struct ProviderRegistration {
    /// The provider this application is for, as the package names it.
    pub provider: String,
    pub client_id: String,
    pub client_secret: String,
    /// Where the provider sends the person back, as a path: `/oauth2/callback`.
    pub redirect_path: String,
    /// The deployment values the provider's profile asks for, by the name it asks under.
    pub values: BTreeMap<String, String>,
}

impl ProviderRegistration {
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_path: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect_path: redirect_path.into(),
            values: BTreeMap::new(),
        }
    }

    /// A deployment value the provider's profile asks for.
    #[must_use]
    pub fn value(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(name.into(), value.into());
        self
    }
}

impl std::fmt::Debug for ProviderRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRegistration")
            .field("provider", &self.provider)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[redacted]")
            .field("redirect_path", &self.redirect_path)
            .field("values", &self.values)
            .finish()
    }
}

/// What identifies one account: its provider and the address a person recognizes it by.
///
/// One address may exist at two providers, so both are part of the identity. An action that names
/// only an address is unambiguous while one provider holds it and asks for the provider when two
/// do.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AccountId {
    pub provider: String,
    pub address: String,
}

impl AccountId {
    #[must_use]
    pub fn new(provider: impl Into<String>, address: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            address: address.into(),
        }
    }
}

/// Whether the account's credential can still be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialState {
    /// The credential is usable, or can be refreshed when it expires.
    Usable,
    /// The provider refused the credential. Only a new authorization restores it.
    NeedsAuthorization,
}

/// The tokens one account is worked with, and the permissions actually granted.
///
/// Held at rest by the host's storage, which is their custodian. The [`std::fmt::Debug`]
/// implementation redacts them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Credentials {
    pub access: String,
    pub refresh: Option<String>,
    /// When [`Self::access`] expires, in seconds since the Unix epoch.
    pub expires_at: i64,
    /// The permissions the provider granted, as the provider spells them. A provider that states
    /// none leaves this as the storage held it, or empty for a new account; an empty set is unknown
    /// rather than a grant that was refused.
    pub granted: Vec<String>,
    pub state: CredentialState,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access", &"[redacted]")
            .field("refresh", &self.refresh.as_ref().map(|_| "[redacted]"))
            .field("expires_at", &self.expires_at)
            .field("granted", &self.granted)
            .field("state", &self.state)
            .finish()
    }
}

/// One account as the host's storage holds it.
///
/// The host's storage builds a record by deserializing the form it persisted: the type carries its
/// own `Serialize`/`Deserialize`, and a record read back equals the one written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AccountRecord {
    /// The address a person recognizes the account by.
    pub address: String,
    /// The provider the account belongs to, as [`ProviderRegistration::provider`] spells it.
    pub provider: String,
    pub credentials: Credentials,
    /// Whether this is the account an action that names none acts for.
    pub default: bool,
}

impl AccountRecord {
    #[must_use]
    pub(crate) fn new(
        address: impl Into<String>,
        provider: impl Into<String>,
        credentials: Credentials,
        default: bool,
    ) -> Self {
        Self {
            address: address.into(),
            provider: provider.into(),
            credentials,
            default,
        }
    }

    #[must_use]
    pub fn id(&self) -> AccountId {
        AccountId::new(self.provider.clone(), self.address.clone())
    }
}

/// The host's storage for the accounts one service grant covers.
///
/// This is the only list of accounts there is: the service keeps no second list, and a storage the
/// host scopes to the accounts its grant covers is what decides who may see what. Tokens are
/// written here and nowhere else.
///
/// The host must make every call terminate: the authorization bounds its post-consent write on the
/// host's clock and reports one that outlives the bound as a failed exchange, while every other call
/// hangs the action that makes it if the storage never answers.
///
/// [`Self::compare_and_set`] is the write that makes a refresh safe across any number of services
/// over one storage: the record is written only if what the caller read is still what is stored,
/// so the loser of a race re-reads and tries again rather than overwriting a token another service
/// has already replaced.
#[async_trait]
pub trait AccountStore: Send + Sync {
    /// Every account the storage holds.
    async fn list(&self) -> anyhow::Result<Vec<AccountRecord>>;

    /// One account, or `None` when the storage holds no such account.
    async fn get(&self, id: &AccountId) -> anyhow::Result<Option<AccountRecord>>;

    /// Store `next` only if the stored record for its id is still `expected`; `None` means the id
    /// must not exist yet. Reports whether it wrote.
    async fn compare_and_set(
        &self,
        expected: Option<&AccountRecord>,
        next: &AccountRecord,
    ) -> anyhow::Result<bool>;

    /// Remove the account and its place in the list. If it was the default, no account is the
    /// default afterwards.
    async fn remove(&self, id: &AccountId) -> anyhow::Result<()>;

    /// Make this account the default and no other.
    async fn set_default(&self, id: &AccountId) -> anyhow::Result<()>;
}

/// One HTTP request for [`HttpPort`] to perform.
#[derive(Clone)]
#[non_exhaustive]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    #[must_use]
    pub(crate) fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    #[must_use]
    pub(crate) fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = self.url.split('?').next().unwrap_or(&self.url);
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let lower = name.to_ascii_lowercase();
                let secret = [
                    "authorization",
                    "cookie",
                    "token",
                    "secret",
                    "api-key",
                    "apikey",
                ]
                .iter()
                .any(|needle| lower.contains(needle));
                (name.as_str(), if secret { "[redacted]" } else { value })
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &url)
            .field("headers", &headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// What one [`HttpPort`] request returned.
#[derive(Clone)]
#[non_exhaustive]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

impl HttpResponse {
    #[must_use]
    pub fn new(status: u16, body: Vec<u8>) -> Self {
        Self { status, body }
    }

    /// The body decoded as UTF-8, lossily: a provider's error text is diagnostics, never data.
    #[must_use]
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// The host's one-request port: the service builds a request and the host performs it.
///
/// A service builds no network client of its own, so the host's denied-network list, identity
/// headers, TLS provider and address validation apply to every request a service makes. A provider
/// reached over another protocol comes with the transport it needs, added to what the host hands
/// over.
///
/// The host must make every request terminate: a port that leaves one pending holds the call that
/// made it. The service bounds the exchange that follows a completed consent with the host's clock
/// and reports a port that outlives that bound as a failed exchange.
#[async_trait]
pub trait HttpPort: Send + Sync {
    async fn execute(&self, request: HttpRequest) -> anyhow::Result<HttpResponse>;
}

/// The host's clock, so a service reads no clock of its own.
#[async_trait]
pub trait Clock: Send + Sync {
    /// Seconds since the Unix epoch.
    fn now(&self) -> i64;

    /// Wait for `duration`. Every bound an authorization has is this sleep and nothing else, so a
    /// wait that never completes leaves the operation pending; the returned future may be dropped
    /// before it completes.
    async fn sleep(&self, duration: Duration);
}

/// Everything a service is handed at construction.
///
/// Assemble one through [`Self::builder`]. A service reaches for no host global for its state or
/// its credentials: what is not here is not available to it.
#[non_exhaustive]
pub struct ServiceBundle {
    /// The provider applications this service may act through. Empty is a service that can do no
    /// work at all.
    pub providers: Vec<ProviderRegistration>,
    /// The accounts this grant covers, and their tokens at rest.
    pub accounts: Arc<dyn AccountStore>,
    /// The directory the service writes files into and reads a caller-named file from: an absolute
    /// path inside the workspace the work is being done for, which the host's own delivery accepts.
    pub output: PathBuf,
    /// The one-request port every request goes through.
    pub http: Arc<dyn HttpPort>,
    pub clock: Arc<dyn Clock>,
    /// The host's real cap on one answer, in bytes.
    pub answer_budget: usize,
    /// How long one authorization may wait for the person.
    pub authorization_limit: Duration,
}

impl ServiceBundle {
    /// A builder with nothing supplied yet: set each port and call
    /// [`ServiceBundleBuilder::build`].
    pub fn builder() -> ServiceBundleBuilder {
        ServiceBundleBuilder::default()
    }
}

/// A [`ServiceBundle`] being assembled.
///
/// Each port is supplied once; [`Self::build`] reports the first that is missing. Provider
/// registrations are optional: a service without one is built and reports that it can do no work.
#[derive(Default)]
#[must_use]
pub struct ServiceBundleBuilder {
    providers: Vec<ProviderRegistration>,
    accounts: Option<Arc<dyn AccountStore>>,
    output: Option<PathBuf>,
    http: Option<Arc<dyn HttpPort>>,
    clock: Option<Arc<dyn Clock>>,
    answer_budget: Option<usize>,
    authorization_limit: Option<Duration>,
}

impl ServiceBundleBuilder {
    /// One provider application the service may act through.
    pub fn provider(mut self, registration: ProviderRegistration) -> Self {
        self.providers.push(registration);
        self
    }

    /// The accounts this grant covers.
    pub fn accounts(mut self, accounts: Arc<dyn AccountStore>) -> Self {
        self.accounts = Some(accounts);
        self
    }

    /// The directory the service writes files into and reads a caller-named file from.
    pub fn output(mut self, output: impl Into<PathBuf>) -> Self {
        self.output = Some(output.into());
        self
    }

    /// The one-request port every request goes through.
    pub fn http(mut self, http: Arc<dyn HttpPort>) -> Self {
        self.http = Some(http);
        self
    }

    /// The clock every wait is measured with.
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// The host's real cap on one answer, in bytes.
    pub fn answer_budget(mut self, answer_budget: usize) -> Self {
        self.answer_budget = Some(answer_budget);
        self
    }

    /// How long one authorization may wait for the person.
    pub fn authorization_limit(mut self, authorization_limit: Duration) -> Self {
        self.authorization_limit = Some(authorization_limit);
        self
    }

    /// The assembled bundle.
    ///
    /// # Errors
    ///
    /// When a port was never supplied, the output directory is not absolute, a registration's
    /// redirect is not a path, or two registrations name the same provider.
    pub fn build(self) -> anyhow::Result<ServiceBundle> {
        let mut named = std::collections::HashSet::new();
        for registration in &self.providers {
            if !registration.redirect_path.starts_with('/') {
                anyhow::bail!(
                    "the redirect for provider {:?} is not a path: {:?}",
                    registration.provider,
                    registration.redirect_path
                );
            }
            if !named.insert(registration.provider.to_ascii_lowercase()) {
                anyhow::bail!(
                    "two registrations name provider {:?}",
                    registration.provider
                );
            }
        }
        let output = self.output.ok_or_else(|| missing("output directory"))?;
        if !output.is_absolute() {
            anyhow::bail!("the output directory {} is not absolute", output.display());
        }
        Ok(ServiceBundle {
            providers: self.providers,
            accounts: self.accounts.ok_or_else(|| missing("account storage"))?,
            output,
            http: self.http.ok_or_else(|| missing("http port"))?,
            clock: self.clock.ok_or_else(|| missing("clock"))?,
            answer_budget: self.answer_budget.ok_or_else(|| missing("answer budget"))?,
            authorization_limit: self
                .authorization_limit
                .ok_or_else(|| missing("authorization limit"))?,
        })
    }
}

fn missing(port: &str) -> anyhow::Error {
    anyhow::anyhow!("the service bundle has no {port}")
}

/// How a host wraps a service as a tool.
///
/// The boolean is a fact fixed at construction — whether the service was given a provider
/// registration it has a backend for — and never about whether accounts exist: a service with no
/// accounts is usable and answers that it has none.
#[derive(Debug)]
#[non_exhaustive]
pub struct ToolSurface {
    /// The tool's name.
    pub name: &'static str,
    /// The short description the model is shown.
    pub description: &'static str,
    /// The longer reference a host serves on demand.
    pub reference: &'static str,
    /// The JSON schema of the tool's arguments.
    pub schema: serde_json::Value,
    /// Whether the service can do any work at all.
    pub usable: bool,
}

/// Which account one authorization is for.
///
/// An account that already exists is re-authorized by naming it: it keeps its place in the list and
/// its default. With no account named, [`Self::provider`] names the provider a new account is added
/// for.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct AuthorizationRequest {
    pub provider: Option<String>,
    pub account: Option<String>,
}

impl AuthorizationRequest {
    /// The provider a new account is added for.
    #[must_use]
    pub fn provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// The existing account to re-authorize, by the address a person recognizes it by.
    #[must_use]
    pub fn account(mut self, account: impl Into<String>) -> Self {
        self.account = Some(account.into());
        self
    }
}

/// How one authorization ended: exactly one of six reported ways.
///
/// The six endings are a closed set: a new one is a compile error at every match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationOutcome {
    /// The exchange succeeded and the account is stored.
    Authorized { address: String, provider: String },
    /// The host asked the operation to stop.
    Cancelled,
    /// The time limit passed with no answer.
    TimedOut,
    /// The person refused consent.
    Refused,
    /// The redirect did not carry the state this operation issued.
    StateMismatch,
    /// The code could not be exchanged, with the reason.
    ExchangeFailed(String),
}

#[cfg(test)]
mod tests {
    use super::{HttpRequest, HttpResponse};

    #[test]
    fn a_request_carries_no_token_when_it_is_printed() {
        let request = HttpRequest::new("GET", "https://example.com/a?token=s3cret")
            .header("authorization", "Bearer s3cret");
        let printed = format!("{request:?}");
        assert!(!printed.contains("s3cret"), "{printed}");
        assert!(printed.contains("https://example.com/a"), "{printed}");
    }

    #[test]
    fn a_response_carries_no_token_when_it_is_printed() {
        let response = HttpResponse::new(
            200,
            br#"{"access_token":"s3cret","refresh_token":"s3cret"}"#.to_vec(),
        );
        let printed = format!("{response:?}");
        assert!(!printed.contains("s3cret"), "{printed}");
        assert!(printed.contains("body_bytes"), "{printed}");
    }
}
