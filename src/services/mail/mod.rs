//! The mail service: one tool that reads and writes a person's mail through the accounts its host
//! holds.
//!
//! Each action acts for one account, identified by its provider and the address a person recognizes
//! it by; the actions and their arguments are described by the reference text a host advertises.
//! The reading actions and their arguments are fixed; `accounts` is the one answer that grows with
//! what an account's grant covers.

mod actions;
mod backend;
#[cfg(test)]
mod double;
#[cfg(test)]
mod fake;
mod gmail;
#[cfg(test)]
mod harness;
mod mime;
mod render;
#[cfg(test)]
mod tests;
mod write;

use self::actions::{Action, Arguments, DEFAULT_LIMIT, MAX_LIMIT, given};
use self::backend::{AccountContext, BackendError, MailBackend, MailQuery};
use crate::services::authorize::{self, Authorization, Engine, Revocation};
use crate::services::contract::{
    AccountRecord, AccountStore, AuthorizationRequest, Clock, CredentialState, GOOGLE, HttpPort,
    ServiceBundle, ToolSurface,
};
use crate::services::defuse::defuse_line;
use crate::services::provider::{Permission, ProviderProfile, google};
use crate::services::token::{TokenError, Tokens};
use crate::services::{budget, files, text};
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
/// What an account whose grant covers reading and writing reads.
const FULL_GRANT: &str = "is usable for reading and writing";
/// What an account has granted when it may read but not write.
const READING_ONLY: &str = "is usable for reading only; authorize it again to allow writing";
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
    pub async fn call(&self, supplied: &serde_json::Value) -> anyhow::Result<String> {
        let arguments: Arguments = Arguments::deserialize(supplied)
            .context("the mail tool's arguments do not match its schema")?;
        let Some(action) = Action::parse(&arguments.action) else {
            return Ok(format!(
                "The mail tool has no action {}; its actions are {}.",
                defuse_line(&arguments.action),
                Action::names()
            ));
        };
        if let Some(stray) = given(supplied).find(|name| !action.takes(name)) {
            return Ok(format!(
                "The `{}` action does not take `{stray}`.",
                action.name()
            ));
        }
        tracing::debug!(action = action.name(), "mail action");
        let act = action.act(&arguments);
        let mut written = None;
        let answer = match action {
            Action::Accounts => self.accounts_answer().await?,
            Action::Forget => self.forget(&arguments).await?,
            Action::Default => self.set_default(&arguments).await?,
            Action::Folders => self.folders(&arguments, act).await?,
            Action::List => self.listing(&arguments, Action::List, act).await?,
            Action::Search => self.listing(&arguments, Action::Search, act).await?,
            Action::Read => self.read(&arguments, act).await?,
            Action::Thread => self.thread(&arguments, act).await?,
            Action::Attachment => {
                let (answer, path) = self.attachment(&arguments, act).await?;
                written = path;
                answer
            }
            Action::Send => self.send(&arguments, act).await?,
            Action::Reply => self.reply(&arguments, act).await?,
            Action::Forward => self.forward(&arguments, act).await?,
            Action::Draft => self.draft(&arguments, supplied, act).await?,
            Action::Move => self.move_message(&arguments, act).await?,
            Action::Archive => self.archive(&arguments, act).await?,
            Action::Trash => self.trash(&arguments, act).await?,
            Action::Mark => self.mark(&arguments, act).await?,
        };
        // A call that may have changed something keeps its answer when the budget cannot be met: a
        // change the provider accepted must never be reported as a failure.
        match budget::within_budget(&self.output, "mail-answer.txt", &answer, self.budget).await {
            Ok(answer) => Ok(answer),
            Err(error) => {
                if let Some(path) = written {
                    let _ = tokio::fs::remove_file(path).await;
                }
                match act {
                    Act::Reads => Err(error),
                    Act::Sends | Act::Changes => Ok(undelivered(&answer, self.budget)),
                }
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
            match self.coverage(account) {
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

    async fn folders(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let answer = self
            .dispatch(arguments, act, |backend, address, access| async move {
                let context = AccountContext::new(&address, &access);
                backend.folders(&context).await
            })
            .await?;
        Ok(answer.rendered(|folders| render::folders(&folders)))
    }

    async fn listing(
        &self,
        arguments: &Arguments,
        action: Action,
        act: Act,
    ) -> anyhow::Result<String> {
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
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let query = query.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.list(&context, &query).await
                }
            })
            .await?;
        Ok(answer.rendered(|page| {
            render::page(
                if search {
                    "Search results:"
                } else {
                    "Newest messages:"
                },
                &page,
            )
        }))
    }

    async fn read(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to read.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let message = message.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.read(&context, &message).await
                }
            })
            .await?;
        Ok(answer.rendered(|message| render::message(&message)))
    }

    async fn thread(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(thread) = issued(arguments.thread.as_ref()) else {
            return Ok("Name the conversation to read.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let thread = thread.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.thread(&context, &thread).await
                }
            })
            .await?;
        Ok(answer.rendered(|conversation| render::thread(&thread, &conversation)))
    }

    async fn attachment(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<(String, Option<PathBuf>)> {
        let Some(handle) = issued(arguments.handle.as_ref()) else {
            return Ok(("Name the attachment to save.".to_string(), None));
        };
        let attachment = match self
            .dispatch(arguments, act, |backend, address, access| {
                let handle = handle.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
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
        act: Act,
        call: F,
    ) -> anyhow::Result<Outcome<T>>
    where
        F: Fn(Arc<dyn MailBackend>, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<T, BackendError>> + Send,
    {
        let (account, provider) = match self.ready(arguments, act).await? {
            Ready::Open { account, provider } => (account, provider),
            Ready::Answer(answer) => return Ok(Outcome::Answer(answer)),
        };
        let backend = provider.backend.clone();
        let result = retrying(provider, &account, act, |access| {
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
    async fn ready<'a>(&'a self, arguments: &Arguments, act: Act) -> anyhow::Result<Ready<'a>> {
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
        let permission = act.permission();
        if !account.credentials.granted.is_empty()
            && !provider
                .engine
                .profile
                .grants(&account.credentials.granted, permission)
        {
            let reading = provider
                .engine
                .profile
                .grants(&account.credentials.granted, Permission::MailRead);
            return Ok(Ready::Answer(no_permission(&account, reading)));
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

    /// What `accounts` reports of the account's grant: what [`Self::provider`] says, or what the
    /// permissions the account has granted cover. `None` is an account whose grant is not
    /// recorded.
    fn coverage(&self, account: &AccountRecord) -> Option<String> {
        match self.provider(account) {
            Err(reason) => Some(reason),
            Ok(provider) => {
                if account.credentials.granted.is_empty() {
                    return None;
                }
                let grants = |permission| {
                    provider
                        .engine
                        .profile
                        .grants(&account.credentials.granted, permission)
                };
                if !grants(Permission::MailRead) {
                    return Some(NO_PERMISSION.to_string());
                }
                Some(if grants(Permission::MailWrite) {
                    FULL_GRANT.to_string()
                } else {
                    READING_ONLY.to_string()
                })
            }
        }
    }
}

/// Run one backend call, refreshing the credential once if the provider refuses it.
async fn retrying<T, F, Fut>(
    provider: &Provider,
    account: &AccountRecord,
    act: Act,
    call: F,
) -> Result<T, RetryError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, BackendError>> + Send,
{
    match call(account.credentials.access.clone()).await {
        Err(BackendError::Credential) => {}
        other => {
            return other.map_err(|error| RetryError::Answer(backend_answer(account, act, error)));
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
        other => other.map_err(|error| RetryError::Answer(backend_answer(account, act, error))),
    }
}

fn backend_answer(account: &AccountRecord, act: Act, error: BackendError) -> String {
    match error {
        BackendError::Permission => refused(account, act),
        BackendError::Gone => "The provider no longer has what this action names.".to_string(),
        BackendError::Credential => needs_authorization(account),
        BackendError::Unconfirmed(reason) => unconfirmed(act, &reason),
        BackendError::TooLarge(limit) => format!(
            "The provider will not accept the message for its size: it states a limit of {}.",
            files::bytes_label(limit)
        ),
        BackendError::Failed(reason) => defuse_line(&reason),
    }
}

/// The answer a write keeps when the whole of it cannot be written: what happened, and — where the
/// host's budget holds it — that the answer could not be written. A write's answer opens with the
/// fact that it happened, so its first line is what the caller must not lose.
fn undelivered(answer: &str, budget: usize) -> String {
    let fact = answer.lines().next().unwrap_or_default();
    let notice = format!("{fact} The answer could not be written.");
    if notice.len() <= budget {
        notice
    } else {
        text::truncate_bytes(fact, budget).to_string()
    }
}

/// What a call the provider did not confirm reads: a message may have gone, so it must not be
/// reported as failed, and a change may have been applied. A read is never unconfirmed, so it
/// reads as the failure it is.
fn unconfirmed(act: Act, reason: &str) -> String {
    let reason = defuse_line(reason);
    match act {
        Act::Sends => format!(
            "The provider did not confirm that the message was sent: {}. It may have been sent; \
             check the account's sent mail before sending it again.",
            reason.trim_end_matches('.')
        ),
        Act::Changes => format!(
            "The provider did not confirm the change: {}. It may have been applied.",
            reason.trim_end_matches('.')
        ),
        Act::Reads => reason,
    }
}

/// The answer a provider refusal reads: a read was refused as a permission the grant does not carry,
/// and a send or a change may have been refused for the same reason, which only a new authorization
/// restores.
fn refused(account: &AccountRecord, act: Act) -> String {
    let refused = match act {
        Act::Reads => return no_permission(account, false),
        Act::Sends => "message",
        Act::Changes => "change",
    };
    format!(
        "The provider refused the {refused} as one the account's grant does not cover; authorize the \
         account {} again to allow writing.",
        defuse_line(&account.address)
    )
}

/// The answer an account whose grant does not cover the action reads; `reading` says whether it may
/// read, so that the remedy is named only where there is one.
fn no_permission(account: &AccountRecord, reading: bool) -> String {
    let state = if reading { READING_ONLY } else { NO_PERMISSION };
    format!("The account {} {state}.", defuse_line(&account.address))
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

impl<T> Outcome<T> {
    /// The answer a call returns: the value rendered, or the answer the call produced instead.
    fn rendered(self, render: impl FnOnce(T) -> String) -> String {
        match self {
            Self::Value(value) => render(value),
            Self::Answer(answer) => answer,
        }
    }
}

/// What one call does: whether it only reads, sends a message that may have gone, or changes
/// something that may have been applied.
#[derive(Clone, Copy)]
enum Act {
    /// Reads only; nothing can have been applied.
    Reads,
    /// Sends a message that may have gone.
    Sends,
    /// Changes the account in a way that may have been applied.
    Changes,
}

impl Act {
    fn permission(self) -> Permission {
        match self {
            Self::Reads => Permission::MailRead,
            Self::Sends | Self::Changes => Permission::MailWrite,
        }
    }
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
