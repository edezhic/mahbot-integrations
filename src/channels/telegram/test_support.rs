//! Host doubles for the Telegram tests: the intake record, the relay's live state, staging,
//! outbound http, the credential and the wind-down, each with the observable state a check reads.

use crate::channels::contract::{
    BurstRecord, ChannelCredential, IntakeJournal, IntakeLedger, LocalRelay, OutboundHttp,
    RelayMode, Staging, UnwrapPoison, WindDown,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Install the ring crypto provider reqwest's `rustls-no-provider` path needs before a client is
/// built. Idempotent, so a double may call it for every client.
pub(crate) fn install_http_provider() {
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// The host's outbound http, building the same real clients a host would and recording every
/// address its guard screened.
#[derive(Default)]
pub(crate) struct TestHttp {
    screened: Mutex<Vec<String>>,
}

impl TestHttp {
    pub(crate) fn screened(&self) -> Vec<String> {
        self.screened.lock().unwrap_poison().clone()
    }

    fn build(bound: Duration, redirect: reqwest::redirect::Policy) -> reqwest::Client {
        install_http_provider();
        reqwest::Client::builder()
            .timeout(bound)
            .connect_timeout(Duration::from_secs(10))
            .redirect(redirect)
            .build()
            .expect("the test client builds")
    }
}

#[async_trait]
impl OutboundHttp for TestHttp {
    fn client(&self, bound: Duration) -> reqwest::Client {
        Self::build(bound, reqwest::redirect::Policy::default())
    }

    fn client_without_redirects(&self, bound: Duration) -> reqwest::Client {
        Self::build(bound, reqwest::redirect::Policy::none())
    }

    async fn get_guarded(
        &self,
        client: &reqwest::Client,
        url: &str,
    ) -> anyhow::Result<reqwest::Response> {
        self.screened.lock().unwrap_poison().push(url.to_string());
        client
            .get(url)
            .send()
            .await
            .map_err(|error| anyhow::Error::new(error.without_url()))
    }

    async fn error_body(&self, response: reqwest::Response, _context: &str) -> String {
        response.text().await.unwrap_or_default()
    }
}

/// The local relay's live state, as a check presents it.
pub(crate) struct FakeRelay {
    pub(crate) mode: RelayMode,
    pub(crate) base: Option<String>,
    pub(crate) incoming: Option<PathBuf>,
    pub(crate) ready: bool,
}

impl FakeRelay {
    /// The relay a check presents when its state is not what the check is about: the cloud, which
    /// has no address of its own, and no incoming folder.
    pub(crate) fn cloud() -> Self {
        Self {
            mode: RelayMode::Platform,
            base: None,
            incoming: None,
            ready: true,
        }
    }
}

impl LocalRelay for FakeRelay {
    fn mode(&self) -> RelayMode {
        self.mode
    }

    fn address(&self) -> Option<String> {
        self.base.clone()
    }

    fn incoming_dir(&self) -> Option<PathBuf> {
        self.incoming.clone()
    }

    fn ready(&self) -> bool {
        self.ready
    }
}

/// A stored credential, or none.
pub(crate) struct TokenCredential(pub(crate) Option<String>);

impl ChannelCredential for TokenCredential {
    fn value(&self) -> Option<String> {
        self.0.clone()
    }
}

/// Lexical containment over the roots it is handed, with a staging root of its own created on first
/// use.
#[derive(Default)]
pub(crate) struct StagingRoot {
    root: std::sync::OnceLock<tempfile::TempDir>,
}

impl Staging for StagingRoot {
    fn root(&self) -> PathBuf {
        self.root
            .get_or_init(|| tempfile::tempdir().expect("a staging root"))
            .path()
            .to_path_buf()
    }

    fn dir_name(&self, scope: &str, id: i64) -> String {
        format!("{scope}_{id}")
    }

    fn contains(&self, path: &Path, roots: &[PathBuf]) -> bool {
        roots.iter().any(|root| path.starts_with(root))
    }
}

struct Row {
    payload: Option<serde_json::Value>,
    settled: bool,
    claimed_by: Arc<str>,
}

#[derive(Default)]
struct LedgerState {
    /// Keyed by `(account_id, update_id)`.
    rows: BTreeMap<(String, i64), Row>,
    bursts: Vec<BurstRecord>,
    record_unavailable: bool,
}

/// The intake record in memory, with the durable facts a check reads: what is held, what was
/// settled and what a released burst recorded.
#[derive(Default)]
pub(crate) struct MemLedger {
    state: Arc<Mutex<LedgerState>>,
    next_claim: AtomicU64,
}

impl MemLedger {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A handle for one run, as [`IntakeLedger::claim`] would return it.
    pub(crate) fn journal(&self, claim: &str, account: &str) -> Arc<dyn IntakeJournal> {
        self.claim(crate::channels::telegram::NAME, Arc::from(claim), account)
    }

    /// The events this account still holds, oldest first.
    pub(crate) fn held_ids(&self, account: &str) -> Vec<i64> {
        self.state
            .lock()
            .unwrap_poison()
            .rows
            .iter()
            .filter(|((owner, _), row)| owner == account && !row.settled)
            .map(|((_, id), _)| *id)
            .collect()
    }

    /// The payload of one held event.
    pub(crate) fn payload_of(&self, account: &str, id: i64) -> Option<serde_json::Value> {
        self.state
            .lock()
            .unwrap_poison()
            .rows
            .get(&(account.to_string(), id))
            .and_then(|row| row.payload.clone())
    }

    pub(crate) fn bursts(&self) -> Vec<BurstRecord> {
        self.state.lock().unwrap_poison().bursts.clone()
    }

    /// Make every record write fail, as a missing record does.
    pub(crate) fn refuse_writes(&self) {
        self.state.lock().unwrap_poison().record_unavailable = true;
    }

    pub(crate) fn allow_writes(&self) {
        self.state.lock().unwrap_poison().record_unavailable = false;
    }
}

#[async_trait]
impl IntakeLedger for MemLedger {
    fn claim(
        &self,
        _channel: &'static str,
        claim: Arc<str>,
        account_id: &str,
    ) -> Arc<dyn IntakeJournal> {
        Arc::new(MemJournal {
            state: Arc::clone(&self.state),
            claim,
            account: account_id.to_string(),
        })
    }

    async fn age_out(&self, _channel: &'static str) -> anyhow::Result<u64> {
        Ok(0)
    }

    fn new_claim(&self) -> String {
        format!("claim-{}", self.next_claim.fetch_add(1, Ordering::Relaxed))
    }
}

/// One run's handle onto [`MemLedger`], sharing the same record.
struct MemJournal {
    state: Arc<Mutex<LedgerState>>,
    claim: Arc<str>,
    account: String,
}

#[async_trait]
impl IntakeJournal for MemJournal {
    fn account_id(&self) -> &str {
        &self.account
    }

    async fn hold(&self, updates: &[&serde_json::Value]) -> anyhow::Result<Vec<i64>> {
        let mut state = self.state.lock().unwrap_poison();
        if state.record_unavailable {
            anyhow::bail!("the intake record is unavailable");
        }
        let ids: Vec<i64> = updates
            .iter()
            .map(|update| {
                update
                    .get("update_id")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| anyhow::anyhow!("an update carries no integer update_id"))
            })
            .collect::<anyhow::Result<_>>()?;
        let mut recorded = Vec::new();
        for (update, id) in updates.iter().zip(ids) {
            let key = (self.account.clone(), id);
            if state.rows.contains_key(&key) {
                continue;
            }
            state.rows.insert(
                key,
                Row {
                    payload: Some((*update).clone()),
                    settled: false,
                    claimed_by: Arc::clone(&self.claim),
                },
            );
            recorded.push(id);
        }
        Ok(recorded)
    }

    async fn settle(&self, ids: &[i64]) -> bool {
        let mut state = self.state.lock().unwrap_poison();
        for id in ids {
            if let Some(row) = state.rows.get_mut(&(self.account.clone(), *id)) {
                row.settled = true;
                row.payload = None;
            }
        }
        true
    }

    async fn settle_keeping_payload(&self, ids: &[i64]) -> bool {
        let mut state = self.state.lock().unwrap_poison();
        for id in ids {
            if let Some(row) = state.rows.get_mut(&(self.account.clone(), *id)) {
                row.settled = true;
            }
        }
        true
    }

    async fn take_over(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let mut state = self.state.lock().unwrap_poison();
        let mut taken = Vec::new();
        for ((account, _), row) in &mut state.rows {
            if account != &self.account || row.settled || row.claimed_by == self.claim {
                continue;
            }
            row.claimed_by = Arc::clone(&self.claim);
            if let Some(payload) = &row.payload {
                taken.push(payload.clone());
            }
        }
        Ok(taken)
    }

    async fn record_burst(&self, record: &BurstRecord) {
        self.state
            .lock()
            .unwrap_poison()
            .bursts
            .push(record.clone());
    }
}

/// The host's wind-down, as a check drives it.
#[derive(Default)]
pub(crate) struct TestWindDown {
    draining: AtomicBool,
    aborting: AtomicBool,
}

impl TestWindDown {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn begin_draining(&self) {
        self.aborting.store(true, Ordering::SeqCst);
        self.draining.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl WindDown for TestWindDown {
    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    fn is_aborting(&self) -> bool {
        self.aborting.load(Ordering::SeqCst)
    }

    async fn draining(&self) {
        while !self.is_draining() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stopped(&self) {
        std::future::pending::<()>().await;
    }

    async fn pause(&self, duration: Duration) {
        let until = tokio::time::Instant::now() + duration;
        while !self.is_draining() {
            let now = tokio::time::Instant::now();
            if now >= until {
                return;
            }
            tokio::time::sleep_until((now + Duration::from_millis(10)).min(until)).await;
        }
    }
}
