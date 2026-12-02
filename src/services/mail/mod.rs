//! The mail service: one tool that reads a person's mail through the accounts its host holds.
//!
//! Each action acts for one account, identified by its provider and the address a person recognizes
//! it by; the actions and their arguments are described by the reference text a host advertises.

mod actions;
mod backend;
#[cfg(test)]
mod double;
#[cfg(test)]
mod fake;
mod gmail;
#[cfg(test)]
mod harness;
mod render;
#[cfg(test)]
mod tests;

use self::actions::{Action, Arguments, DEFAULT_LIMIT, MAX_LIMIT};
use self::backend::{AccountContext, BackendError, MailBackend, MailQuery};
use crate::services::authorize::{self, Authorization, Engine, Revocation};
use crate::services::contract::{
    AccountRecord, AccountStore, AuthorizationRequest, Clock, CredentialState, GOOGLE, HttpPort,
    ServiceBundle, ToolSurface,
};
use crate::services::defuse::defuse_line;
use crate::services::provider::{Permission, ProviderProfile, google};
use crate::services::token::{TokenError, Tokens};
use crate::services::{budget, files};
use anyhow::Context as _;
use serde::Deserialize as _;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const NO_ACCOUNT: &str = "There is no mail account.";
/// What an account has not done when an action needs a permission it does not carry.
const NO_PERMISSION: &str = "has not granted the mail permission";
/// The remedy an account needs when its credential is refused.
const NEEDS_AUTHORIZATION: &str = "needs to be authorized again";

/// One mail service, created by its host and wrapped as one tool.
pub struct MailService {
    accounts: Arc<dyn AccountStore>,
    output: PathBuf,
    budget: usize,
    limit: Duration,
    clock: Arc<dyn Clock>,
    /// Every provider the host registered; `None` is a registration this package has no backend
    /// for.
    providers: HashMap<String, Option<Provider>>,
    tool: ToolSurface,
}

struct Provider {
    engine: Arc<Engine>,
    tokens: Tokens,
    backend: Arc<dyn MailBackend>,
}

impl MailService {
    /// A service over the bundle its host assembled.
    #[must_use]
    pub fn new(bundle: ServiceBundle) -> Self {
        let mut providers = HashMap::new();
        for registration in &bundle.providers {
            let provider =
                provider_for(&registration.provider, &bundle.http).map(|(profile, backend)| {
                    let engine = Arc::new(Engine::new(
                        profile,
                        registration.clone(),
                        bundle.http.clone(),
                        bundle.clock.clone(),
                    ));
                    let tokens = Tokens::new(
                        engine.clone(),
                        bundle.accounts.clone(),
                        bundle.clock.clone(),
                    );
                    Provider {
                        engine,
                        tokens,
                        backend,
                    }
                });
            providers.insert(registration.provider.clone(), provider);
        }
        let tool = ToolSurface {
            name: actions::NAME,
            description: actions::DESCRIPTION,
            reference: actions::REFERENCE,
            schema: actions::schema(),
            usable: providers.values().any(Option::is_some),
        };
        Self {
            accounts: bundle.accounts,
            output: bundle.output,
            budget: bundle.answer_budget,
            limit: bundle.authorization_limit,
            clock: bundle.clock,
            providers,
            tool,
        }
    }

    /// How a host wraps this service as a tool.
    #[must_use]
    pub fn tool(&self) -> &ToolSurface {
        &self.tool
    }

    /// Answer one call, within the host's byte budget. A request the tool does not have is
    /// answered; arguments that do not match its schema are an error.
    pub async fn call(&self, arguments: &serde_json::Value) -> anyhow::Result<String> {
        let arguments: Arguments = Arguments::deserialize(arguments)
            .context("the mail tool's arguments do not match its schema")?;
        let Some(action) = Action::parse(&arguments.action) else {
            return Ok(format!(
                "The mail tool has no action {}; its actions are {}.",
                defuse_line(&arguments.action),
                Action::names()
            ));
        };
        tracing::debug!(action = action.name(), "mail action");
        let mut written = None;
        let answer = match action {
            Action::Accounts => self.accounts_answer().await?,
            Action::Forget => self.forget(&arguments).await?,
            Action::Default => self.set_default(&arguments).await?,
            Action::Folders => self.folders(&arguments).await?,
            Action::List => self.listing(&arguments, Action::List).await?,
            Action::Search => self.listing(&arguments, Action::Search).await?,
            Action::Read => self.read(&arguments).await?,
            Action::Thread => self.thread(&arguments).await?,
            Action::Attachment => {
                let (answer, path) = self.attachment(&arguments).await?;
                written = path;
                answer
            }
        };
        match budget::within_budget(&self.output, "mail-answer.txt", answer, self.budget).await {
            Ok(answer) => Ok(answer),
            Err(error) => {
                if let Some(path) = written {
                    let _ = tokio::fs::remove_file(path).await;
                }
                Err(error)
            }
        }
    }

    /// Start one authorization for the provider or the account the request names.
    pub async fn begin_authorization(
        &self,
        request: AuthorizationRequest,
    ) -> anyhow::Result<Authorization> {
        let (provider, existing) = self.authorization_target(&request).await?;
        let Some(entry) = self.providers.get(&provider) else {
            anyhow::bail!("this service has no registration for provider {provider:?}");
        };
        let Some(entry) = entry else {
            anyhow::bail!(
                "this service cannot authorize provider {provider:?}: it has no backend for it"
            );
        };
        for name in entry.engine.profile.values() {
            if !entry.engine.registration.values.contains_key(*name) {
                anyhow::bail!(
                    "the registration for provider {provider:?} has no value for {name:?}"
                );
            }
        }
        authorize::begin(
            entry.engine.clone(),
            self.accounts.clone(),
            self.clock.clone(),
            self.limit,
            existing,
        )
        .await
    }

    async fn authorization_target(
        &self,
        request: &AuthorizationRequest,
    ) -> anyhow::Result<(String, Option<AccountRecord>)> {
        let provider = named(request.provider.as_ref());
        if let Some(address) = named(request.account.as_ref()) {
            let found = matching(&self.accounts.list().await?, &address, provider.as_deref());
            return match found.len() {
                1 => {
                    let account = found.into_iter().next().expect("one account");
                    Ok((account.provider.clone(), Some(account)))
                }
                0 => anyhow::bail!(
                    "no account with the address {address:?}{}",
                    at_provider_quoted(provider.as_deref())
                ),
                _ => anyhow::bail!(
                    "the storage holds {} accounts with the address {address:?}{}",
                    found.len(),
                    at_provider_quoted(provider.as_deref())
                ),
            };
        }
        match provider {
            Some(provider) => {
                let canonical = self
                    .providers
                    .keys()
                    .find(|id| id.eq_ignore_ascii_case(&provider))
                    .cloned()
                    .unwrap_or(provider);
                Ok((canonical, None))
            }
            None => anyhow::bail!("name the provider a new account is added for"),
        }
    }

    async fn accounts_answer(&self) -> anyhow::Result<String> {
        let accounts = self.accounts.list().await?;
        if accounts.is_empty() {
            return Ok(NO_ACCOUNT.to_string());
        }
        let mut lines = Vec::with_capacity(accounts.len());
        for account in &accounts {
            let mut line = format!(
                "{} — {}",
                defuse_line(&account.address),
                defuse_line(&account.provider)
            );
            match self.unusable_reason(account) {
                Some(reason) => {
                    let _ = write!(line, " — {reason}");
                }
                None => line.push_str(" — usable"),
            }
            if account.default {
                line.push_str(" — default");
            }
            lines.push(line);
        }
        if !accounts.iter().any(|account| account.default) {
            lines.push("No account is the default.".to_string());
        }
        Ok(lines.join("\n"))
    }

    async fn forget(&self, arguments: &Arguments) -> anyhow::Result<String> {
        let account = match self.choose(arguments).await? {
            Choice::Account(account) => account,
            Choice::Ask(answer) => return Ok(answer),
        };
        let mut answer = format!("Forgot {}.", defuse_line(&account.address));
        self.accounts.remove(&account.id()).await?;
        let revoked = match self.providers.get(&account.provider) {
            Some(Some(provider)) => {
                provider.tokens.forget(&account.id());
                matches!(
                    provider.engine.revoke(&account.credentials).await,
                    Ok(Revocation::Revoked)
                )
            }
            _ => false,
        };
        if !revoked {
            answer.push_str(" The grant at the provider may still exist.");
        }
        if self
            .accounts
            .list()
            .await
            .is_ok_and(|accounts| accounts.is_empty())
        {
            answer.push(' ');
            answer.push_str(NO_ACCOUNT);
        }
        Ok(answer)
    }

    async fn set_default(&self, arguments: &Arguments) -> anyhow::Result<String> {
        let account = match self.choose(arguments).await? {
            Choice::Account(account) => account,
            Choice::Ask(answer) => return Ok(answer),
        };
        self.accounts.set_default(&account.id()).await?;
        Ok(format!(
            "The default account is now {}.",
            defuse_line(&account.address)
        ))
    }

    async fn folders(&self, arguments: &Arguments) -> anyhow::Result<String> {
        Ok(
            match self
                .dispatch(
                    arguments,
                    Action::Folders,
                    |backend, address, access| async move {
                        let context = AccountContext {
                            address: &address,
                            credential: &access,
                        };
                        backend.folders(&context).await
                    },
                )
                .await?
            {
                Outcome::Value(folders) => render::folders(&folders),
                Outcome::Answer(answer) => answer,
            },
        )
    }

    async fn listing(&self, arguments: &Arguments, action: Action) -> anyhow::Result<String> {
        let search = action == Action::Search;
        let words = named(arguments.words.as_ref());
        if !search && words.is_some() {
            return Ok(
                "The `list` action does not take `words`; `search` finds messages by words."
                    .to_string(),
            );
        }
        let folder = issued(arguments.folder.as_ref());
        if !search && folder.is_none() {
            return Ok("Name the folder to list; `folders` lists them.".to_string());
        }
        let words = if search {
            let Some(words) = words else {
                return Ok(
                    "Name the words to search for; `list` shows a folder without them.".to_string(),
                );
            };
            Some(words)
        } else {
            None
        };
        let query = MailQuery {
            folder,
            words,
            unread: arguments.unread,
            sender: named(arguments.sender.as_ref()),
            subject: named(arguments.subject.as_ref()),
            after: match parse_date(arguments.after.as_ref()) {
                Ok(after) => after,
                Err(remedy) => return Ok(remedy),
            },
            before: match parse_date(arguments.before.as_ref()) {
                Ok(before) => before,
                Err(remedy) => return Ok(remedy),
            },
            attachments: arguments.attachments,
            limit: arguments.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
            continuation: issued(arguments.continuation.as_ref()),
        };
        Ok(
            match self
                .dispatch(arguments, action, |backend, address, access| {
                    let query = query.clone();
                    async move {
                        let context = AccountContext {
                            address: &address,
                            credential: &access,
                        };
                        backend.list(&context, &query).await
                    }
                })
                .await?
            {
                Outcome::Value(page) => render::page(
                    if search {
                        "Search results:"
                    } else {
                        "Newest messages:"
                    },
                    &page,
                ),
                Outcome::Answer(answer) => answer,
            },
        )
    }

    async fn read(&self, arguments: &Arguments) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to read.".to_string());
        };
        Ok(
            match self
                .dispatch(arguments, Action::Read, |backend, address, access| {
                    let message = message.clone();
                    async move {
                        let context = AccountContext {
                            address: &address,
                            credential: &access,
                        };
                        backend.read(&context, &message).await
                    }
                })
                .await?
            {
                Outcome::Value(message) => render::message(&message),
                Outcome::Answer(answer) => answer,
            },
        )
    }

    async fn thread(&self, arguments: &Arguments) -> anyhow::Result<String> {
        let Some(thread) = issued(arguments.thread.as_ref()) else {
            return Ok("Name the conversation to read.".to_string());
        };
        Ok(
            match self
                .dispatch(arguments, Action::Thread, |backend, address, access| {
                    let thread = thread.clone();
                    async move {
                        let context = AccountContext {
                            address: &address,
                            credential: &access,
                        };
                        backend.thread(&context, &thread).await
                    }
                })
                .await?
            {
                Outcome::Value(conversation) => render::thread(&thread, &conversation),
                Outcome::Answer(answer) => answer,
            },
        )
    }

    async fn attachment(&self, arguments: &Arguments) -> anyhow::Result<(String, Option<PathBuf>)> {
        let Some(handle) = issued(arguments.handle.as_ref()) else {
            return Ok(("Name the attachment to save.".to_string(), None));
        };
        let attachment = match self
            .dispatch(arguments, Action::Attachment, |backend, address, access| {
                let handle = handle.clone();
                async move {
                    let context = AccountContext {
                        address: &address,
                        credential: &access,
                    };
                    backend.attachment(&context, &handle).await
                }
            })
            .await?
        {
            Outcome::Value(attachment) => attachment,
            Outcome::Answer(answer) => return Ok((answer, None)),
        };
        let path = files::write_unique(&self.output, &attachment.name, &attachment.bytes).await?;
        match render::attachment(&attachment.name, attachment.bytes.len(), &path) {
            Ok(answer) => Ok((answer, Some(path))),
            Err(error) => {
                let _ = tokio::fs::remove_file(&path).await;
                Err(error)
            }
        }
    }

    /// Run one backend call for the account the action acts for.
    async fn dispatch<T, F, Fut>(
        &self,
        arguments: &Arguments,
        action: Action,
        call: F,
    ) -> anyhow::Result<Outcome<T>>
    where
        F: Fn(Arc<dyn MailBackend>, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<T, BackendError>> + Send,
    {
        let (account, provider) = match self.ready(arguments, action).await? {
            Ready::Open { account, provider } => (account, provider),
            Ready::Answer(answer) => return Ok(Outcome::Answer(answer)),
        };
        let backend = provider.backend.clone();
        let result = retrying(provider, &account, |access| {
            call(backend.clone(), account.address.clone(), access)
        })
        .await;
        Ok(match result {
            Ok(value) => Outcome::Value(value),
            Err(RetryError::Answer(answer)) => Outcome::Answer(answer),
            Err(RetryError::Failed(error)) => return Err(error),
        })
    }

    /// The account one action acts for, or the answer that asks which.
    async fn choose(&self, arguments: &Arguments) -> anyhow::Result<Choice> {
        let accounts = self.accounts.list().await?;
        let provider = named(arguments.provider.as_ref());
        if let Some(address) = named(arguments.account.as_ref()) {
            let found = matching(&accounts, &address, provider.as_deref());
            return Ok(match found.len() {
                0 => Choice::Ask(no_such_account(&address, provider.as_deref())),
                1 => Choice::Account(found.into_iter().next().expect("one account")),
                _ => Choice::Ask(ask_which(&found)),
            });
        }
        if accounts.is_empty() {
            return Ok(Choice::Ask(NO_ACCOUNT.to_string()));
        }
        if accounts.len() == 1 {
            return Ok(Choice::Account(
                accounts.into_iter().next().expect("one account"),
            ));
        }
        if let Some(default) = accounts.iter().find(|account| account.default) {
            return Ok(Choice::Account(default.clone()));
        }
        Ok(Choice::Ask(ask_which(&accounts)))
    }

    /// The account one action acts for, ready to work with, or the answer that stops the action.
    async fn ready<'a>(
        &'a self,
        arguments: &Arguments,
        action: Action,
    ) -> anyhow::Result<Ready<'a>> {
        let mut account = match self.choose(arguments).await? {
            Choice::Account(account) => account,
            Choice::Ask(answer) => return Ok(Ready::Answer(answer)),
        };
        let provider = match self.provider(&account) {
            Ok(provider) => provider,
            Err(reason) => {
                return Ok(Ready::Answer(format!(
                    "The account {} is unusable: {reason}.",
                    defuse_line(&account.address)
                )));
            }
        };
        // An unknown grant is not a refusal: ask the provider once per account whether it states
        // one, and do not ask again while it still states none.
        if account.credentials.granted.is_empty()
            && account.credentials.refresh.is_some()
            && !provider.tokens.grant_unknown(&account.id())
        {
            match provider.tokens.access(&account, true).await {
                Ok(refreshed) => {
                    account = refreshed;
                    if account.credentials.granted.is_empty() {
                        provider.tokens.note_grant_unknown(&account.id());
                    }
                }
                Err(TokenError::NeedsAuthorization) => {
                    return Ok(Ready::Answer(needs_authorization(&account)));
                }
                // The credential in hand can still serve the call; only a transient failure that
                // left nothing usable stops it.
                Err(TokenError::Failed(error)) => {
                    if !provider.tokens.usable(&account) {
                        return Err(error);
                    }
                }
            }
        }
        if let Some(permission) = action.permission()
            && !account.credentials.granted.is_empty()
            && !provider
                .engine
                .profile
                .grants(&account.credentials.granted, permission)
        {
            return Ok(Ready::Answer(no_permission(&account)));
        }
        match provider.tokens.access(&account, false).await {
            Ok(account) => Ok(Ready::Open { account, provider }),
            Err(TokenError::NeedsAuthorization) => Ok(Ready::Answer(needs_authorization(&account))),
            Err(TokenError::Failed(error)) => Err(error),
        }
    }

    /// The provider this account is worked through, or why it cannot be worked with at all.
    fn provider(&self, account: &AccountRecord) -> Result<&Provider, String> {
        let provider = match self.providers.get(&account.provider) {
            None => {
                return Err(format!(
                    "no registration for provider {}",
                    defuse_line(&account.provider)
                ));
            }
            Some(None) => {
                return Err(format!(
                    "no backend for provider {}",
                    defuse_line(&account.provider)
                ));
            }
            Some(Some(provider)) => provider,
        };
        if account.credentials.state == CredentialState::NeedsAuthorization
            || (account.credentials.refresh.is_none() && !provider.tokens.usable(account))
        {
            return Err(format!("it {NEEDS_AUTHORIZATION}"));
        }
        Ok(provider)
    }

    /// Why `accounts` reports the account as unusable: what [`Self::provider`] says, or the
    /// permission every mail action needs and this account has not granted.
    fn unusable_reason(&self, account: &AccountRecord) -> Option<String> {
        match self.provider(account) {
            Err(reason) => Some(reason),
            Ok(provider) => {
                if account.credentials.granted.is_empty() {
                    return None;
                }
                (!provider
                    .engine
                    .profile
                    .grants(&account.credentials.granted, Permission::MailRead))
                .then(|| NO_PERMISSION.to_string())
            }
        }
    }
}

/// Run one backend call, refreshing the credential once if the provider refuses it.
async fn retrying<T, F, Fut>(
    provider: &Provider,
    account: &AccountRecord,
    call: F,
) -> Result<T, RetryError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BackendError>> + Send,
{
    match call(account.credentials.access.clone()).await {
        Err(BackendError::Credential) => {}
        other => {
            return other.map_err(|error| RetryError::Answer(backend_answer(account, error)));
        }
    }
    let refreshed = match provider.tokens.access(account, true).await {
        Ok(account) => account,
        Err(TokenError::NeedsAuthorization) => {
            return Err(RetryError::Answer(needs_authorization(account)));
        }
        Err(TokenError::Failed(error)) => return Err(RetryError::Failed(error)),
    };
    match call(refreshed.credentials.access.clone()).await {
        Err(BackendError::Credential) => {
            provider.tokens.refuse(&refreshed).await;
            Err(RetryError::Answer(needs_authorization(account)))
        }
        other => other.map_err(|error| RetryError::Answer(backend_answer(account, error))),
    }
}

fn backend_answer(account: &AccountRecord, error: BackendError) -> String {
    match error {
        BackendError::Permission => no_permission(account),
        BackendError::Gone => "The provider no longer has what this action names.".to_string(),
        BackendError::Credential => needs_authorization(account),
        BackendError::Failed(reason) => defuse_line(&reason),
    }
}

fn no_permission(account: &AccountRecord) -> String {
    format!(
        "The account {} {NO_PERMISSION}.",
        defuse_line(&account.address)
    )
}

fn needs_authorization(account: &AccountRecord) -> String {
    format!(
        "The account {} {NEEDS_AUTHORIZATION}.",
        defuse_line(&account.address)
    )
}

enum Choice {
    Account(AccountRecord),
    Ask(String),
}

enum Outcome<T> {
    Value(T),
    Answer(String),
}

enum Ready<'a> {
    Open {
        account: AccountRecord,
        provider: &'a Provider,
    },
    Answer(String),
}

enum RetryError {
    Answer(String),
    Failed(anyhow::Error),
}

/// A value a person typed: trimmed, or `None` when it is absent or blank.
fn named(value: Option<&String>) -> Option<String> {
    present(value).map(|value| value.trim().to_string())
}

/// An identifier a backend issued: passed back exactly as the caller gave it, or `None` when it is
/// absent or blank.
fn issued(value: Option<&String>) -> Option<String> {
    present(value).cloned()
}

/// The argument when it carries something other than whitespace.
fn present(value: Option<&String>) -> Option<&String> {
    value.filter(|value| !value.trim().is_empty())
}

/// The accounts whose address matches, narrowed to `provider` when one is named.
fn matching(
    accounts: &[AccountRecord],
    address: &str,
    provider: Option<&str>,
) -> Vec<AccountRecord> {
    accounts
        .iter()
        .filter(|account| account.address.eq_ignore_ascii_case(address))
        .filter(|account| {
            provider.is_none_or(|provider| account.provider.eq_ignore_ascii_case(provider))
        })
        .cloned()
        .collect()
}

/// "No account with the address X at provider Y."
fn no_such_account(address: &str, provider: Option<&str>) -> String {
    format!(
        "No account with the address {}{}.",
        defuse_line(address),
        at_provider(provider)
    )
}

/// The " at provider X" an answer carries when a provider was named.
fn at_provider(provider: Option<&str>) -> String {
    provider.map_or_else(String::new, |provider| {
        format!(" at provider {}", defuse_line(provider))
    })
}

/// The " at provider X" a host-facing error carries when a provider was named.
fn at_provider_quoted(provider: Option<&str>) -> String {
    provider.map_or_else(String::new, |provider| format!(" at provider {provider:?}"))
}

fn ask_which(accounts: &[AccountRecord]) -> String {
    let listed: Vec<String> = accounts
        .iter()
        .map(|account| {
            format!(
                "{} ({})",
                defuse_line(&account.address),
                defuse_line(&account.provider)
            )
        })
        .collect();
    let mut seen = HashSet::new();
    let shared = accounts
        .iter()
        .any(|account| !seen.insert(account.address.to_ascii_lowercase()));
    if shared {
        format!(
            "Which account? {} — two accounts share an address, so name the provider as well.",
            listed.join(", ")
        )
    } else {
        format!("Which account? {}", listed.join(", "))
    }
}

/// The instant `value` names, or the answer that says how a date is written.
fn parse_date(value: Option<&String>) -> Result<Option<i64>, String> {
    let Some(value) = named(value) else {
        return Ok(None);
    };
    let Ok(date) = chrono::NaiveDate::parse_from_str(&value, "%Y-%m-%d") else {
        return Err(format!(
            "The date {} is not a date; use YYYY-MM-DD.",
            defuse_line(&value)
        ));
    };
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a time of day");
    Ok(Some(midnight.and_utc().timestamp()))
}

fn provider_for(
    id: &str,
    http: &Arc<dyn HttpPort>,
) -> Option<(&'static dyn ProviderProfile, Arc<dyn MailBackend>)> {
    if id == GOOGLE {
        return Some((google(), Arc::new(gmail::Gmail::new(http.clone()))));
    }
    #[cfg(test)]
    if let Some(parts) = double::parts(id) {
        return Some(parts);
    }
    None
}
