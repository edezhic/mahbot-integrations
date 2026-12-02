//! Obtaining a credential: the authorization a host starts and finishes, and the refresh that keeps
//! an account usable.
//!
//! The listener binds the loopback address before the URL exists, because the redirect carries the
//! port it bound. The exchange is proved with PKCE and an unguessable state, and the account's
//! address is learned from the identity token the token endpoint returned — never verified for
//! signature here, because it arrived over the host's own connection to the provider.

use crate::services::contract::{
    AccountId, AccountRecord, AccountStore, AuthorizationOutcome, Clock, CredentialState,
    Credentials, HttpPort, HttpRequest, HttpResponse, ProviderRegistration,
};
use crate::services::provider::ProviderProfile;
use crate::services::redact;
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

const MAX_REQUEST_BYTES: usize = 8 * 1024;
const RANDOM_BYTES: usize = 32;
const STORE_ATTEMPTS: usize = 3;
/// How long one connection has to send its request before it is answered and dropped.
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the exchange and, separately, the account write that follow a completed consent may take.
const COMPLETION_LIMIT: Duration = Duration::from_secs(30);
/// How long an access token is assumed to live when the provider does not say.
const DEFAULT_ACCESS_LIFETIME_SECONDS: i64 = 3600;
/// The longest lifetime an access token is taken to have, whatever the provider states.
const MAX_ACCESS_LIFETIME_SECONDS: i64 = 30 * 24 * 60 * 60;

/// The provider endpoints and the application one service acts through.
#[derive(Clone)]
pub(crate) struct Engine {
    pub(crate) profile: &'static dyn ProviderProfile,
    pub(crate) registration: ProviderRegistration,
    http: Arc<dyn HttpPort>,
    clock: Arc<dyn Clock>,
}

/// What a successful code exchange produced.
pub(crate) struct Exchange {
    pub(crate) credentials: Credentials,
    pub(crate) id_token: Option<String>,
}

/// What a revocation attempt came to.
pub(crate) enum Revocation {
    /// The provider was asked and accepted it.
    Revoked,
    /// The provider offers no revocation, or there was nothing to revoke.
    NotAttempted,
}

/// Why a refresh did not produce a usable credential.
pub(crate) enum RefreshError {
    /// The provider refused the refresh token.
    Refused,
    Failed(anyhow::Error),
}

impl Engine {
    pub(crate) fn new(
        profile: &'static dyn ProviderProfile,
        registration: ProviderRegistration,
        http: Arc<dyn HttpPort>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            profile,
            registration,
            http,
            clock,
        }
    }

    /// Exchange an authorization code, proving it with the verifier the challenge was made from.
    pub(crate) async fn exchange(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> anyhow::Result<Exchange> {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", self.registration.client_id.as_str()),
            ("client_secret", self.registration.client_secret.as_str()),
            ("code_verifier", verifier),
        ];
        let secrets = self.form_secrets(&form);
        let response = self.token_request(&form, &secrets).await?;
        let body = Engine::token_body(&response, &secrets).map_err(TokenFailure::into_error)?;
        let access = body
            .access_token
            .ok_or_else(|| anyhow::anyhow!("the token endpoint returned no access token"))?;
        // An unstated scope records no grant.
        let granted = body.scope.as_deref().map_or_else(Vec::new, split_scopes);
        Ok(Exchange {
            credentials: Credentials {
                access,
                refresh: body.refresh_token,
                expires_at: self.expiry(body.expires_in),
                granted,
                state: CredentialState::Usable,
            },
            id_token: body.id_token,
        })
    }

    /// Replace an account's credential with a freshly refreshed one.
    pub(crate) async fn refresh(
        &self,
        credentials: &Credentials,
    ) -> Result<Credentials, RefreshError> {
        let Some(refresh) = credentials.refresh.as_deref() else {
            return Err(RefreshError::Refused);
        };
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", self.registration.client_id.as_str()),
            ("client_secret", self.registration.client_secret.as_str()),
        ];
        let secrets = self.form_secrets(&form);
        let response = self
            .token_request(&form, &secrets)
            .await
            .map_err(RefreshError::Failed)?;
        let body = Engine::token_body(&response, &secrets).map_err(|failure| match failure {
            TokenFailure::Refused => RefreshError::Refused,
            TokenFailure::Failed(error) => RefreshError::Failed(error),
        })?;
        let access = body.access_token.ok_or_else(|| {
            RefreshError::Failed(anyhow::anyhow!(
                "the token endpoint returned no access token"
            ))
        })?;
        Ok(Credentials {
            access,
            refresh: body.refresh_token.or_else(|| credentials.refresh.clone()),
            expires_at: self.expiry(body.expires_in),
            granted: body
                .scope
                .as_deref()
                .map_or_else(|| credentials.granted.clone(), split_scopes),
            state: CredentialState::Usable,
        })
    }

    /// When an access token expires, from the lifetime the provider stated, clamped to the supported
    /// range.
    fn expiry(&self, expires_in: Option<i64>) -> i64 {
        let lifetime = expires_in
            .unwrap_or(DEFAULT_ACCESS_LIFETIME_SECONDS)
            .clamp(0, MAX_ACCESS_LIFETIME_SECONDS);
        self.clock.now().saturating_add(lifetime)
    }

    /// Revoke the account's grant where the provider allows it.
    pub(crate) async fn revoke(&self, credentials: &Credentials) -> anyhow::Result<Revocation> {
        let Some(endpoint) = self
            .profile
            .revocation_endpoint(&self.registration.values)?
        else {
            return Ok(Revocation::NotAttempted);
        };
        let token = credentials
            .refresh
            .as_deref()
            .unwrap_or(&credentials.access);
        if token.is_empty() {
            return Ok(Revocation::NotAttempted);
        }
        let encoded: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        let secrets = [
            self.registration.client_secret.as_str(),
            token,
            encoded.as_str(),
        ];
        let response = self
            .http
            .execute(HttpRequest::new(
                "POST",
                format!(
                    "{endpoint}?token={encoded}&token_type_hint={}",
                    self.profile.revocation_hint()
                ),
            ))
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "the revocation request failed: {}",
                    redact::clean(&format!("{error:#}"), &secrets)
                )
            })?;
        if (200..300).contains(&response.status) {
            Ok(Revocation::Revoked)
        } else {
            Err(anyhow::anyhow!(
                "the provider refused the revocation (HTTP {})",
                response.status
            ))
        }
    }

    /// The address the identity token names.
    pub(crate) fn address(&self, id_token: Option<&str>) -> anyhow::Result<String> {
        let token =
            id_token.ok_or_else(|| anyhow::anyhow!("the provider returned no identity token"))?;
        let payload = token
            .split('.')
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("the identity token has no payload"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .or_else(|_| URL_SAFE.decode(payload))
            .context("the identity token payload is not base64url")?;
        let claims: serde_json::Value =
            serde_json::from_slice(&bytes).context("the identity token payload is not JSON")?;
        claims
            .get(self.profile.address_claim())
            .and_then(serde_json::Value::as_str)
            .filter(|address| !address.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow::anyhow!("the identity token carries no address"))
    }

    /// Every value a form carries that must never reach an error: the client secret, and the
    /// credential the request presents, in the form the wire carries it.
    fn form_secrets(&self, form: &[(&str, &str)]) -> Vec<String> {
        let mut secrets = vec![self.registration.client_secret.clone()];
        for (name, value) in form {
            if matches!(*name, "refresh_token" | "code" | "code_verifier") && !value.is_empty() {
                secrets.push((*value).to_string());
                let encoded: String =
                    url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
                if encoded != *value {
                    secrets.push(encoded);
                }
            }
        }
        secrets
    }

    async fn token_request(
        &self,
        form: &[(&str, &str)],
        secrets: &[String],
    ) -> anyhow::Result<HttpResponse> {
        let url = self.profile.token_endpoint(&self.registration.values)?;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().copied())
            .finish();
        let request = HttpRequest::new("POST", url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body.into_bytes());
        self.http.execute(request).await.map_err(|error| {
            anyhow::anyhow!(
                "the token request failed: {}",
                redact::clean(&format!("{error:#}"), &borrowed(secrets))
            )
        })
    }

    fn token_body(response: &HttpResponse, secrets: &[String]) -> Result<TokenBody, TokenFailure> {
        let body: Option<serde_json::Value> = serde_json::from_slice(&response.body).ok();
        let field = |name: &str| body.as_ref().and_then(|body| body.get(name));
        let text = |name: &str| {
            field(name)
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string)
        };
        let parsed = TokenBody {
            access_token: text("access_token"),
            refresh_token: text("refresh_token"),
            expires_in: field("expires_in").and_then(seconds),
            scope: text("scope"),
            id_token: text("id_token"),
            error: text("error"),
            error_description: text("error_description"),
        };
        if (200..300).contains(&response.status) {
            if body.is_none() {
                return Err(TokenFailure::Failed(anyhow::anyhow!(
                    "the token endpoint answered something that is not JSON"
                )));
            }
            return Ok(parsed);
        }
        if parsed.error.as_deref() == Some("invalid_grant") {
            return Err(TokenFailure::Refused);
        }
        let reason = parsed
            .error_description
            .or(parsed.error)
            .unwrap_or_else(|| response.text());
        Err(TokenFailure::Failed(anyhow::anyhow!(
            "the token endpoint answered HTTP {}: {}",
            response.status,
            redact::clean(&reason, &borrowed(secrets))
        )))
    }
}

enum TokenFailure {
    Refused,
    Failed(anyhow::Error),
}

impl TokenFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Refused => anyhow::anyhow!("the provider refused the code"),
            Self::Failed(error) => error,
        }
    }
}

struct TokenBody {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
    id_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// A lifetime the provider states as a number or as a string.
fn seconds(value: &serde_json::Value) -> Option<i64> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a lifetime is a small number of seconds"
    )]
    let from_float = value.as_f64().map(|seconds| seconds as i64);
    value.as_i64().or(from_float).or_else(|| {
        value
            .as_str()
            .and_then(|seconds| seconds.trim().parse().ok())
    })
}

fn split_scopes(scope: &str) -> Vec<String> {
    scope.split_whitespace().map(ToString::to_string).collect()
}

/// One authorization the host started and finishes: the URL to put in front of the person, the
/// loopback listener the provider answers on, and the ending it reached.
pub struct Authorization {
    listener: tokio::net::TcpListener,
    redirect_uri: String,
    url: String,
    state: String,
    verifier: String,
    engine: Arc<Engine>,
    store: Arc<dyn AccountStore>,
    clock: Arc<dyn Clock>,
    limit: Duration,
    existing: Option<AccountRecord>,
    cancel: CancellationToken,
}

impl Authorization {
    /// The URL to put in front of the person. How the host does that is the host's business.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Ask the operation to stop; [`Self::finish`] then reports it as cancelled. The person's
    /// answer commits the operation: a cancel that arrives after it reports the exchange's own
    /// ending, never a cancellation of an authorization that happened.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Wait for the person, exchange the code and store the account. The wait for the person is
    /// bounded by the authorization limit; the exchange and the account write that follow a
    /// completed consent are bounded on their own, so a port or a storage that never answers is
    /// reported as a failed exchange.
    pub async fn finish(&self) -> AuthorizationOutcome {
        let deadline = self.clock.sleep(self.limit);
        tokio::pin!(deadline);
        loop {
            let (mut stream, _) = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return AuthorizationOutcome::Cancelled,
                accepted = self.listener.accept() => match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        return AuthorizationOutcome::ExchangeFailed(format!(
                            "the redirect could not be read: {error}"
                        ));
                    }
                },
                () = &mut deadline => return AuthorizationOutcome::TimedOut,
            };
            // A connection that sends nothing must not outlast the operation.
            let read = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return AuthorizationOutcome::Cancelled,
                () = &mut deadline => return AuthorizationOutcome::TimedOut,
                read = read_request(&mut stream) => read,
                () = self.clock.sleep(CONNECTION_READ_TIMEOUT) => {
                    respond(&mut stream, 408, "Request timeout");
                    continue;
                }
            };
            let Some(request) = read else {
                respond(&mut stream, 400, "Bad request");
                continue;
            };
            if request.path != self.engine.registration.redirect_path {
                respond(&mut stream, 404, "Not found");
                continue;
            }
            let is_answer = request
                .query
                .iter()
                .any(|(key, _)| matches!(key.as_str(), "code" | "error" | "state"));
            if !is_answer {
                respond(&mut stream, 400, "Bad request");
                continue;
            }
            respond(&mut stream, 200, "You can close this window.");
            // The person has answered, so the time limit has done its work: it bounds their
            // hesitation, never the exchange that follows.
            return self.complete(&request.query).await;
        }
    }

    async fn complete(&self, query: &[(String, String)]) -> AuthorizationOutcome {
        let param = |name: &str| {
            query
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        if param("state") != Some(self.state.as_str()) {
            return AuthorizationOutcome::StateMismatch;
        }
        if let Some(error) = param("error") {
            return if error == "access_denied" {
                AuthorizationOutcome::Refused
            } else {
                AuthorizationOutcome::ExchangeFailed(format!(
                    "the provider reported {:?}",
                    redact::clean(error, &[self.engine.registration.client_secret.as_str()])
                ))
            };
        }
        let Some(code) = param("code") else {
            return AuthorizationOutcome::ExchangeFailed(
                "the redirect carried no code".to_string(),
            );
        };
        let exchange = match self
            .within(
                COMPLETION_LIMIT,
                self.engine
                    .exchange(code, &self.verifier, &self.redirect_uri),
            )
            .await
        {
            Some(Ok(exchange)) => exchange,
            Some(Err(error)) => {
                return AuthorizationOutcome::ExchangeFailed(format!("{error:#}"));
            }
            None => {
                return AuthorizationOutcome::ExchangeFailed(
                    "the code exchange did not finish in time".to_string(),
                );
            }
        };
        let address = match self.engine.address(exchange.id_token.as_deref()) {
            Ok(address) => address,
            Err(error) => return AuthorizationOutcome::ExchangeFailed(format!("{error:#}")),
        };
        let address = if let Some(existing) = &self.existing {
            if !existing.address.eq_ignore_ascii_case(&address) {
                return AuthorizationOutcome::ExchangeFailed(format!(
                    "the provider authorized {address:?}, not the account that was named"
                ));
            }
            existing.address.clone()
        } else {
            address
        };
        let address = match self
            .within(
                COMPLETION_LIMIT,
                self.store_account(&address, exchange.credentials),
            )
            .await
        {
            Some(Ok(address)) => address,
            Some(Err(error)) => {
                return AuthorizationOutcome::ExchangeFailed(format!("{error:#}"));
            }
            None => {
                return AuthorizationOutcome::ExchangeFailed(
                    "the account write did not finish in time; the storage may already hold the account"
                        .to_string(),
                );
            }
        };
        AuthorizationOutcome::Authorized {
            address,
            provider: self.engine.profile.id().to_string(),
        }
    }

    /// Wait for `work`, giving up when `limit` passes on the host's clock.
    async fn within<F: Future>(&self, limit: Duration, work: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            value = work => Some(value),
            () = self.clock.sleep(limit) => None,
        }
    }

    /// Store the credential under the address the storage already holds for this provider, so a
    /// differently-cased address does not become a second account. Returns the address stored.
    async fn store_account(
        &self,
        address: &str,
        credentials: Credentials,
    ) -> anyhow::Result<String> {
        let provider = self.engine.profile.id();
        let address = self
            .store
            .list()
            .await?
            .into_iter()
            .find(|account| {
                account.provider == provider && account.address.eq_ignore_ascii_case(address)
            })
            .map_or_else(|| address.to_string(), |account| account.address);
        let id = AccountId::new(provider, &address);
        for _ in 0..STORE_ATTEMPTS {
            let current = self.store.get(&id).await?;
            let next = match &current {
                Some(current) => AccountRecord {
                    // A re-consent may omit the refresh token or the scope; what the storage
                    // already holds stays usable.
                    credentials: Credentials {
                        refresh: credentials
                            .refresh
                            .clone()
                            .or_else(|| current.credentials.refresh.clone()),
                        granted: if credentials.granted.is_empty() {
                            current.credentials.granted.clone()
                        } else {
                            credentials.granted.clone()
                        },
                        ..credentials.clone()
                    },
                    ..current.clone()
                },
                None => AccountRecord::new(&address, provider, credentials.clone(), false),
            };
            if self.store.compare_and_set(current.as_ref(), &next).await? {
                return Ok(address);
            }
        }
        anyhow::bail!("the account changed while it was being authorized")
    }
}

/// Start one authorization against the loopback address.
pub(crate) async fn begin(
    engine: Arc<Engine>,
    store: Arc<dyn AccountStore>,
    clock: Arc<dyn Clock>,
    limit: Duration,
    existing: Option<AccountRecord>,
) -> anyhow::Result<Authorization> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("the authorization listener cannot bind the loopback address")?;
    let port = listener
        .local_addr()
        .context("the authorization listener has no address")?
        .port();
    let redirect_uri = format!(
        "http://127.0.0.1:{port}{}",
        engine.registration.redirect_path
    );
    let state = random_token();
    let verifier = random_token();
    let url = authorization_url(&engine, &redirect_uri, &state, &challenge(&verifier))?;
    Ok(Authorization {
        listener,
        redirect_uri,
        url,
        state,
        verifier,
        engine,
        store,
        clock,
        limit,
        existing,
        cancel: CancellationToken::new(),
    })
}

fn authorization_url(
    engine: &Engine,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> anyhow::Result<String> {
    let endpoint = engine
        .profile
        .authorization_endpoint(&engine.registration.values)?;
    let scope = engine.profile.scopes().join(" ");
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer
        .append_pair("response_type", "code")
        .append_pair("client_id", &engine.registration.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scope)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    for (name, value) in engine
        .profile
        .extra_authorization_params(&engine.registration.values)
    {
        serializer.append_pair(&name, &value);
    }
    Ok(format!("{endpoint}?{}", serializer.finish()))
}

fn borrowed(secrets: &[String]) -> Vec<&str> {
    secrets.iter().map(String::as_str).collect()
}

fn random_token() -> String {
    let bytes: [u8; RANDOM_BYTES] = rand::random();
    URL_SAFE_NO_PAD.encode(bytes)
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

struct Redirect {
    path: String,
    query: Vec<(String, String)>,
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Redirect> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > MAX_REQUEST_BYTES
        {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut parts = text.lines().next()?.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    let url = url::Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    Some(Redirect {
        path: url.path().to_string(),
        query: url.query_pairs().into_owned().collect(),
    })
}

/// Answer the peer without waiting on one that has stopped reading: the response fits the socket
/// buffer, and a peer that cannot take it is dropped.
fn respond(stream: &mut tokio::net::TcpStream, status: u16, message: &str) {
    let body = format!("<!doctype html><meta charset=\"utf-8\"><p>{message}</p>");
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    let response = format!("{head}{body}");
    let mut written = 0;
    while written < response.len() {
        match stream.try_write(&response.as_bytes()[written..]) {
            Ok(0) | Err(_) => break,
            Ok(count) => written += count,
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        408 => "Request Timeout",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::{challenge, random_token};

    #[test]
    fn two_tokens_differ_and_carry_no_padding() {
        let first = random_token();
        let second = random_token();
        assert_ne!(first, second);
        assert!(!first.contains('='));
        assert!(first.len() >= 40);
    }

    #[test]
    fn the_challenge_is_the_base64url_sha256_of_the_verifier() {
        // RFC 7636 Appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
