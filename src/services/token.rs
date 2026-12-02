//! A usable access token for one account, refreshed without two callers invalidating each other.
//!
//! Within one service a per-account flight serializes the refresh. Across services over one storage
//! the conditional write is what makes it safe: a refusal is recorded only against the credential
//! that was refused, so a credential another service stored is never marked, and the loser of a
//! race re-reads and uses what the winner stored. A call that loses a race may itself answer that
//! the account needs authorizing again; the account stays healthy and the next call uses it. A
//! failure that is not a refusal leaves the account exactly as it was.
//!
//! A storage whose conditional write keeps losing is a storage that never settles: a refresh then
//! fails the call that needed it rather than reporting a credential the storage does not hold, and
//! the next call tries again.

use crate::services::authorize::{Engine, RefreshError};
use crate::services::contract::{
    AccountId, AccountRecord, AccountStore, Clock, CredentialState, Credentials,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

const EXPIRY_SKEW_SECONDS: i64 = 60;
const WRITE_ATTEMPTS: usize = 9;

/// Why no usable access token was obtained.
pub(crate) enum TokenError {
    /// The provider refused the credential; the account is marked as needing authorization.
    NeedsAuthorization,
    /// The call failed and the account is as it was.
    Failed(anyhow::Error),
}

/// The account storage as one service reads and refreshes it.
pub(crate) struct Tokens {
    engine: Arc<Engine>,
    store: Arc<dyn AccountStore>,
    clock: Arc<dyn Clock>,
    flights: Mutex<HashMap<AccountId, Arc<tokio::sync::Mutex<()>>>>,
    /// Accounts whose refresh has been tried and stated no grant, so the provider is not asked
    /// again on every call.
    unknown_grant: Mutex<HashSet<AccountId>>,
}

impl Tokens {
    pub(crate) fn new(
        engine: Arc<Engine>,
        store: Arc<dyn AccountStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            engine,
            store,
            clock,
            flights: Mutex::new(HashMap::new()),
            unknown_grant: Mutex::new(HashSet::new()),
        }
    }

    /// The account as stored after this call, with a usable access token. `force` refreshes even a
    /// credential the clock still considers live, for a provider that has just refused it.
    pub(crate) async fn access(
        &self,
        account: &AccountRecord,
        force: bool,
    ) -> Result<AccountRecord, TokenError> {
        if !force && self.usable(account) {
            return Ok(account.clone());
        }
        let flight = self.flight(&account.id());
        let _guard = flight.lock().await;
        let mut current = self.read(account).await.map_err(TokenError::Failed)?;
        // Another caller may have refreshed while this one waited for the flight.
        if self.usable(&current) && (!force || current.credentials != account.credentials) {
            return Ok(current);
        }
        if current.credentials.state == CredentialState::NeedsAuthorization {
            return Err(TokenError::NeedsAuthorization);
        }
        let credentials = match self.engine.refresh(&current.credentials).await {
            Ok(credentials) => credentials,
            Err(RefreshError::Refused) => {
                return match self.record_refusal(&current).await? {
                    Some(latest) => Ok(latest),
                    None => Err(TokenError::NeedsAuthorization),
                };
            }
            Err(RefreshError::Failed(error)) => return Err(TokenError::Failed(error)),
        };
        // Store the fresh credential over whatever is there now. A lost write is retried with the
        // same credential: refreshing again would present a token the provider retired, and the
        // retry also repairs a mark a concurrent refusal wrote.
        for _ in 0..WRITE_ATTEMPTS {
            let next = AccountRecord {
                credentials: credentials.clone(),
                ..current.clone()
            };
            match self.store.compare_and_set(Some(&current), &next).await {
                Ok(true) => return Ok(next),
                Ok(false) => {
                    current = self.read(account).await.map_err(TokenError::Failed)?;
                    if self.usable(&current) {
                        return Ok(current);
                    }
                }
                Err(error) => return Err(TokenError::Failed(error)),
            }
        }
        Err(TokenError::Failed(anyhow::anyhow!(
            "the refreshed credential could not be stored because the account kept changing"
        )))
    }

    /// Mark the credential that was refused as needing authorization. A credential another writer
    /// has replaced is left alone, whatever its expiry, and returned when it is still usable.
    async fn record_refusal(
        &self,
        refused: &AccountRecord,
    ) -> Result<Option<AccountRecord>, TokenError> {
        if self
            .store
            .compare_and_set(Some(refused), &needs_authorization(refused))
            .await
            .map_err(TokenError::Failed)?
        {
            return Ok(None);
        }
        let latest = self.read(refused).await.map_err(TokenError::Failed)?;
        Ok(self.usable(&latest).then_some(latest))
    }

    /// Record that the provider refused the account's credential, so a later `accounts` reports it
    /// without reaching the network.
    pub(crate) async fn refuse(&self, account: &AccountRecord) {
        let _ = self.record_refusal(account).await;
    }

    /// Whether the stored credential can be used now, without a refresh.
    pub(crate) fn usable(&self, account: &AccountRecord) -> bool {
        account.credentials.state == CredentialState::Usable
            && account.credentials.expires_at > self.clock.now() + EXPIRY_SKEW_SECONDS
    }

    /// Whether this service has already refreshed this account and the provider stated no grant.
    pub(crate) fn grant_unknown(&self, id: &AccountId) -> bool {
        self.unknown_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }

    /// Record that a refresh stated no grant, so the provider is not asked again on every call.
    pub(crate) fn note_grant_unknown(&self, id: &AccountId) {
        self.unknown_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone());
    }

    /// Drop what this service remembers about an account the storage no longer holds: its refresh
    /// flight and the note that its provider stated no grant.
    pub(crate) fn forget(&self, id: &AccountId) {
        self.flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        self.unknown_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }

    fn flight(&self, id: &AccountId) -> Arc<tokio::sync::Mutex<()>> {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flights
            .entry(id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn read(&self, account: &AccountRecord) -> anyhow::Result<AccountRecord> {
        self.store
            .get(&account.id())
            .await?
            .ok_or_else(|| anyhow::anyhow!("the account is no longer stored"))
    }
}

fn needs_authorization(record: &AccountRecord) -> AccountRecord {
    AccountRecord {
        credentials: Credentials {
            state: CredentialState::NeedsAuthorization,
            ..record.credentials.clone()
        },
        ..record.clone()
    }
}
