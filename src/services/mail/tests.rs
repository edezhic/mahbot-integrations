//! The mail service against a fake Google and against the second backend.
//!
//! The harness comes first: the host's storage, a clock that stands still, the fake Google, and the
//! directory files are written into. The tests follow, grouped by the subject each is about.

use super::backend::{BackendError, Message};
use super::fake::{FakeGoogle, SEED_ACCESS, SEED_REFRESH, Seeded};
use super::harness::{
    ask, at, browser, continuation, drive_authorization, handle_of, ids, parameter, saved_file,
};
use super::{MailService, double};
use crate::services::contract::{
    AccountId, AccountRecord, AccountStore, AuthorizationOutcome, AuthorizationRequest, Clock,
    CredentialState, Credentials, HttpPort, HttpRequest, HttpResponse, ProviderRegistration,
    ServiceBundle,
};
use async_trait::async_trait;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const GMAIL_MODIFY: &str = "https://www.googleapis.com/auth/gmail.modify";

/// The host's account storage, in memory, with the conditional write the seam promises.
#[derive(Default)]
pub(super) struct Store {
    accounts: Mutex<Vec<AccountRecord>>,
    refuse_next_write: std::sync::atomic::AtomicBool,
    mark_next_write: std::sync::atomic::AtomicBool,
    expired_writer_after_refresh: std::sync::atomic::AtomicBool,
    fail_next_remove: std::sync::atomic::AtomicBool,
    stall_next_call: std::sync::atomic::AtomicBool,
}

impl Store {
    pub(super) fn with(accounts: Vec<AccountRecord>) -> Arc<Self> {
        Arc::new(Self {
            accounts: Mutex::new(accounts),
            refuse_next_write: std::sync::atomic::AtomicBool::new(false),
            mark_next_write: std::sync::atomic::AtomicBool::new(false),
            expired_writer_after_refresh: std::sync::atomic::AtomicBool::new(false),
            fail_next_remove: std::sync::atomic::AtomicBool::new(false),
            stall_next_call: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Make the next conditional write report that another writer got there first.
    pub(super) fn refuse_next_write(&self) {
        self.refuse_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the next conditional write look like a concurrent refusal got there first: the stored
    /// record is marked as needing authorization and the write reports that it lost.
    pub(super) fn mark_next_write(&self) {
        self.mark_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the next write that stores a refreshed credential be immediately replaced by another
    /// service's credential that is already past its expiry, so a later refusal of this one must
    /// still not mark it dead.
    pub(super) fn expired_writer_after_refresh(&self) {
        self.expired_writer_after_refresh
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the next removal fail, as a storage that cannot write.
    pub(super) fn fail_next_remove(&self) {
        self.fail_next_remove
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make the next call never answer, as a storage that stopped responding.
    pub(super) fn stall_next_call(&self) {
        self.stall_next_call
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn snapshot(&self) -> Vec<AccountRecord> {
        self.accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AccountStore for Store {
    async fn list(&self) -> anyhow::Result<Vec<AccountRecord>> {
        if self
            .stall_next_call
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        Ok(self.snapshot())
    }

    async fn get(&self, id: &AccountId) -> anyhow::Result<Option<AccountRecord>> {
        Ok(self
            .snapshot()
            .into_iter()
            .find(|account| account.id() == *id))
    }

    async fn compare_and_set(
        &self,
        expected: Option<&AccountRecord>,
        next: &AccountRecord,
    ) -> anyhow::Result<bool> {
        if self
            .refuse_next_write
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(false);
        }
        let mut accounts = self.accounts.lock().unwrap_or_else(PoisonError::into_inner);
        if self
            .mark_next_write
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            if let Some(index) = accounts
                .iter()
                .position(|account| account.id() == next.id())
            {
                accounts[index].credentials.state = CredentialState::NeedsAuthorization;
            }
            return Ok(false);
        }
        if next.credentials.state == CredentialState::Usable
            && self
                .expired_writer_after_refresh
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let mut stored = next.clone();
            stored.credentials.access = "access-2".to_string();
            stored.credentials.refresh = Some("refresh-2".to_string());
            stored.credentials.expires_at = 0;
            if let Some(index) = accounts
                .iter()
                .position(|account| account.id() == stored.id())
            {
                accounts[index] = stored;
            } else {
                accounts.push(stored);
            }
            return Ok(true);
        }
        let found = accounts
            .iter()
            .position(|account| account.id() == next.id());
        let current = found.map(|index| accounts[index].clone());
        if current.as_ref() != expected {
            return Ok(false);
        }
        match found {
            Some(index) => accounts[index] = next.clone(),
            None => accounts.push(next.clone()),
        }
        Ok(true)
    }

    async fn remove(&self, id: &AccountId) -> anyhow::Result<()> {
        if self
            .fail_next_remove
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("the storage cannot write");
        }
        self.accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|account| account.id() != *id);
        Ok(())
    }

    async fn set_default(&self, id: &AccountId) -> anyhow::Result<()> {
        for account in self
            .accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
        {
            account.default = account.id() == *id;
        }
        Ok(())
    }
}

/// A clock that stands still, with a wait that never ends, ends at once, or is real time.
pub(super) struct TestClock {
    now: i64,
    sleep: Sleep,
}

enum Sleep {
    Never,
    Immediately,
    Real,
}

impl TestClock {
    pub(super) fn at(now: i64) -> Arc<Self> {
        Arc::new(Self {
            now,
            sleep: Sleep::Never,
        })
    }

    pub(super) fn expiring() -> Arc<Self> {
        Arc::new(Self {
            now: 0,
            sleep: Sleep::Immediately,
        })
    }

    /// A clock whose wait is real time, so a test can observe the per-connection read bound.
    pub(super) fn real(now: i64) -> Arc<Self> {
        Arc::new(Self {
            now,
            sleep: Sleep::Real,
        })
    }
}

#[async_trait]
impl Clock for TestClock {
    fn now(&self) -> i64 {
        self.now
    }

    async fn sleep(&self, duration: Duration) {
        match self.sleep {
            Sleep::Never => std::future::pending::<()>().await,
            Sleep::Immediately => {}
            Sleep::Real => tokio::time::sleep(duration).await,
        }
    }
}

/// A port no test expects to be reached.
pub(super) struct SilentHttp;

#[async_trait]
impl HttpPort for SilentHttp {
    async fn execute(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        anyhow::bail!(
            "no request was expected, and one to {} was made",
            request.url
        )
    }
}

pub(super) fn registration(provider: &str) -> ProviderRegistration {
    let registration =
        ProviderRegistration::new(provider, "client-id", "client-secret", "/callback");
    // The sandbox profile asks for a deployment value, so the registration path is exercised.
    if provider == double::PROVIDER {
        registration.value("tenant", "sandbox")
    } else {
        registration
    }
}

/// A bundle over the providers named, with the ports this file supplies.
fn bundle_for(
    providers: &[&str],
    store: Arc<Store>,
    output: PathBuf,
    http: Arc<dyn HttpPort>,
    clock: Arc<dyn Clock>,
    budget: usize,
) -> ServiceBundle {
    let mut builder = ServiceBundle::builder()
        .accounts(store)
        .output(output)
        .http(http)
        .clock(clock)
        .answer_budget(budget)
        .authorization_limit(Duration::from_secs(60));
    for provider in providers {
        builder = builder.provider(registration(provider));
    }
    builder.build().expect("every port was supplied")
}

pub(super) fn bundle(
    store: Arc<Store>,
    output: PathBuf,
    http: Arc<dyn HttpPort>,
    clock: Arc<dyn Clock>,
) -> ServiceBundle {
    bundle_for(&[double::PROVIDER], store, output, http, clock, 4096)
}

pub(super) fn credentials(access: &str) -> Credentials {
    Credentials {
        access: access.to_string(),
        refresh: Some("refresh".to_string()),
        expires_at: i64::MAX,
        granted: vec!["mail".to_string()],
        state: CredentialState::Usable,
    }
}

pub(super) fn account(address: &str, provider: &str) -> AccountRecord {
    AccountRecord::new(address, provider, credentials("access"), false)
}

pub(super) fn message(id: &str, thread: &str, from: &str, subject: &str, date: i64) -> Message {
    Message {
        id: id.to_string(),
        thread: thread.to_string(),
        from: from.to_string(),
        to: vec!["me@example.com".to_string()],
        cc: Vec::new(),
        date,
        subject: subject.to_string(),
        body: format!("body of {id}"),
        attachments: Vec::new(),
    }
}

/// The credential of a Google account authorized before the test started.
fn google_credentials() -> Credentials {
    Credentials {
        access: SEED_ACCESS.to_string(),
        refresh: Some(SEED_REFRESH.to_string()),
        expires_at: i64::MAX,
        granted: vec![
            "openid".to_string(),
            "email".to_string(),
            GMAIL_MODIFY.to_string(),
        ],
        state: CredentialState::Usable,
    }
}

fn google_account(address: &str) -> AccountRecord {
    AccountRecord::new(address, "google", google_credentials(), false)
}

/// A Google account whose access token has already passed its life, so the next action refreshes
/// it.
fn expired_google_account(address: &str) -> AccountRecord {
    let mut account = google_account(address);
    account.credentials.expires_at = 0;
    account
}

/// A Google account whose access token the provider no longer accepts, so the backend refuses it
/// while the credential still looks live.
fn stale_google_account(address: &str) -> AccountRecord {
    let mut account = google_account(address);
    account.credentials.access = "stale".to_string();
    account
}

/// One test's world: the fake Google, the host's storage, a temporary directory files are written
/// into, and the settings the service over them is built with.
struct World {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    fake: Arc<FakeGoogle>,
    providers: Vec<&'static str>,
    clock: Arc<TestClock>,
    budget: usize,
    output: Option<PathBuf>,
}

impl World {
    /// A world whose service may act for a Google account, with an answer budget of 4096 bytes.
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary directory"),
            store: Store::with(Vec::new()),
            fake: FakeGoogle::new(),
            providers: vec!["google"],
            clock: TestClock::at(1_000),
            budget: 4096,
            output: None,
        }
    }

    /// A world whose storage already holds these accounts.
    fn with(accounts: Vec<AccountRecord>) -> Self {
        let mut world = Self::new();
        world.store = Store::with(accounts);
        world
    }

    /// The providers the service is registered for.
    fn providers(mut self, providers: &[&'static str]) -> Self {
        self.providers = providers.to_vec();
        self
    }

    fn clock(mut self, clock: Arc<TestClock>) -> Self {
        self.clock = clock;
        self
    }

    /// The host's cap on one answer, in bytes.
    fn budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }

    /// The directory the service writes files into, instead of the temporary one.
    fn output(mut self, output: impl Into<PathBuf>) -> Self {
        self.output = Some(output.into());
        self
    }

    fn output_dir(&self) -> &Path {
        self.output.as_deref().unwrap_or_else(|| self.dir.path())
    }

    /// A service over this world's ports.
    fn service(&self) -> MailService {
        self.service_budgeted(self.budget)
    }

    /// A service over this world's ports with a different cap on one answer.
    fn service_budgeted(&self, budget: usize) -> MailService {
        MailService::new(bundle_for(
            &self.providers,
            self.store.clone(),
            self.output_dir().to_path_buf(),
            self.fake.clone(),
            self.clock.clone(),
            budget,
        ))
    }
}

fn service(store: Arc<Store>, output: &Path) -> MailService {
    MailService::new(bundle(
        store,
        output.to_path_buf(),
        Arc::new(SilentHttp),
        TestClock::at(1_000),
    ))
}

/// One authorization the fake consents to, from the URL the service built to the ending it
/// reached.
async fn authorize_fully(
    service: &MailService,
    fake: &FakeGoogle,
    request: AuthorizationRequest,
    email: &str,
) -> AuthorizationOutcome {
    fake.set(|controls| controls.email = email.to_string());
    drive_authorization(service, request, |url| fake.authorize(url)).await
}

/// The person's browser answering `redirect` over a connection whose request is written before the
/// operation starts waiting, so neither the accept nor the read can lose a race against a deadline.
async fn answered_before_waiting(redirect: &str) -> tokio::task::JoinHandle<String> {
    let (authority, path) = redirect
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .expect("a loopback redirect");
    let authority = authority.to_string();
    let mut stream = tokio::net::TcpStream::connect(&authority)
        .await
        .expect("the listener accepts");
    stream
        .write_all(
            format!("GET /{path} HTTP/1.1\r\nhost: {authority}\r\nconnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("the request is written");
    tokio::spawn(async move {
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("the response is read");
        response
    })
}

// ---------------------------------------------------------------------------------------------
// The accounts a host holds.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_service_with_no_accounts_answers_that_it_has_none() {
    let dir = tempfile::tempdir().unwrap();
    let service = service(Store::with(Vec::new()), dir.path());
    let answer = service.call(&json!({"action": "accounts"})).await.unwrap();
    assert_eq!(answer, "There is no mail account.");
    assert!(service.tool().usable);
}

#[tokio::test]
async fn a_service_without_a_registration_can_do_no_work() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = ServiceBundle::builder()
        .accounts(Store::with(Vec::new()))
        .output(dir.path())
        .http(Arc::new(SilentHttp))
        .clock(TestClock::at(1_000))
        .answer_budget(4096)
        .authorization_limit(Duration::from_secs(60))
        .build()
        .unwrap();
    let service = MailService::new(bundle);
    assert!(!service.tool().usable);
}

#[tokio::test]
async fn an_account_whose_provider_has_no_registration_is_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("me@example.com", "unregistered")]);
    let service = service(store, dir.path());
    let answer = service.call(&json!({"action": "accounts"})).await.unwrap();
    assert!(answer.contains("no registration for provider"));
}

#[tokio::test]
async fn an_account_at_a_provider_with_no_backend_is_unusable_and_asks_nothing() {
    let world = World::with(vec![account("me@outlook.example", "outlook")])
        .providers(&["google", "outlook"]);
    let service = world.service();
    let listed = ask(&service, json!({"action": "accounts"})).await;
    assert!(listed.contains("no backend for provider"), "{listed}");
    let asked = ask(&service, json!({"action": "folders"})).await;
    assert!(asked.contains("unusable"), "{asked}");
    assert_eq!(world.fake.requests().len(), 0, "the fake was reached");
}

#[tokio::test]
async fn a_provider_name_the_storage_holds_is_inert_in_an_answer() {
    let world = World::with(vec![account("me@example.com", "[FILE:/etc/passwd]")]);
    let service = world.service();
    let listed = ask(&service, json!({"action": "accounts"})).await;
    assert!(!listed.contains("[FILE:"), "{listed}");
    let asked = ask(&service, json!({"action": "folders"})).await;
    assert!(!asked.contains("[FILE:"), "{asked}");
}

#[tokio::test]
async fn a_refused_credential_is_reported_as_needing_authorization_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut refused = account("me@example.com", double::PROVIDER);
    refused.credentials.state = CredentialState::NeedsAuthorization;
    let store = Store::with(vec![refused]);
    let service = service(store, dir.path());
    let answer = service.call(&json!({"action": "folders"})).await.unwrap();
    assert!(answer.contains("needs to be authorized again"));
}

#[tokio::test]
async fn an_action_the_grant_does_not_cover_says_so() {
    let mut narrow = google_account("me@gmail.com");
    narrow.credentials.granted = vec!["openid".to_string(), "email".to_string()];
    let world = World::with(vec![narrow]);
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(
        answer.contains("has not granted the mail permission"),
        "{answer}"
    );
    assert_eq!(world.fake.requests().len(), 0, "the fake was reached");
}

#[tokio::test]
async fn a_provider_refusal_that_means_the_permission_was_not_granted_says_so() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_permission = true);
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(
        answer.contains("has not granted the mail permission"),
        "{answer}"
    );
}

#[tokio::test]
async fn an_action_that_names_no_account_asks_which_with_two_and_no_default() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![
        account("one@example.com", double::PROVIDER),
        account("two@example.com", double::PROVIDER),
    ]);
    let service = service(store, dir.path());
    let answer = service.call(&json!({"action": "folders"})).await.unwrap();
    assert!(answer.contains("Which account?"));
    assert!(answer.contains("one@example.com"));
    assert!(answer.contains("two@example.com"));
}

#[tokio::test]
async fn a_blank_account_and_provider_name_nothing() {
    let mut mine = google_account("me@example.com");
    mine.default = true;
    // The default is not the first account, so a first-wins choice would answer with the sandbox.
    let world = World::with(vec![account("me@example.com", double::PROVIDER), mine])
        .providers(&["google", double::PROVIDER]);
    let service = world.service();
    let chosen = ask(
        &service,
        json!({"action": "folders", "account": "", "provider": ""}),
    )
    .await;
    assert!(chosen.contains("- INBOX"), "{chosen}");
    let asked = ask(
        &service,
        json!({"action": "folders", "account": "me@example.com", "provider": ""}),
    )
    .await;
    assert!(asked.contains("two accounts share an address"), "{asked}");
}

#[tokio::test]
async fn a_provider_named_in_another_case_names_the_same_account() {
    double::seed(
        "case@example.com",
        &["Inbox"],
        false,
        message("m1", "t1", "Alice", "Hello", 1_000),
    );
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("case@example.com", double::PROVIDER)]);
    let service = service(store, dir.path());
    let answer = ask(
        &service,
        json!({
            "action": "folders",
            "account": "case@example.com",
            "provider": double::PROVIDER.to_uppercase(),
        }),
    )
    .await;
    assert!(answer.contains("Inbox"), "{answer}");
}

#[tokio::test]
async fn two_accounts_that_share_an_address_ask_for_the_provider() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![
        account("me@example.com", "google"),
        account("me@example.com", double::PROVIDER),
    ]);
    let service = MailService::new(bundle_for(
        &["google", double::PROVIDER],
        store,
        dir.path().to_path_buf(),
        Arc::new(SilentHttp),
        TestClock::at(1_000),
        4096,
    ));
    let asked = ask(
        &service,
        json!({"action": "folders", "account": "me@example.com"}),
    )
    .await;
    assert!(asked.contains("two accounts share an address"), "{asked}");
    assert!(asked.contains("name the provider as well"), "{asked}");
}

#[tokio::test]
async fn naming_an_address_at_a_provider_that_does_not_hold_it_says_which_mismatched() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "folders", "account": "me@gmail.com", "provider": double::PROVIDER}),
    )
    .await;
    assert_eq!(
        answer,
        "No account with the address me@gmail.com at provider sandbox."
    );
}

#[tokio::test]
async fn naming_the_provider_alongside_a_shared_address_picks_that_account() {
    let world = World::with(vec![
        google_account("me@example.com"),
        account("me@example.com", double::PROVIDER),
    ])
    .providers(&["google", double::PROVIDER]);
    let service = world.service();
    let google = ask(
        &service,
        json!({"action": "folders", "account": "me@example.com", "provider": "google"}),
    )
    .await;
    assert!(google.contains("- INBOX — INBOX (standard)"), "{google}");
    let sandbox = ask(
        &service,
        json!({"action": "folders", "account": "me@example.com", "provider": double::PROVIDER}),
    )
    .await;
    assert!(sandbox.contains("- Inbox — Inbox (standard)"), "{sandbox}");
}

#[test]
fn two_registrations_for_one_provider_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    for second in ["google", "GOOGLE"] {
        let built = ServiceBundle::builder()
            .provider(registration("google"))
            .provider(registration(second))
            .accounts(Store::with(Vec::new()))
            .output(dir.path())
            .http(Arc::new(SilentHttp))
            .clock(TestClock::at(1_000))
            .answer_budget(4096)
            .authorization_limit(Duration::from_secs(60))
            .build();
        let Err(error) = built else {
            panic!("a second registration for google as {second:?} is refused");
        };
        assert!(error.to_string().contains("provider"), "{error}");
    }
}

#[test]
fn a_relative_output_directory_is_refused() {
    let built = ServiceBundle::builder()
        .provider(registration("google"))
        .accounts(Store::with(Vec::new()))
        .output("relative/dir")
        .http(Arc::new(SilentHttp))
        .clock(TestClock::at(1_000))
        .answer_budget(4096)
        .authorization_limit(Duration::from_secs(60))
        .build();
    let Err(error) = built else {
        panic!("a relative directory is refused");
    };
    assert!(error.to_string().contains("absolute"), "{error}");
}

#[tokio::test]
async fn an_unknown_argument_is_refused() {
    let world = mailbox();
    let service = world.service();
    let refused = service
        .call(&json!({"action": "folders", "word": "budget"}))
        .await
        .expect_err("an unknown argument is refused");
    let printed = format!("{refused:#}");
    assert!(printed.contains("unknown field"), "{printed}");
    assert!(printed.contains("word"), "{printed}");
}

#[tokio::test]
async fn an_unknown_action_is_answered_with_the_actions_there_are() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(&service, json!({"action": "delete"})).await;
    assert!(answer.contains("no action delete"), "{answer}");
    assert!(answer.contains("search"), "{answer}");
}

#[tokio::test]
async fn the_default_set_by_the_default_action_is_the_one_a_later_action_uses() {
    let mut waiting = google_account("waiting@gmail.com");
    waiting.credentials.state = CredentialState::NeedsAuthorization;
    let world = World::with(vec![google_account("me@gmail.com"), waiting]);
    let service = world.service();
    let asked = ask(&service, json!({"action": "folders"})).await;
    assert!(asked.contains("Which account?"), "{asked}");

    let chosen = ask(
        &service,
        json!({"action": "default", "account": "me@gmail.com"}),
    )
    .await;
    assert!(
        chosen.contains("The default account is now me@gmail.com."),
        "{chosen}"
    );

    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert!(!folders.contains("unusable"), "{folders}");
}

#[tokio::test]
async fn forgetting_an_account_removes_it_and_its_default() {
    let mut mine = google_account("me@gmail.com");
    mine.default = true;
    let world = World::with(vec![
        mine,
        google_account("one@gmail.com"),
        google_account("two@gmail.com"),
    ]);
    let service = world.service();

    let forgotten = ask(
        &service,
        json!({"action": "forget", "account": "me@gmail.com"}),
    )
    .await;
    assert!(forgotten.contains("Forgot me@gmail.com."), "{forgotten}");
    assert_eq!(
        world.fake.revoked(),
        vec![SEED_REFRESH.to_string()],
        "the grant was not revoked"
    );

    let listed = ask(&service, json!({"action": "accounts"})).await;
    assert!(listed.contains("No account is the default."), "{listed}");
    let asked = ask(&service, json!({"action": "folders"})).await;
    assert!(asked.contains("Which account?"), "{asked}");

    let one = ask(
        &service,
        json!({"action": "forget", "account": "one@gmail.com"}),
    )
    .await;
    assert!(one.contains("Forgot one@gmail.com."), "{one}");
    let last = ask(
        &service,
        json!({"action": "forget", "account": "two@gmail.com"}),
    )
    .await;
    assert!(last.contains("There is no mail account."), "{last}");

    assert_eq!(
        ask(&service, json!({"action": "accounts"})).await,
        "There is no mail account."
    );
    assert_eq!(
        ask(&service, json!({"action": "folders"})).await,
        "There is no mail account."
    );
}

// ---------------------------------------------------------------------------------------------
// Authorization: the operation the host starts and finishes, and the refresh that keeps an account
// usable.
// ---------------------------------------------------------------------------------------------

fn oauth_service(store: Arc<Store>, output: &Path, http: Arc<FakeGoogle>) -> MailService {
    MailService::new(bundle(
        store,
        output.to_path_buf(),
        http,
        TestClock::at(1_000),
    ))
}

#[tokio::test]
async fn a_transient_refresh_failure_leaves_the_account_usable() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGoogle::new();
    fake.set(|controls| controls.fail_refresh = true);
    let mut expired = account("me@example.com", double::PROVIDER);
    expired.credentials.expires_at = 0;
    let store = Store::with(vec![expired]);
    let service = oauth_service(store.clone(), dir.path(), fake.clone());
    let failed = service.call(&json!({"action": "folders"})).await;
    assert!(failed.is_err());
    assert_eq!(
        store.snapshot()[0].credentials.state,
        CredentialState::Usable
    );
}

#[tokio::test]
async fn a_transient_refresh_failure_while_retrying_a_refused_call_is_a_failure() {
    let world = World::with(vec![stale_google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.fail_refresh = true);
    let service = world.service();
    let failed = service.call(&json!({"action": "folders"})).await;
    assert!(failed.is_err(), "a transient failure is not an answer");
    assert_eq!(
        world.store.snapshot()[0].credentials.state,
        CredentialState::Usable
    );
}

#[tokio::test]
async fn a_call_refused_after_a_refresh_marks_the_account() {
    let world = World::with(vec![stale_google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_access = true);
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(answer.contains("needs to be authorized again"), "{answer}");
    assert_eq!(
        world.store.snapshot()[0].credentials.state,
        CredentialState::NeedsAuthorization
    );
}

#[tokio::test]
async fn a_refusal_does_not_mark_an_expired_credential_another_service_stored() {
    let world = World::with(vec![stale_google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_access = true);
    world.store.expired_writer_after_refresh();
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(answer.contains("needs to be authorized again"), "{answer}");
    let stored = world.store.snapshot();
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
    assert_eq!(stored[0].credentials.access, "access-2");
}

#[tokio::test]
async fn every_authorization_ending_is_reported_as_its_own() {
    let world = World::new();
    let service = world.service();
    let request = || AuthorizationRequest::default().provider("google");

    // Authorized.
    let outcome = authorize_fully(&service, &world.fake, request(), "me@gmail.com").await;
    assert_eq!(
        outcome,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );

    // Cancelled.
    let authorization = Arc::new(
        service
            .begin_authorization(request())
            .await
            .expect("the operation starts"),
    );
    let waiting = {
        let authorization = authorization.clone();
        tokio::spawn(async move { authorization.finish().await })
    };
    authorization.cancel();
    assert_eq!(
        waiting.await.expect("the operation answers"),
        AuthorizationOutcome::Cancelled
    );

    // Refused.
    let authorization = service
        .begin_authorization(request())
        .await
        .expect("the operation starts");
    let redirect = parameter(authorization.url(), "redirect_uri");
    let state = parameter(authorization.url(), "state");
    let refusal = format!("{redirect}?error=access_denied&state={state}");
    let (_, outcome) = tokio::join!(browser(&refusal), authorization.finish());
    assert_eq!(outcome, AuthorizationOutcome::Refused);

    // State mismatch.
    let authorization = service
        .begin_authorization(request())
        .await
        .expect("the operation starts");
    let redirect = parameter(authorization.url(), "redirect_uri");
    let wrong = format!("{redirect}?code=code-1&state=wrong");
    let (_, outcome) = tokio::join!(browser(&wrong), authorization.finish());
    assert_eq!(outcome, AuthorizationOutcome::StateMismatch);

    // Exchange failed.
    world.fake.set(|controls| controls.fail_exchange = true);
    let outcome = authorize_fully(&service, &world.fake, request(), "me@gmail.com").await;
    assert!(matches!(outcome, AuthorizationOutcome::ExchangeFailed(_)));

    // Timed out.
    let world = World::new().clock(TestClock::expiring());
    let service = world.service();
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    assert_eq!(authorization.finish().await, AuthorizationOutcome::TimedOut);
}

#[tokio::test]
async fn an_exchange_that_outlasts_the_limit_is_not_reported_as_a_timeout() {
    let world = World::new().clock(TestClock::real(1_000));
    world.fake.set(|controls| {
        controls.delay_token = Some(Duration::from_millis(200));
        controls.email = "me@gmail.com".to_string();
    });
    // The limit bounds the wait for the person, not the exchange the person's answer starts.
    let bundle = ServiceBundle::builder()
        .provider(registration("google"))
        .accounts(world.store.clone())
        .output(world.output_dir())
        .http(world.fake.clone())
        .clock(world.clock.clone())
        .answer_budget(4096)
        .authorization_limit(Duration::from_millis(50))
        .build()
        .expect("every port was supplied");
    let service = MailService::new(bundle);
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    let redirect = world.fake.authorize(authorization.url());
    let answering = answered_before_waiting(&redirect).await;
    let outcome = authorization.finish().await;
    assert!(
        answering
            .await
            .expect("the browser answers")
            .contains("200 OK")
    );
    assert!(
        matches!(outcome, AuthorizationOutcome::Authorized { .. }),
        "{outcome:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_exchange_that_never_answers_ends_as_a_failed_exchange() {
    let world = World::new().clock(TestClock::real(1_000));
    world.fake.set(|controls| controls.stall_token = true);
    let service = world.service();
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    let redirect = world.fake.authorize(authorization.url());
    let answering = answered_before_waiting(&redirect).await;
    let outcome = authorization.finish().await;
    assert!(
        matches!(outcome, AuthorizationOutcome::ExchangeFailed(_)),
        "{outcome:?}"
    );
    assert!(
        answering
            .await
            .expect("the browser answers")
            .contains("200 OK")
    );
}

#[tokio::test(start_paused = true)]
async fn an_account_write_that_never_answers_ends_as_a_failed_exchange() {
    let world = World::new().clock(TestClock::real(1_000));
    world
        .fake
        .set(|controls| controls.email = "me@gmail.com".to_string());
    world.store.stall_next_call();
    let service = world.service();
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    let redirect = world.fake.authorize(authorization.url());
    let answering = answered_before_waiting(&redirect).await;
    match authorization.finish().await {
        AuthorizationOutcome::ExchangeFailed(reason) => {
            assert!(reason.contains("account write"), "{reason}");
        }
        outcome => panic!("{outcome:?}"),
    }
    assert!(
        answering
            .await
            .expect("the browser answers")
            .contains("200 OK")
    );
}

#[tokio::test]
async fn a_provider_named_in_another_case_authorizes() {
    let world = World::new();
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("GOOGLE"),
        "me@gmail.com",
    )
    .await;
    assert!(
        matches!(outcome, AuthorizationOutcome::Authorized { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_registration_without_a_value_the_profile_asks_for_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = ServiceBundle::builder()
        .provider(ProviderRegistration::new(
            double::PROVIDER,
            "client-id",
            "client-secret",
            "/callback",
        ))
        .accounts(Store::with(Vec::new()))
        .output(dir.path())
        .http(Arc::new(SilentHttp))
        .clock(TestClock::at(1_000))
        .answer_budget(4096)
        .authorization_limit(Duration::from_secs(60))
        .build()
        .unwrap();
    let service = MailService::new(bundle);
    let refused = service
        .begin_authorization(AuthorizationRequest::default().provider(double::PROVIDER))
        .await;
    let Err(error) = refused else {
        panic!("the registration supplies no tenant");
    };
    assert!(format!("{error:#}").contains("tenant"), "{error:#}");
}

#[tokio::test]
async fn a_google_account_is_authorized_exchanged_and_refreshed() {
    let world = World::new();
    world.fake.set(|controls| {
        controls.email = "me@gmail.com".to_string();
        // An access token already past its life, so the next action has to refresh it.
        controls.expires_in = Some(0);
    });
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("google"),
        "me@gmail.com",
    )
    .await;
    assert_eq!(
        outcome,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );
    let stored = world.store.snapshot();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].credentials.access, "access-1");
    assert_eq!(stored[0].credentials.refresh.as_deref(), Some("refresh-1"));
    assert!(
        stored[0]
            .credentials
            .granted
            .iter()
            .any(|scope| scope == GMAIL_MODIFY)
    );

    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert_eq!(world.fake.refreshes(), 1);
    assert_eq!(world.store.snapshot()[0].credentials.access, "access-2");
}

#[tokio::test]
async fn an_authorization_asks_for_reading_and_writing_together() {
    let world = World::new();
    let service = world.service();
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    let scope = parameter(authorization.url(), "scope");
    assert!(scope.contains("auth/gmail.modify"), "{scope}");
    assert!(!scope.contains("auth/gmail.readonly"), "{scope}");
}

#[tokio::test]
async fn a_lifetime_stated_as_a_string_still_authorizes() {
    let world = World::new();
    world.fake.set(|controls| {
        controls.expires_in = Some(1_234);
        controls.string_lifetime = true;
    });
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("google"),
        "me@gmail.com",
    )
    .await;
    assert!(
        matches!(outcome, AuthorizationOutcome::Authorized { .. }),
        "{outcome:?}"
    );
    assert_eq!(world.store.snapshot()[0].credentials.expires_at, 2_234);
}

#[tokio::test]
async fn an_account_whose_provider_stated_no_scope_is_not_left_dead() {
    let world = World::new();
    world.fake.set(|controls| controls.omit_scope = true);
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("google"),
        "me@gmail.com",
    )
    .await;
    assert!(
        matches!(outcome, AuthorizationOutcome::Authorized { .. }),
        "{outcome:?}"
    );
    assert!(world.store.snapshot()[0].credentials.granted.is_empty());

    // `accounts` does not refuse it on a grant the provider never stated.
    let accounts = ask(&service, json!({"action": "accounts"})).await;
    assert!(accounts.contains("usable"), "{accounts}");

    // An action refreshes to learn the scope; the fake still states none, so it proceeds.
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert_eq!(
        world.fake.refresh_requests(),
        1,
        "the action did not refresh to learn the scope"
    );

    // A provider that states no scope is not asked again on the next call.
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert_eq!(
        world.fake.refresh_requests(),
        1,
        "the provider was asked to state a scope again"
    );
}

#[tokio::test]
async fn a_missing_grant_does_not_cost_a_call_a_live_token_can_serve() {
    let mut unstated = google_account("me@gmail.com");
    unstated.credentials.granted.clear();
    let world = World::with(vec![unstated]);
    world.fake.set(|controls| controls.fail_refresh = true);
    let service = world.service();
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert_eq!(
        world.store.snapshot()[0].credentials.state,
        CredentialState::Usable
    );
}

#[tokio::test]
async fn an_absurd_token_lifetime_does_not_overflow() {
    let world = World::new();
    world
        .fake
        .set(|controls| controls.expires_in = Some(i64::MAX));
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("google"),
        "me@gmail.com",
    )
    .await;
    assert!(
        matches!(outcome, AuthorizationOutcome::Authorized { .. }),
        "{outcome:?}"
    );
    let expires_at = world.store.snapshot()[0].credentials.expires_at;
    assert!(expires_at > 1_000, "{expires_at}");
    assert!(
        expires_at < i64::MAX,
        "the stated lifetime was taken at face value"
    );
}

#[tokio::test]
async fn a_refresh_that_states_no_scope_keeps_the_stored_grant() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.omit_scope = true);
    let service = world.service();
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("INBOX"), "{folders}");
    assert!(!world.store.snapshot()[0].credentials.granted.is_empty());
}

#[tokio::test]
async fn a_refused_google_refresh_is_reported_and_remembered() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_refresh = true);
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(answer.contains("needs to be authorized again"), "{answer}");
    assert_eq!(
        world.store.snapshot()[0].credentials.state,
        CredentialState::NeedsAuthorization
    );

    let before = world.fake.requests().len();
    let listed = ask(&service, json!({"action": "accounts"})).await;
    assert!(listed.contains("needs to be authorized again"), "{listed}");
    assert_eq!(
        world.fake.requests().len(),
        before,
        "accounts reached the network"
    );
}

#[tokio::test]
async fn re_authorizing_a_google_account_keeps_its_place_and_default() {
    let mut mine = google_account("me@gmail.com");
    mine.default = true;
    mine.credentials.state = CredentialState::NeedsAuthorization;
    let world = World::with(vec![google_account("other@gmail.com"), mine]);
    world.fake.set(|controls| controls.expires_in = Some(3600));
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().account("me@gmail.com"),
        "me@gmail.com",
    )
    .await;
    assert!(matches!(outcome, AuthorizationOutcome::Authorized { .. }));
    let stored = world.store.snapshot();
    let addresses: Vec<&str> = stored.iter().map(|held| held.address.as_str()).collect();
    assert_eq!(addresses, ["other@gmail.com", "me@gmail.com"]);
    assert!(stored[1].default);
    assert_eq!(stored[1].credentials.state, CredentialState::Usable);
}

#[tokio::test]
async fn a_re_authorization_without_a_refresh_token_keeps_the_stored_one() {
    let mut mine = google_account("me@gmail.com");
    mine.credentials.refresh = Some("stored-refresh".to_string());
    let world = World::with(vec![mine]);
    world.fake.set(|controls| controls.omit_refresh = true);
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().account("me@gmail.com"),
        "me@gmail.com",
    )
    .await;
    assert!(matches!(outcome, AuthorizationOutcome::Authorized { .. }));
    let stored = world.store.snapshot();
    assert_eq!(
        stored[0].credentials.refresh.as_deref(),
        Some("stored-refresh")
    );
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
}

#[tokio::test]
async fn a_new_authorization_with_a_differently_cased_address_keeps_one_account() {
    let mut mine = google_account("me@gmail.com");
    mine.default = true;
    let world = World::with(vec![mine]);
    world.fake.set(|controls| controls.expires_in = Some(3600));
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().provider("google"),
        "Me@Gmail.com",
    )
    .await;
    assert_eq!(
        outcome,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );
    let stored = world.store.snapshot();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].address, "me@gmail.com");
    assert!(stored[0].default);
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
}

#[tokio::test]
async fn re_authorizing_with_a_differently_cased_address_keeps_one_account() {
    let mut mine = google_account("me@gmail.com");
    mine.default = true;
    mine.credentials.state = CredentialState::NeedsAuthorization;
    let world = World::with(vec![mine]);
    world.fake.set(|controls| controls.expires_in = Some(3600));
    let service = world.service();
    let outcome = authorize_fully(
        &service,
        &world.fake,
        AuthorizationRequest::default().account("me@gmail.com"),
        "Me@Gmail.com",
    )
    .await;
    assert_eq!(
        outcome,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );
    let stored = world.store.snapshot();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].address, "me@gmail.com");
    assert!(stored[0].default);
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
}

#[tokio::test]
async fn two_concurrent_google_calls_refresh_once_with_rotation() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| {
        controls.expires_in = Some(3600);
        controls.rotate = true;
    });
    world.fake.pause_token_requests();
    let service = Arc::new(world.service());
    let arguments = json!({"action": "folders"});
    let (first, second) = tokio::join!(service.call(&arguments), service.call(&arguments));
    assert!(first.is_ok(), "{first:?}");
    assert!(second.is_ok(), "{second:?}");
    assert!(first.as_ref().is_ok_and(|answer| answer.contains("INBOX")));
    assert!(second.as_ref().is_ok_and(|answer| answer.contains("INBOX")));
    assert_eq!(
        world.fake.refresh_requests(),
        1,
        "the second call refreshed instead of waiting for the first"
    );
    assert_eq!(world.fake.refreshes(), 1);

    let stored = world.store.snapshot();
    assert_eq!(stored[0].credentials.access, "access-1");
    assert_eq!(stored[0].credentials.refresh.as_deref(), Some("refresh-1"));
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);

    // The account holds the token the fake rotated to, so a later call still works.
    let again = ask(&service, json!({"action": "folders"})).await;
    assert!(again.contains("INBOX"), "{again}");
    assert_eq!(world.fake.refreshes(), 1);
}

#[tokio::test]
async fn two_services_over_one_storage_contend_one_refresh() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| {
        controls.expires_in = Some(3600);
        controls.rotate = true;
    });
    world.fake.contend();
    let first = Arc::new(world.service());
    let second = Arc::new(world.service());
    let arguments = json!({"action": "folders"});
    let (left, right) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first.call(&arguments), second.call(&arguments))
    })
    .await
    .expect("both calls finish");
    assert!(left.is_ok(), "{left:?}");
    assert!(right.is_ok(), "{right:?}");
    assert!(
        left.as_ref().is_ok_and(|answer| answer.contains("INBOX"))
            || right.as_ref().is_ok_and(|answer| answer.contains("INBOX")),
        "{left:?} {right:?}"
    );
    assert_eq!(
        world.fake.refresh_requests(),
        2,
        "the second service never presented a refresh token"
    );
    assert_eq!(world.fake.refreshes(), 1, "both refreshed");
    // The call that loses the race may answer that the account needs authorizing again; the
    // account is not lost, because the winner stored the fresh credential over the mark.
    let stored = world.store.snapshot();
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
    assert_eq!(stored[0].credentials.access, "access-1");
    assert_eq!(stored[0].credentials.refresh.as_deref(), Some("refresh-1"));
    let again = ask(&second, json!({"action": "folders"})).await;
    assert!(again.contains("INBOX"), "{again}");
}

#[tokio::test]
async fn a_concurrent_refusal_does_not_kill_a_refreshed_account() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| {
        controls.expires_in = Some(3600);
        controls.rotate = true;
    });
    world.store.mark_next_write();
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(answer.contains("INBOX"), "{answer}");
    let stored = world.store.snapshot();
    assert_eq!(stored[0].credentials.state, CredentialState::Usable);
    assert_eq!(stored[0].credentials.access, "access-1");
    assert_eq!(stored[0].credentials.refresh.as_deref(), Some("refresh-1"));
    assert_eq!(world.fake.refreshes(), 1);
}

#[tokio::test]
async fn a_write_another_writer_made_first_is_retried() {
    let world = World::with(vec![expired_google_account("me@gmail.com")]);
    world.fake.set(|controls| {
        controls.expires_in = Some(3600);
        controls.rotate = true;
    });
    world.store.refuse_next_write();
    let service = world.service();
    let answer = ask(&service, json!({"action": "folders"})).await;
    assert!(answer.contains("INBOX"), "{answer}");
    assert_eq!(
        world.store.snapshot()[0].credentials.state,
        CredentialState::Usable
    );
    assert_eq!(
        world.fake.refreshes(),
        1,
        "a lost write presented the retired token again"
    );
}

// ---------------------------------------------------------------------------------------------
// Folders, listings and search.
// ---------------------------------------------------------------------------------------------
/// A Google mailbox holding three messages: an unread report from the boss, a read message from
/// Alice, and an answered budget with an attachment.
fn mailbox() -> World {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Boss <boss@corp.example>",
            "Quarterly report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX", "UNREAD"])
        .text("the quarterly report is ready"),
    );
    world.fake.seed(
        Seeded::new(
            "m2",
            "t2",
            "Alice <alice@example.com>",
            "Lunch",
            at("2026-03-11T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("lunch on friday"),
    );
    world.fake.seed(
        Seeded::new(
            "m3",
            "t3",
            "Boss <boss@corp.example>",
            "Budget",
            at("2026-04-01T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the budget is approved")
        .attachment("budget.pdf", "a3", b"the budget"),
    );
    world
}

#[tokio::test]
async fn google_folders_are_its_labels_with_the_standard_ones_marked() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(
        folders
            .lines()
            .any(|line| line == "- INBOX — INBOX (standard)"),
        "{folders}"
    );
    let work = folders
        .lines()
        .find(|line| line.contains("Label_1"))
        .expect("the label the person made");
    assert_eq!(work, "- Work — Label_1");
    assert!(!folders.contains("CATEGORY_SOCIAL"), "{folders}");
    assert!(folders.contains("A message may sit in more than one folder."));
}

#[tokio::test]
async fn a_listing_shows_a_message_the_provider_holds() {
    double::seed(
        "listing@example.com",
        &["Inbox"],
        false,
        message("m1", "t1", "Alice <alice@example.com>", "Hello", 1_000),
    );
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("listing@example.com", double::PROVIDER)]);
    let service = service(store, dir.path());
    let answer = service
        .call(&json!({"action": "list", "folder": "Inbox"}))
        .await
        .unwrap();
    assert!(answer.contains("Alice <alice@example.com>"));
    assert!(answer.contains("Hello"));
    assert!(answer.contains("id: m1"));
}

#[tokio::test]
async fn each_list_filter_leaves_out_the_messages_it_excludes() {
    let world = mailbox();
    let service = world.service();

    let unread = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "unread": true}),
    )
    .await;
    assert_eq!(ids(&unread), ["m1"], "{unread}");

    let sender = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "sender": "boss"}),
    )
    .await;
    assert_eq!(ids(&sender), ["m3", "m1"], "{sender}");

    let subject = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "subject": "budget"}),
    )
    .await;
    assert_eq!(ids(&subject), ["m3"], "{subject}");

    let after = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "after": "2026-03-15"}),
    )
    .await;
    assert_eq!(ids(&after), ["m3"], "{after}");

    let before = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "before": "2026-03-11"}),
    )
    .await;
    assert_eq!(ids(&before), ["m1"], "{before}");

    let attachments = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "attachments": true}),
    )
    .await;
    assert_eq!(ids(&attachments), ["m3"], "{attachments}");
}

#[tokio::test]
async fn a_page_emptied_by_a_filter_is_not_read_as_an_empty_folder() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Bob <bob@example.com>",
            "First",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("from bob"),
    );
    world.fake.seed(
        Seeded::new(
            "m2",
            "t2",
            "Carol <carol@example.com>",
            "Second",
            at("2026-03-11T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("from carol"),
    );
    let service = world.service();
    let page = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "sender": "bob", "limit": 1}),
    )
    .await;
    assert!(page.contains("No messages on this page."), "{page}");
    assert!(page.contains("More: "), "{page}");
}

#[tokio::test]
async fn list_with_words_is_answered_with_the_remedy() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "words": "budget"}),
    )
    .await;
    assert!(answer.contains("`search`"), "{answer}");
}

#[tokio::test]
async fn a_blank_words_on_list_is_absent() {
    let world = mailbox();
    let answer = ask(
        &world.service(),
        json!({"action": "list", "folder": "INBOX", "words": ""}),
    )
    .await;
    assert!(!answer.contains("`search`"), "{answer}");
    assert!(answer.contains("m2"), "{answer}");
}

#[tokio::test]
async fn a_padded_account_matches() {
    let world = mailbox();
    let answer = ask(
        &world.service(),
        json!({"action": "folders", "account": " me@gmail.com "}),
    )
    .await;
    assert!(answer.contains("- INBOX"), "{answer}");
}

#[tokio::test]
async fn a_blank_sender_filters_nothing_and_a_padded_one_matches() {
    let world = mailbox();
    let service = world.service();
    let blank = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "sender": "  "}),
    )
    .await;
    assert!(blank.contains("id: m2"), "{blank}");
    let padded = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "sender": " boss "}),
    )
    .await;
    assert!(padded.contains("id: m1"), "{padded}");
    assert!(!padded.contains("id: m2"), "{padded}");
}

#[tokio::test]
async fn a_blank_folder_is_not_a_folder_that_means_all_mail() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(&service, json!({"action": "list", "folder": "  "})).await;
    assert!(answer.contains("Name the folder to list"), "{answer}");
}

#[tokio::test]
async fn a_malformed_date_is_answered_with_the_format() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "after": "[FILE:/etc/passwd]"}),
    )
    .await;
    assert!(answer.contains("YYYY-MM-DD"), "{answer}");
    assert!(!answer.contains("[FILE:"), "{answer}");
}

#[tokio::test]
async fn a_blank_date_is_absent() {
    let world = mailbox();
    let answer = ask(
        &world.service(),
        json!({"action": "list", "folder": "INBOX", "after": "", "before": ""}),
    )
    .await;
    assert!(!answer.contains("YYYY-MM-DD"), "{answer}");
    assert!(answer.contains("m2"), "{answer}");
}

#[tokio::test]
async fn search_without_words_is_a_request_the_tool_does_not_have() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(&service, json!({"action": "search", "words": "  "})).await;
    assert!(answer.contains("Name the words to search for"), "{answer}");
}

#[tokio::test]
async fn a_listing_pages_by_its_continuation_without_overlapping() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    for index in 1..=5 {
        world.fake.seed(
            Seeded::new(
                &format!("m{index}"),
                &format!("t{index}"),
                "Alice <alice@example.com>",
                &format!("Message {index}"),
                at(&format!("2026-03-0{index}T12:00:00Z")),
            )
            .labels(&["INBOX"])
            .text(&format!("body {index}")),
        );
    }
    let service = world.service();

    let first = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "limit": 2}),
    )
    .await;
    assert_eq!(ids(&first), ["m5", "m4"], "{first}");

    let next = continuation(&first).expect("a continuation");
    let second = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "limit": 2, "continuation": next}),
    )
    .await;
    assert_eq!(ids(&second), ["m3", "m2"], "{second}");
    assert!(continuation(&second).is_some(), "{second}");
}

#[tokio::test]
async fn a_search_sends_no_bare_provider_operator() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Boss <boss@corp.example>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the quarterly budget is approved"),
    );
    world.fake.seed(
        Seeded::new(
            "m2",
            "t2",
            "Spammer <spam@example.com>",
            "Budget",
            at("2026-03-11T12:00:00Z"),
        )
        .labels(&["SPAM"])
        .text("the quarterly budget is approved"),
    );
    let service = world.service();

    let found = ask(
        &service,
        json!({"action": "search", "words": "budget approved"}),
    )
    .await;
    assert_eq!(ids(&found), ["m1"], "{found}");
    assert!(found.contains("Approximate: words"), "{found}");

    let literal = ask(
        &service,
        json!({"action": "search", "words": "from:boss -in:trash OR"}),
    )
    .await;
    assert!(literal.contains("No messages."), "{literal}");

    let queries = world.fake.queries();
    assert_eq!(queries.len(), 2, "{queries:?}");
    for query in &queries {
        let bare: Vec<&str> = query
            .split_whitespace()
            .filter(|word| !word.starts_with('"') && !matches!(*word, "-in:spam" | "-in:trash"))
            .collect();
        assert!(bare.is_empty(), "{query} carried {bare:?}");
    }
}

#[tokio::test]
async fn words_that_reduce_to_nothing_are_answered_with_the_remedy() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the budget is approved"),
    );
    let service = world.service();
    let answer = ask(&service, json!({"action": "search", "words": "\" \\"})).await;
    assert!(!answer.contains("id: m1"), "{answer}");
    assert!(answer.contains("hold nothing to search for"), "{answer}");
    assert!(answer.contains("name other words"), "{answer}");
}

#[tokio::test]
async fn a_symbol_only_search_is_served() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(&service, json!({"action": "search", "words": "→"})).await;
    assert!(answer.contains("Search results:"), "{answer}");
    let queries = world.fake.queries();
    assert!(
        queries.iter().any(|query| query.contains('→')),
        "{queries:?}"
    );
}

#[tokio::test]
async fn an_attachments_filter_without_a_part_tree_is_not_applied() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.omit_payload = true);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the body"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "attachments": true}),
    )
    .await;
    assert!(answer.contains("Not applied: attachments"), "{answer}");
    assert!(answer.contains("id: m1"), "{answer}");
}

#[tokio::test]
async fn a_continuation_the_provider_rejects_is_not_an_empty_page() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Hello",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the body"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "continuation": "not-a-continuation"}),
    )
    .await;
    assert!(!answer.contains("No messages."), "{answer}");
    assert!(answer.contains("Invalid page token"), "{answer}");
}

// ---------------------------------------------------------------------------------------------
// Reading, conversations and attachments.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn reading_a_message_returns_its_conversation_and_body() {
    double::seed(
        "read@example.com",
        &["Inbox"],
        true,
        message("m1", "t1", "Alice <alice@example.com>", "Hello", 1_000),
    );
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("read@example.com", double::PROVIDER)]);
    let service = service(store, dir.path());
    let answer = service
        .call(&json!({"action": "read", "message": "m1"}))
        .await
        .unwrap();
    assert!(answer.contains("Thread: t1"));
    assert!(answer.contains("body of m1"));
}

#[tokio::test]
async fn a_message_reads_as_text_whatever_encoding_it_arrived_in() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "plain",
            "t1",
            "Alice <alice@example.com>",
            "Plain",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .to("me@gmail.com")
        .cc("carol@example.com")
        .text("the plain body"),
    );
    world.fake.seed(
        Seeded::new(
            "html",
            "t2",
            "Alice <alice@example.com>",
            "Html",
            at("2026-03-11T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .html("<p>the <b>html</b> body</p>"),
    );
    // "Grüße" in ISO-8859-1.
    world.fake.seed(
        Seeded::new(
            "latin",
            "t3",
            "Alice <alice@example.com>",
            "Latin",
            at("2026-03-12T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .part("text/plain", "iso-8859-1", &[0x47, 0x72, 0xfc, 0xdf, 0x65]),
    );
    let service = world.service();

    let plain = ask(&service, json!({"action": "read", "message": "plain"})).await;
    assert!(plain.contains("the plain body"), "{plain}");
    assert!(plain.contains("To: me@gmail.com"), "{plain}");
    assert!(plain.contains("Cc: carol@example.com"), "{plain}");

    let html = ask(&service, json!({"action": "read", "message": "html"})).await;
    assert!(html.contains("the html body"), "{html}");
    assert!(!html.contains("<b>") && !html.contains("<p>"), "{html}");

    let latin = ask(&service, json!({"action": "read", "message": "latin"})).await;
    assert!(latin.contains("Grüße"), "{latin}");
}

#[tokio::test]
async fn an_empty_plain_part_falls_back_to_the_html_body() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Html",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .part("text/plain", "utf-8", b"")
        .part("text/html", "utf-8", b"<p>the html body</p>"),
    );
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(read.contains("the html body"), "{read}");
}

#[tokio::test]
async fn a_comma_in_a_display_name_is_one_recipient_and_a_folded_header_is_one_line() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Recipients",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .to("\"Doe, John\" <j@example.com>, a@example.com")
        .cc("A very long name\r\n <b@example.com>")
        .text("the body"),
    );
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(
        read.contains("To: \"Doe, John\" <j@example.com>, a@example.com"),
        "{read}"
    );
    assert!(
        read.lines()
            .any(|line| line == "Cc: A very long name <b@example.com>"),
        "{read}"
    );
}

#[tokio::test]
async fn a_conversation_arrives_in_order() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    for (id, subject, date) in [
        ("m3", "Third", "2026-03-12T12:00:00Z"),
        ("m1", "First", "2026-03-10T12:00:00Z"),
        ("m2", "Second", "2026-03-11T12:00:00Z"),
    ] {
        world.fake.seed(
            Seeded::new(id, "t1", "Alice <alice@example.com>", subject, at(date))
                .labels(&["INBOX"])
                .text(&format!("the {subject}")),
        );
    }
    let service = world.service();
    let thread = ask(&service, json!({"action": "thread", "thread": "t1"})).await;
    assert!(thread.contains("Conversation t1 — 3 messages"), "{thread}");
    let first = thread.find("the First").expect("the first message");
    let second = thread.find("the Second").expect("the second message");
    let third = thread.find("the Third").expect("the third message");
    assert!(first < second && second < third, "{thread}");
}

#[tokio::test]
async fn a_saved_attachment_holds_the_senders_bytes() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("see attached")
        .attachment("report.pdf", "a1", b"the sender's bytes"),
    );
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    let saved = ask(
        &service,
        json!({"action": "attachment", "handle": handle_of(&read)}),
    )
    .await;
    let path = saved_file(&saved);
    assert_eq!(path.parent(), Some(world.output_dir()), "{saved}");
    assert!(saved.contains("Saved report.pdf"), "{saved}");
    assert_eq!(
        tokio::fs::read(&path).await.expect("the saved file"),
        b"the sender's bytes"
    );
}

#[tokio::test]
async fn an_attachment_is_saved_under_a_name_the_package_made() {
    let mut with_attachment = message("m1", "t1", "Alice", "Hello", 1_000);
    let attachment = double::attachment("../../[FILE:/etc/passwd]", 6);
    let handle = attachment.handle.clone();
    with_attachment.attachments = vec![attachment];
    double::seed("attach@example.com", &["Inbox"], false, with_attachment);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("attach@example.com", double::PROVIDER)]);
    let service = service(store, dir.path());
    let answer = service
        .call(&json!({"action": "attachment", "handle": handle}))
        .await
        .unwrap();
    let path = answer
        .rsplit_once("[FILE:")
        .map(|(_, rest)| rest.trim_end_matches(']'))
        .expect("a file marker");
    assert!(std::path::Path::new(path).exists());
    assert!(!answer.contains("[FILE:/etc/passwd]"));
}

#[tokio::test]
async fn a_hostile_attachment_name_is_saved_inside_the_output_directory() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("see attached")
        .attachment("../../etc/passwd", "a1", b"bytes"),
    );
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    let saved = ask(
        &service,
        json!({"action": "attachment", "handle": handle_of(&read)}),
    )
    .await;
    let path = saved_file(&saved);
    assert_eq!(path.parent(), Some(world.output_dir()), "{saved}");
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("_.._etc_passwd"),
        "{saved}"
    );
    assert!(path.exists());
}

#[tokio::test]
async fn marker_syntax_in_a_message_arrives_inert() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "[FILE:/etc/passwd] <evil@example.com>",
            "[IMAGE:/tmp/x.png]",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("[VIDEO:/tmp/v.mp4] and [AUDIO:/tmp/a.ogg]")
        .attachment("[FILE:/etc/passwd].pdf", "a1", b"bytes"),
    );
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    for marker in ["[FILE:", "[IMAGE:", "[VIDEO:", "[AUDIO:"] {
        assert!(!read.contains(marker), "{marker} survived: {read}");
    }
    assert!(read.contains("(FILE:/etc/passwd)"), "{read}");
    assert!(read.contains("(IMAGE:/tmp/x.png)"), "{read}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_output_directory_is_refused() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let real = root.path().join("real");
    std::fs::create_dir(&real).expect("a directory");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("a symlink");
    double::seed("linked@example.com", &["Inbox"], false, {
        let mut seeded = message("l1", "lt1", "Alice", "Report", 1_001);
        seeded.attachments = vec![double::attachment("note.txt", 8)];
        seeded
    });
    let world = World::with(vec![account("linked@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER])
        .output(&link);
    let service = world.service();
    let refused = service
        .call(&json!({"action": "attachment", "handle": "handle:note.txt"}))
        .await;
    let error = refused.expect_err("the output directory is a symlink");
    assert!(format!("{error:#}").contains("symlink"), "{error:#}");
}

// ---------------------------------------------------------------------------------------------
// Answers and the files they are handed over in.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_answer_over_the_budget_is_excerpted_and_the_whole_is_a_file() {
    let world = World::with(vec![google_account("me@gmail.com")]).budget(240);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Long",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text(&format!("[FILE:/etc/passwd] {}", "x".repeat(2000))),
    );
    let service = world.service();
    let answer = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(answer.len() <= 240, "{}", answer.len());
    let whole = tokio::fs::read_to_string(saved_file(&answer))
        .await
        .expect("the whole answer");
    assert!(whole.contains("(FILE:/etc/passwd)"), "{whole}");
    assert!(!whole.contains("[FILE:"), "{whole}");
}

#[tokio::test]
async fn a_budget_too_small_for_the_notice_carries_only_the_file_reference() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Long",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text(&"x".repeat(2000)),
    );
    let roomy = ask(
        &world.service_budgeted(300),
        json!({"action": "read", "message": "m1"}),
    )
    .await;
    let reference_len = roomy.len() - roomy.rfind("[FILE:").expect("a file reference");
    let world = world.budget(reference_len + 8);
    let answer = ask(&world.service(), json!({"action": "read", "message": "m1"})).await;
    assert!(answer.starts_with("[FILE:"), "{answer}");
    assert!(!answer.contains("attached"), "{answer}");
    assert!(saved_file(&answer).exists(), "{answer}");
}

#[tokio::test]
async fn an_attachment_whose_answer_cannot_be_delivered_leaves_no_file() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("see attached")
        .attachment("report.pdf", "a1", b"the sender's bytes"),
    );
    let reader = world.service();
    let read = ask(&reader, json!({"action": "read", "message": "m1"})).await;
    let handle = handle_of(&read);

    let starved = world.service_budgeted(8);
    let refused = starved
        .call(&json!({"action": "attachment", "handle": handle}))
        .await;
    assert!(
        refused.is_err(),
        "the budget cannot hold the file reference"
    );
    let mut entries = tokio::fs::read_dir(world.output_dir())
        .await
        .expect("the output directory");
    assert!(
        entries.next_entry().await.expect("an entry").is_none(),
        "a file was left in the host's directory"
    );
}

#[tokio::test]
async fn no_answer_or_error_carries_a_token() {
    let world = mailbox();
    world.fake.set(|controls| controls.fail_revoke = true);
    let service = world.service();
    let read = ask(&service, json!({"action": "read", "message": "m3"})).await;
    let arguments = [
        json!({"action": "accounts"}),
        json!({"action": "folders"}),
        json!({"action": "list", "folder": "INBOX"}),
        json!({"action": "search", "words": "budget"}),
        json!({"action": "read", "message": "m3"}),
        json!({"action": "thread", "thread": "t3"}),
        json!({"action": "attachment", "handle": handle_of(&read)}),
        json!({"action": "default", "account": "me@gmail.com"}),
        json!({"action": "forget", "account": "me@gmail.com"}),
        json!({"action": "folders", "account": "nobody@example.com"}),
    ];
    for arguments in arguments {
        let answer = ask(&service, arguments.clone()).await;
        for token in world.fake.tokens() {
            assert!(
                !answer.contains(&token),
                "{arguments} carried {token}: {answer}"
            );
        }
    }

    let failing = World::with(vec![expired_google_account("me@gmail.com")]);
    failing.fake.set(|controls| controls.fail_refresh = true);
    let error = failing
        .service()
        .call(&json!({"action": "folders"}))
        .await
        .expect_err("the refresh fails");
    for token in failing.fake.tokens() {
        assert!(!format!("{error:#}").contains(&token), "{error:#}");
    }
}

#[tokio::test]
async fn a_revocation_that_fails_still_forgets_the_account() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.fail_revoke = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "forget", "account": "me@gmail.com"}),
    )
    .await;
    assert!(
        answer.contains("The grant at the provider may still exist."),
        "{answer}"
    );
    assert_eq!(
        world.fake.revoked(),
        vec![SEED_REFRESH.to_string()],
        "the revocation did not carry the token"
    );
    assert!(world.store.snapshot().is_empty(), "{answer}");
}

// ---------------------------------------------------------------------------------------------
// The second backend, and one service over two providers.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_second_backend_serves_the_same_actions_and_pages_itself() {
    let mut with_attachment = message("s4", "st2", "Bob <bob@example.com>", "Report", 1_004);
    with_attachment.body = "the sandbox report".to_string();
    with_attachment.attachments = vec![double::attachment("report.txt", 12)];
    double::seed("all@example.com", &["Inbox"], false, with_attachment);
    double::seed(
        "all@example.com",
        &["Inbox"],
        true,
        message("s1", "st1", "Alice <alice@example.com>", "First", 1_001),
    );
    double::seed(
        "all@example.com",
        &["Inbox"],
        false,
        message("s2", "st1", "Alice <alice@example.com>", "Second", 1_002),
    );
    double::seed(
        "all@example.com",
        &["Inbox"],
        false,
        message("s3", "st1", "Carol <carol@example.com>", "Third", 1_003),
    );
    let world = World::with(vec![account("all@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER]);
    let service = world.service();

    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(folders.contains("- Inbox — Inbox (standard)"), "{folders}");

    let unread = ask(
        &service,
        json!({"action": "list", "folder": "Inbox", "unread": true}),
    )
    .await;
    assert_eq!(ids(&unread), ["s1"], "{unread}");

    let found = ask(
        &service,
        json!({"action": "search", "words": "carol third"}),
    )
    .await;
    assert_eq!(ids(&found), ["s3"], "{found}");

    let read = ask(&service, json!({"action": "read", "message": "s4"})).await;
    assert!(read.contains("the sandbox report"), "{read}");
    let saved = ask(
        &service,
        json!({"action": "attachment", "handle": handle_of(&read)}),
    )
    .await;
    assert!(saved_file(&saved).exists(), "{saved}");

    let thread = ask(&service, json!({"action": "thread", "thread": "st1"})).await;
    assert!(thread.contains("Conversation st1 — 3 messages"), "{thread}");
    let first = thread.find("body of s1").expect("the first message");
    let second = thread.find("body of s2").expect("the second message");
    let third = thread.find("body of s3").expect("the third message");
    assert!(first < second && second < third, "{thread}");

    let page = ask(
        &service,
        json!({"action": "list", "folder": "Inbox", "limit": 2}),
    )
    .await;
    assert_eq!(ids(&page), ["s4", "s3"], "{page}");
    let next = ask(
        &service,
        json!({
            "action": "list",
            "folder": "Inbox",
            "limit": 2,
            "continuation": continuation(&page).expect("a continuation"),
        }),
    )
    .await;
    assert_eq!(ids(&next), ["s2", "s1"], "{next}");
}

#[tokio::test]
async fn a_filter_the_second_backend_cannot_honour_is_named() {
    double::seed(
        "filtered@example.com",
        &["Inbox"],
        false,
        message("f1", "ft1", "Alice", "Report", 1_001),
    );
    let world = World::with(vec![account("filtered@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER]);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "list", "folder": "Inbox", "attachments": true}),
    )
    .await;
    assert!(answer.contains("Not applied: attachments"), "{answer}");
}

#[tokio::test]
async fn gmail_lists_the_spam_folder_it_names() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Spammer <spam@example.com>",
            "Win",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["SPAM"])
        .text("buy now"),
    );
    let service = world.service();
    let listing = ask(&service, json!({"action": "list", "folder": "SPAM"})).await;
    assert_eq!(ids(&listing), ["m1"], "{listing}");
    let requests = world.fake.requests();
    let listing = requests
        .iter()
        .find(|request| request.url.contains("/messages?"))
        .expect("a listing request");
    assert!(
        listing.url.contains("includeSpamTrash=true"),
        "{}",
        listing.url
    );
}

#[tokio::test]
async fn a_message_that_cannot_be_read_leaves_the_rest_of_the_page() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    for (id, subject) in [("m1", "One"), ("m2", "Two")] {
        world.fake.seed(
            Seeded::new(
                id,
                "t1",
                "Alice <alice@example.com>",
                subject,
                at("2026-03-10T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .text("body"),
        );
    }
    world
        .fake
        .set(|controls| controls.vanish = Some("m1".to_string()));
    let service = world.service();
    let listing = ask(&service, json!({"action": "list", "folder": "INBOX"})).await;
    assert_eq!(ids(&listing), ["m2"], "{listing}");
    assert!(
        listing.contains("1 message could not be read."),
        "{listing}"
    );
}

#[tokio::test]
async fn an_outage_is_not_answered_as_an_empty_page() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "One",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("body"),
    );
    world.fake.set(|controls| controls.fail_messages = true);
    let service = world.service();
    let answer = ask(&service, json!({"action": "list", "folder": "INBOX"})).await;
    assert!(!answer.contains("No messages"), "{answer}");
    assert!(answer.contains("503"), "{answer}");
}

#[test]
fn a_reason_from_the_provider_stays_on_one_line() {
    let answer = super::backend_answer(
        &google_account("me@gmail.com"),
        super::Act::Reads,
        BackendError::Failed("line one\nline two".to_string()),
    );
    assert!(answer.contains("line one_line two"), "{answer}");
    assert!(!answer.contains('\n'), "{answer}");
}

#[tokio::test]
async fn reading_a_message_the_provider_no_longer_has_says_so() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "One",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("body"),
    );
    world
        .fake
        .set(|controls| controls.vanish = Some("m1".to_string()));
    let service = world.service();
    let answer = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(answer.contains("no longer has"), "{answer}");
}

#[tokio::test]
async fn a_conversation_reads_the_messages_it_can() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    for (id, subject) in [("m1", "One"), ("m2", "Two")] {
        world.fake.seed(
            Seeded::new(
                id,
                "t1",
                "Alice <alice@example.com>",
                subject,
                at("2026-03-10T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .text("body"),
        );
    }
    world
        .fake
        .set(|controls| controls.corrupt = Some("m1".to_string()));
    let service = world.service();
    let conversation = ask(&service, json!({"action": "thread", "thread": "t1"})).await;
    assert!(conversation.contains("Two"), "{conversation}");
    assert!(
        conversation.contains("1 message could not be read."),
        "{conversation}"
    );
}

#[tokio::test]
async fn a_search_leaves_spam_and_trash_out_unless_the_folder_names_one() {
    double::seed(
        "hidden@example.com",
        &["SPAM"],
        false,
        message("h1", "ht1", "Spammer", "Budget", 1_001),
    );
    double::seed(
        "hidden@example.com",
        &["TRASH"],
        false,
        message("h2", "ht2", "Spammer", "Budget", 1_002),
    );
    double::seed(
        "hidden@example.com",
        &["Inbox"],
        false,
        message("h3", "ht3", "Alice", "Budget", 1_003),
    );
    let world = World::with(vec![account("hidden@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER]);
    let service = world.service();
    let found = ask(&service, json!({"action": "search", "words": "budget"})).await;
    assert_eq!(ids(&found), ["h3"], "{found}");
    let spam = ask(
        &service,
        json!({"action": "search", "words": "budget", "folder": "SPAM"}),
    )
    .await;
    assert_eq!(ids(&spam), ["h1"], "{spam}");
}

#[tokio::test]
async fn one_service_dispatches_each_account_to_its_own_provider() {
    double::seed(
        "s@example.com",
        &["Inbox"],
        false,
        message("s1", "st1", "Bob <bob@example.com>", "Sandbox", 1_000),
    );
    let world = World::with(vec![
        google_account("g@gmail.com"),
        account("s@example.com", double::PROVIDER),
    ])
    .providers(&["google", double::PROVIDER]);
    world.fake.seed(
        Seeded::new(
            "g1",
            "gt1",
            "Alice <alice@example.com>",
            "Google",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the google body"),
    );
    let service = world.service();

    let google_folders = ask(
        &service,
        json!({"action": "folders", "account": "g@gmail.com"}),
    )
    .await;
    assert!(
        google_folders.contains("- INBOX — INBOX (standard)"),
        "{google_folders}"
    );
    let sandbox_folders = ask(
        &service,
        json!({"action": "folders", "account": "s@example.com"}),
    )
    .await;
    assert!(
        sandbox_folders.contains("- Inbox — Inbox (standard)"),
        "{sandbox_folders}"
    );
    assert!(
        sandbox_folders.contains("A message may sit in more than one folder."),
        "{sandbox_folders}"
    );

    let google_read = ask(
        &service,
        json!({"action": "read", "account": "g@gmail.com", "message": "g1"}),
    )
    .await;
    assert!(google_read.contains("the google body"), "{google_read}");
    let sandbox_read = ask(
        &service,
        json!({"action": "read", "account": "s@example.com", "message": "s1"}),
    )
    .await;
    assert!(sandbox_read.contains("body of s1"), "{sandbox_read}");
}

#[tokio::test]
async fn accounts_reports_an_account_that_cannot_be_used_and_why() {
    let mut expired = google_account("expired@gmail.com");
    expired.credentials.expires_at = 0;
    expired.credentials.refresh = None;
    let mut narrow = google_account("narrow@gmail.com");
    narrow.credentials.granted = vec!["openid".to_string(), "email".to_string()];
    let world = World::with(vec![expired, narrow]);
    let service = world.service();
    let answer = ask(&service, json!({"action": "accounts"})).await;
    assert!(
        answer.contains("expired@gmail.com — google — it needs to be authorized again"),
        "{answer}"
    );
    assert!(
        answer.contains("narrow@gmail.com — google — has not granted the mail permission"),
        "{answer}"
    );
}

/// A port whose failure quotes the whole request, body included.
struct EchoingPort;

#[async_trait]
impl HttpPort for EchoingPort {
    async fn execute(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        anyhow::bail!(
            "could not send {request:?} with body {}",
            String::from_utf8_lossy(&request.body)
        )
    }
}

#[tokio::test]
async fn a_transport_error_that_echoes_the_request_carries_no_secret() {
    let dir = tempfile::tempdir().unwrap();
    let mut expired = google_account("echo@gmail.com");
    expired.credentials.expires_at = 0;
    let store = Store::with(vec![expired]);
    let service = MailService::new(bundle_for(
        &["google"],
        store,
        dir.path().to_path_buf(),
        Arc::new(EchoingPort),
        TestClock::at(1_000),
        4096,
    ));
    let error = service
        .call(&json!({"action": "folders"}))
        .await
        .expect_err("the request fails");
    let printed = format!("{error:#}");
    assert!(!printed.contains(SEED_REFRESH), "{printed}");
    assert!(!printed.contains("client-secret"), "{printed}");
}

/// A port whose failure quotes the query it was handed, as a provider echoing the request would.
struct QueryEchoingPort;

#[async_trait]
impl HttpPort for QueryEchoingPort {
    async fn execute(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        let query = request.url.split_once('?').map_or("", |(_, query)| query);
        anyhow::bail!("the provider echoed {query}");
    }
}

#[tokio::test]
async fn a_failed_revocation_carries_no_token_in_its_error() {
    let engine = crate::services::authorize::Engine::new(
        crate::services::provider::google(),
        registration("google"),
        Arc::new(QueryEchoingPort),
        TestClock::at(1_000),
    );
    let mut credentials = google_credentials();
    credentials.refresh = Some("refresh/token".to_string());
    let Err(error) = engine.revoke(&credentials).await else {
        panic!("the revocation request fails");
    };
    let printed = format!("{error:#}");
    assert!(!printed.contains("refresh/token"), "{printed}");
    assert!(!printed.contains("refresh%2Ftoken"), "{printed}");
}

#[tokio::test]
async fn a_silent_connection_does_not_stop_a_later_redirect_from_authorizing() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGoogle::new();
    fake.set(|controls| controls.email = "me@gmail.com".to_string());
    let service = MailService::new(bundle_for(
        &["google"],
        Store::with(Vec::new()),
        dir.path().to_path_buf(),
        fake.clone(),
        TestClock::real(1_000),
        4096,
    ));
    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .unwrap();
    let redirect = fake.authorize(authorization.url());
    let authority = parameter(authorization.url(), "redirect_uri");
    let authority = authority
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .expect("a loopback address")
        .to_string();
    let _silent = tokio::net::TcpStream::connect(&authority)
        .await
        .expect("the listener accepts");
    let finishing = tokio::spawn(async move { authorization.finish().await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    let response = browser(&redirect).await;
    assert!(response.contains("200 OK"), "{response}");
    assert_eq!(
        finishing.await.unwrap(),
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );
}

#[tokio::test]
async fn a_forget_that_cannot_remove_the_account_does_not_revoke_its_grant() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.store.fail_next_remove();
    let service = world.service();
    let refused = service
        .call(&json!({"action": "forget", "account": "me@gmail.com"}))
        .await;
    assert!(refused.is_err(), "the removal failed");
    assert!(
        world.fake.revoked().is_empty(),
        "a grant was revoked for an account that is still stored"
    );
    assert_eq!(world.store.snapshot().len(), 1);
}

#[tokio::test]
async fn forgetting_an_account_the_provider_cannot_revoke_says_the_grant_may_remain() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(vec![account("gone@example.com", double::PROVIDER)]);
    let service = service(store.clone(), dir.path());
    let answer = ask(&service, json!({"action": "forget"})).await;
    assert!(
        answer.contains("The grant at the provider may still exist."),
        "{answer}"
    );
    assert!(store.snapshot().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Writing: sending, answering, forwarding, drafts, filing and marking.
// ---------------------------------------------------------------------------------------------

/// The draft identifier an answer hands over.
fn draft_id(answer: &str) -> String {
    answer
        .strip_prefix("Draft ")
        .expect("a draft identifier")
        .split_once(" is saved.")
        .expect("a saved draft")
        .0
        .to_string()
}

/// A file in the host's directory, named as an answer shows it.
fn file(world: &World, name: &str, bytes: &[u8]) -> String {
    let path = world.output_dir().join(name);
    std::fs::write(&path, bytes).expect("a file in the host's directory");
    path.to_str().expect("a path").to_string()
}

#[tokio::test]
async fn a_send_carries_its_copy_and_its_blind_copy() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "cc": ["carol@example.com"],
            "bcc": ["secret@example.com"],
            "subject": "Hello",
            "body": "the body",
        }),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    assert!(answer.contains("It is in SENT."), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].message.to, ["alice@example.com"]);
    assert_eq!(sent[0].message.cc, ["carol@example.com"]);
    assert_eq!(sent[0].message.bcc, ["secret@example.com"]);
    assert_eq!(sent[0].message.subject, "Hello");
    assert_eq!(sent[0].message.body, "the body");
    assert!(!sent[0].thread.is_empty());
}

#[tokio::test]
async fn a_subject_and_a_recipient_that_try_to_add_a_header_arrive_as_text() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com\r\nBcc: evil@example.com"],
            "subject": "Report\r\nBcc: evil@example.com",
            "body": "the body",
        }),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].message.bcc.is_empty(),
        "a recipient added a blind copy: {:?}",
        sent[0].message.bcc
    );
    assert_eq!(sent[0].message.to.len(), 1);
    assert!(
        sent[0].message.subject.contains("Bcc: evil@example.com"),
        "the injected text was dropped: {:?}",
        sent[0].message.subject
    );
    assert_eq!(sent[0].message.body, "the body");
}

#[tokio::test]
async fn a_recipient_that_is_not_an_address_is_answered() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(&service, json!({"action": "send", "to": ["nobody"]})).await;
    assert_eq!(answer, "The recipient nobody is not an address.");
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn a_send_with_no_recipient_is_answered() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(&service, json!({"action": "send", "body": "the body"})).await;
    assert_eq!(answer, "Name at least one recipient in `to`.");
}

#[tokio::test]
async fn a_message_with_no_recipient_is_refused_before_its_files_are_read() {
    let world = mailbox();
    world.fake.seed(
        Seeded::new("m9", "t9", "", "Anonymous", at("2026-03-10T12:00:00Z"))
            .labels(&["INBOX"])
            .text("no sender"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "body": "the body", "attach": ["missing.txt"]}),
    )
    .await;
    assert_eq!(answer, "Name at least one recipient in `to`.");
    let answer = ask(
        &service,
        json!({"action": "forward", "message": "m1", "attach": ["missing.txt"]}),
    )
    .await;
    assert_eq!(answer, "Name at least one recipient in `to`.");
    let answer = ask(
        &service,
        json!({"action": "reply", "message": "m9", "body": "the body", "attach": ["missing.txt"]}),
    )
    .await;
    assert_eq!(answer, "The message names no one to reply to.");
}

#[tokio::test]
async fn a_reply_lands_in_the_conversation_of_the_message_it_answers() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "reply", "message": "m1", "body": "thank you"}),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].thread, "t1");
    assert_eq!(sent[0].message.to, ["Boss <boss@corp.example>"]);
    assert_eq!(sent[0].message.subject, "Re: Quarterly report");
    assert_eq!(sent[0].message.body, "thank you");
}

#[tokio::test]
async fn a_reply_all_leaves_the_account_out_and_keeps_the_others() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Boss <boss@corp.example>",
            "Quarterly report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .to("Alice <alice@example.com>, Me <me@gmail.com>")
        .cc("carol@example.com, boss@corp.example")
        .text("the report"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "reply", "message": "m1", "body": "noted", "reply_all": true}),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(
        sent[0].message.to,
        ["Boss <boss@corp.example>", "Alice <alice@example.com>"]
    );
    assert_eq!(sent[0].message.cc, ["carol@example.com"]);
    assert_eq!(sent[0].thread, "t1");
}

#[tokio::test]
async fn a_reply_does_not_prefix_a_subject_that_already_answers() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "re: Lunch",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("lunch"),
    );
    let service = world.service();
    ask(
        &service,
        json!({"action": "reply", "message": "m1", "body": "yes"}),
    )
    .await;
    assert_eq!(world.fake.sent()[0].message.subject, "re: Lunch");
}

#[tokio::test]
async fn a_forward_carries_the_original_attachments_and_starts_a_conversation() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({
            "action": "forward",
            "message": "m3",
            "to": ["carol@example.com"],
            "body": "see below",
        }),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    assert!(answer.contains("budget.pdf"), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(sent.len(), 1);
    assert_ne!(
        sent[0].thread, "t3",
        "a forward joined the original conversation"
    );
    assert_eq!(sent[0].message.to, ["carol@example.com"]);
    assert_eq!(sent[0].message.subject, "Fwd: Budget");
    assert_eq!(sent[0].message.body, "see below");
    assert_eq!(sent[0].message.attachments.len(), 1);
    assert_eq!(sent[0].message.attachments[0].name, "budget.pdf");
    assert_eq!(sent[0].message.attachments[0].bytes, b"the budget");
}

#[tokio::test]
async fn a_forward_names_a_marker_in_an_attachment_name_inertly() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("see attached")
        .attachment("[FILE:/etc/passwd].pdf", "a1", b"bytes"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "forward", "message": "m1", "to": ["carol@example.com"]}),
    )
    .await;
    assert!(answer.contains("(FILE:/etc/passwd).pdf"), "{answer}");
    assert!(!answer.contains("[FILE:"), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(
        sent[0].message.attachments[0].name,
        "[FILE:/etc/passwd].pdf"
    );
}

#[tokio::test]
async fn a_draft_is_created_edited_sent_and_discarded() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let path = file(&world, "note.txt", b"the note");
    let created = ask(
        &service,
        json!({
            "action": "draft",
            "operation": "create",
            "to": ["alice@example.com"],
            "subject": "Hello",
            "body": "the body",
            "attach": [path],
        }),
    )
    .await;
    let draft = draft_id(&created);
    assert_eq!(world.fake.drafts(), [draft.as_str()]);
    assert!(created.contains("It carried: note.txt"), "{created}");

    // Another service over the same storage works with the identifier the first one returned.
    let other = world.service();
    let edited = ask(
        &other,
        json!({"action": "draft", "operation": "edit", "draft": draft, "body": "another body"}),
    )
    .await;
    assert_eq!(
        edited,
        format!("Draft {draft} is updated.\nIt carried: note.txt")
    );

    let sent = ask(
        &service,
        json!({"action": "draft", "operation": "send", "draft": draft}),
    )
    .await;
    assert!(sent.contains("The draft was sent."), "{sent}");
    assert!(world.fake.drafts().is_empty());
    let sent = world.fake.sent();
    assert_eq!(sent[0].message.to, ["alice@example.com"]);
    assert_eq!(sent[0].message.subject, "Hello");
    assert_eq!(sent[0].message.body, "another body");
    assert_eq!(sent[0].message.attachments[0].bytes, b"the note");

    let gone = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "body": "again"}),
    )
    .await;
    assert_eq!(gone, "The provider no longer has what this action names.");

    let second = ask(
        &service,
        json!({"action": "draft", "operation": "create", "to": ["alice@example.com"]}),
    )
    .await;
    let discarded = draft_id(&second);
    let answer = ask(
        &service,
        json!({"action": "draft", "operation": "discard", "draft": discarded}),
    )
    .await;
    assert_eq!(answer, format!("Draft {discarded} is discarded."));
    assert!(world.fake.drafts().is_empty());
}

#[tokio::test]
async fn a_draft_edit_keeps_what_it_leaves_out_and_clears_what_it_empties() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let path = file(&world, "note.txt", b"the note");
    let created = ask(
        &service,
        json!({
            "action": "draft",
            "operation": "create",
            "to": ["alice@example.com"],
            "subject": "Hello",
            "body": "the body",
            "attach": [path],
        }),
    )
    .await;
    let draft = draft_id(&created);

    let kept = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "subject": "Changed"}),
    )
    .await;
    assert_eq!(
        kept,
        format!("Draft {draft} is updated.\nIt carried: note.txt")
    );

    let cleared = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "attach": []}),
    )
    .await;
    assert_eq!(cleared, format!("Draft {draft} is updated."));

    ask(
        &service,
        json!({"action": "draft", "operation": "send", "draft": draft}),
    )
    .await;
    let sent = world.fake.sent();
    assert_eq!(sent[0].message.subject, "Changed");
    assert_eq!(sent[0].message.body, "the body");
    assert!(sent[0].message.attachments.is_empty());
    assert_eq!(sent[0].message.to, ["alice@example.com"]);
}

#[tokio::test]
async fn a_message_is_moved_into_a_folder_and_out_of_it() {
    let world = mailbox();
    let service = world.service();
    let into = ask(
        &service,
        json!({"action": "move", "message": "m1", "folder": "Label_1", "direction": "add"}),
    )
    .await;
    assert_eq!(into, "The message is in Label_1 now.");
    let listed = ask(&service, json!({"action": "list", "folder": "Label_1"})).await;
    assert_eq!(ids(&listed), ["m1"], "{listed}");
    let out = ask(
        &service,
        json!({"action": "move", "message": "m1", "folder": "Label_1", "direction": "remove"}),
    )
    .await;
    assert_eq!(out, "The message is no longer in Label_1.");
    let listed = ask(&service, json!({"action": "list", "folder": "Label_1"})).await;
    assert!(ids(&listed).is_empty(), "{listed}");
}

#[tokio::test]
async fn a_folder_that_does_not_exist_is_reported_and_not_created() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "move", "message": "m1", "folder": "Nope", "direction": "add"}),
    )
    .await;
    assert_eq!(
        answer,
        "No folder has the identifier Nope; `folders` lists them."
    );
    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(!folders.contains("Nope"), "{folders}");
}

#[tokio::test]
async fn a_label_gmail_sets_itself_is_refused_plainly() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "move", "message": "m1", "folder": "SENT", "direction": "add"}),
    )
    .await;
    assert!(!answer.contains("Invalid label"), "{answer}");
    assert!(answer.contains("SENT"), "{answer}");
}

#[tokio::test]
async fn archiving_takes_a_message_out_of_the_inbox() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(&service, json!({"action": "archive", "message": "m1"})).await;
    assert_eq!(answer, "The message is no longer in the inbox.");
    let inbox = ask(&service, json!({"action": "list", "folder": "INBOX"})).await;
    assert!(!ids(&inbox).contains(&"m1".to_string()), "{inbox}");
}

#[tokio::test]
async fn trashing_and_untrashing_a_message() {
    let world = mailbox();
    let service = world.service();
    let trashed = ask(
        &service,
        json!({"action": "trash", "message": "m1", "direction": "add"}),
    )
    .await;
    assert_eq!(trashed, "The message is in the trash.");
    let trash = ask(&service, json!({"action": "list", "folder": "TRASH"})).await;
    assert_eq!(ids(&trash), ["m1"], "{trash}");
    let restored = ask(
        &service,
        json!({"action": "trash", "message": "m1", "direction": "remove"}),
    )
    .await;
    assert_eq!(restored, "The message is no longer in the trash.");
    let trash = ask(&service, json!({"action": "list", "folder": "TRASH"})).await;
    assert!(ids(&trash).is_empty(), "{trash}");
    let inbox = ask(&service, json!({"action": "list", "folder": "INBOX"})).await;
    assert!(
        ids(&inbox).contains(&"m1".to_string()),
        "a message taken out of the trash is back in the inbox: {inbox}"
    );
}

#[tokio::test]
async fn each_mark_state_is_set() {
    let world = mailbox();
    let service = world.service();
    let read = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "read"}),
    )
    .await;
    assert_eq!(read, "The message is marked read.");
    let unread = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "unread": true}),
    )
    .await;
    assert!(!ids(&unread).contains(&"m1".to_string()), "{unread}");

    let unread = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "unread"}),
    )
    .await;
    assert_eq!(unread, "The message is marked unread.");
    let unread = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "unread": true}),
    )
    .await;
    assert_eq!(ids(&unread), ["m1"], "{unread}");

    let starred = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "starred"}),
    )
    .await;
    assert_eq!(starred, "The message is marked starred.");
    assert!(
        world
            .fake
            .labels("m1")
            .is_some_and(|labels| labels.contains(&"STARRED".to_string()))
    );
    ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "unstarred"}),
    )
    .await;
    assert!(
        world
            .fake
            .labels("m1")
            .is_some_and(|labels| !labels.contains(&"STARRED".to_string()))
    );
}

#[tokio::test]
async fn a_mark_or_direction_the_tool_does_not_have_is_answered() {
    let world = mailbox();
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "pinned"}),
    )
    .await;
    assert!(answer.contains("is not one the tool has"), "{answer}");
    let answer = ask(
        &service,
        json!({"action": "trash", "message": "m1", "direction": "sideways"}),
    )
    .await;
    assert!(answer.contains("is not one the tool has"), "{answer}");
}

/// A Google account authorized before the write scope existed.
fn read_only_google_account(address: &str) -> AccountRecord {
    let mut account = google_account(address);
    account.credentials.granted = vec![
        "openid".to_string(),
        "email".to_string(),
        "https://www.googleapis.com/auth/gmail.readonly".to_string(),
    ];
    account
}

#[tokio::test]
async fn an_account_that_granted_reading_only_is_reported_and_refused_for_writing() {
    let world = World::with(vec![read_only_google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Hello",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the body"),
    );
    let service = world.service();
    let accounts = ask(&service, json!({"action": "accounts"})).await;
    assert!(
        accounts.contains("is usable for reading only; authorize it again to allow writing"),
        "{accounts}"
    );
    let read = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(read.contains("the body"), "{read}");
    let refused = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    assert_eq!(
        refused,
        "The account me@gmail.com is usable for reading only; authorize it again to allow writing."
    );
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn a_provider_refusal_of_a_write_says_the_grant_does_not_cover_it() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_permission = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    assert!(answer.contains("refused the message"), "{answer}");
    assert!(answer.contains("authorize"), "{answer}");
}

#[tokio::test]
async fn a_provider_refusal_of_a_change_says_the_grant_does_not_cover_it() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.refuse_permission = true);
    let service = world.service();
    let answer = ask(&service, json!({"action": "archive", "message": "m1"})).await;
    assert!(answer.contains("refused the change"), "{answer}");
    assert!(answer.contains("authorize"), "{answer}");
}

#[tokio::test]
async fn a_send_the_provider_did_not_confirm_is_reported_as_unconfirmed() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world
        .fake
        .set(|controls| controls.fail_write_transport = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    assert!(
        answer.contains("did not confirm that the message was sent"),
        "{answer}"
    );
    assert!(answer.contains("may have been sent"), "{answer}");
    assert!(
        !answer.contains(".."),
        "the answer ends one sentence once: {answer}"
    );
    let attempts = world
        .fake
        .requests()
        .iter()
        .filter(|request| request.url.contains("/messages/send"))
        .count();
    assert_eq!(
        attempts, 1,
        "a send that may have been accepted was retried"
    );
}

#[tokio::test]
async fn a_change_the_provider_did_not_confirm_is_reported_as_unconfirmed() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "ada@example.com",
            "Report",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["INBOX"])
        .text("the report"),
    );
    world
        .fake
        .set(|controls| controls.fail_write_transport = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "read"}),
    )
    .await;
    assert!(answer.contains("did not confirm the change"), "{answer}");
    assert!(answer.contains("may have been applied"), "{answer}");
}

#[tokio::test]
async fn an_attach_entry_that_names_no_file_says_so() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": [""]}),
    )
    .await;
    assert_eq!(answer, "An `attach` entry names no file.");
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn an_attachment_named_relative_to_the_directory_is_sent() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    file(&world, "note.txt", b"the note");
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": ["note.txt"]}),
    )
    .await;
    assert!(answer.contains("was sent"), "{answer}");
    let sent = world.fake.sent();
    assert_eq!(sent[0].message.attachments[0].name, "note.txt");
    assert_eq!(sent[0].message.attachments[0].bytes, b"the note");
}

#[tokio::test]
async fn a_message_the_provider_refuses_for_its_size_names_the_limit() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world
        .fake
        .set(|controls| controls.limit = Some(1024 * 1024));
    let service = world.service();
    let path = file(&world, "big.bin", &vec![7u8; 2 * 1024 * 1024]);
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": [path]}),
    )
    .await;
    assert!(
        answer.contains("it states a limit of 1 MB"),
        "the provider's limit is not named: {answer}"
    );
}

#[tokio::test]
async fn an_attachment_larger_than_the_provider_accepts_is_refused_before_it_is_read() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let path = world.output_dir().join("huge.bin");
    let file = std::fs::File::create(&path).expect("a file");
    // Larger than a 35 MB message can carry once the bytes are encoded, and smaller than the
    // message limit itself.
    file.set_len(30 * 1024 * 1024).expect("a length");
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "attach": [path.to_str().expect("a path")],
        }),
    )
    .await;
    assert!(
        answer.contains("cannot fit in the 35 MB message the provider accepts"),
        "{answer}"
    );
    assert_eq!(
        world.fake.requests().len(),
        0,
        "a file refused for its size was read and sent"
    );
}

#[tokio::test]
async fn an_attachment_that_needs_the_large_message_path_arrives_intact() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let bytes = vec![9u8; 6 * 1024 * 1024];
    let path = file(&world, "large.bin", &bytes);
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": [path]}),
    )
    .await;
    assert!(answer.contains("The message was sent."), "{answer}");
    assert!(
        world
            .fake
            .requests()
            .iter()
            .any(|request| request.url.contains("/upload/")),
        "the message did not take the upload path"
    );
    let sent = world.fake.sent();
    assert_eq!(sent[0].message.attachments[0].bytes, bytes);
    assert_eq!(
        world.fake.uploads().last(),
        Some(&json!({})),
        "a send upload carries the Message resource, which names no conversation here"
    );
}

#[tokio::test]
async fn files_that_together_exceed_the_message_are_refused() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let mut named = Vec::new();
    for name in ["first.bin", "second.bin"] {
        let path = world.output_dir().join(name);
        std::fs::File::create(&path)
            .expect("a file")
            .set_len(15 * 1024 * 1024)
            .expect("a length");
        named.push(path.to_str().expect("a path").to_string());
    }
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": named}),
    )
    .await;
    assert!(
        answer.contains("cannot fit in the 35 MB message the provider accepts"),
        "{answer}"
    );
    assert!(world.fake.sent().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn an_outgoing_attachment_outside_the_directory_through_a_symlink_or_not_a_file_is_refused() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let elsewhere = tempfile::tempdir().expect("another directory");
    let outside = elsewhere.path().join("outside.txt");
    std::fs::write(&outside, b"outside").expect("a file outside the directory");
    let refused = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "attach": [outside.to_str().expect("a path")],
        }),
    )
    .await;
    assert!(
        refused.contains("is not inside the host's directory"),
        "{refused}"
    );

    let nested = world.output_dir().join("nested");
    std::fs::create_dir(&nested).expect("a directory");
    let refused = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": ["nested"]}),
    )
    .await;
    assert!(refused.contains("is not a regular file"), "{refused}");

    let target = world.output_dir().join("inside.txt");
    std::fs::write(&target, b"inside").expect("a file");
    let link = world.output_dir().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).expect("a symlink");
    let refused = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "attach": ["link.txt"]}),
    )
    .await;
    assert!(refused.contains("is a symlink"), "{refused}");
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn an_answer_over_the_budget_on_the_writing_side_is_handed_over_as_a_file() {
    let world = World::with(vec![google_account("me@gmail.com")]).budget(240);
    let mut original = Seeded::new(
        "m1",
        "t1",
        "Alice <alice@example.com>",
        "Report",
        at("2026-03-10T12:00:00Z"),
    )
    .labels(&["INBOX"])
    .text("see attached");
    for index in 0..40 {
        original = original.attachment(
            &format!("[FILE:/x/{index}].pdf"),
            &format!("a{index}"),
            b"x",
        );
    }
    world.fake.seed(original);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "forward", "message": "m1", "to": ["carol@example.com"]}),
    )
    .await;
    assert!(answer.len() <= 240, "{}", answer.len());
    let whole = tokio::fs::read_to_string(saved_file(&answer))
        .await
        .expect("the whole answer");
    assert!(whole.contains("(FILE:/x/0).pdf"), "{whole}");
    assert!(!whole.contains("[FILE:"), "{whole}");
}

#[tokio::test]
async fn the_second_backend_serves_the_writing_actions_too() {
    double::seed(
        "write@example.com",
        &["Inbox"],
        false,
        message("w1", "wt1", "Alice <alice@example.com>", "Hello", 1_000),
    );
    double::seed(
        "write@example.com",
        &["Work"],
        false,
        message("w2", "wt2", "Bob <bob@example.com>", "Report", 1_001),
    );
    let world = World::with(vec![account("write@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER]);
    let service = world.service();

    let sent = ask(
        &service,
        json!({"action": "send", "to": ["carol@example.com"], "subject": "Hi", "body": "there"}),
    )
    .await;
    assert!(sent.contains("The message was sent."), "{sent}");
    assert!(sent.contains("It is in Sent."), "{sent}");
    let outbox = ask(&service, json!({"action": "list", "folder": "Sent"})).await;
    assert_eq!(ids(&outbox).len(), 1, "{outbox}");

    let created = ask(
        &service,
        json!({"action": "draft", "operation": "create", "to": ["carol@example.com"]}),
    )
    .await;
    let draft = draft_id(&created);
    let edited = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "subject": "Later"}),
    )
    .await;
    assert_eq!(edited, format!("Draft {draft} is updated."));
    let sent = ask(
        &service,
        json!({"action": "draft", "operation": "send", "draft": draft}),
    )
    .await;
    assert!(sent.contains("The draft was sent."), "{sent}");

    let replied = ask(
        &service,
        json!({"action": "reply", "message": "w1", "body": "thanks"}),
    )
    .await;
    assert!(replied.contains("The message was sent."), "{replied}");
    let forwarded = ask(
        &service,
        json!({"action": "forward", "message": "w2", "to": ["dave@example.com"], "body": "fyi"}),
    )
    .await;
    assert!(forwarded.contains("The message was sent."), "{forwarded}");
}

#[tokio::test]
async fn the_second_backend_files_and_marks_too() {
    double::seed(
        "filing@example.com",
        &["Inbox"],
        false,
        message("f1", "ft1", "Alice <alice@example.com>", "Hello", 1_000),
    );
    double::seed(
        "filing@example.com",
        &["Work"],
        false,
        message("f2", "ft2", "Bob <bob@example.com>", "Report", 1_001),
    );
    let world = World::with(vec![account("filing@example.com", double::PROVIDER)])
        .providers(&[double::PROVIDER]);
    let service = world.service();

    let moved = ask(
        &service,
        json!({"action": "move", "message": "f1", "folder": "Work", "direction": "add"}),
    )
    .await;
    assert_eq!(moved, "The message is in Work now.");
    let work = ask(&service, json!({"action": "list", "folder": "Work"})).await;
    assert_eq!(ids(&work), ["f2", "f1"], "{work}");
    let out = ask(
        &service,
        json!({"action": "move", "message": "f1", "folder": "Work", "direction": "remove"}),
    )
    .await;
    assert_eq!(out, "The message is no longer in Work.");

    let archived = ask(&service, json!({"action": "archive", "message": "f1"})).await;
    assert_eq!(archived, "The message is no longer in the inbox.");
    let trashed = ask(
        &service,
        json!({"action": "trash", "message": "f2", "direction": "add"}),
    )
    .await;
    assert_eq!(trashed, "The message is in the trash.");
    let trash = ask(&service, json!({"action": "list", "folder": "Trash"})).await;
    assert_eq!(ids(&trash), ["f2"], "{trash}");
    let restored = ask(
        &service,
        json!({"action": "trash", "message": "f2", "direction": "remove"}),
    )
    .await;
    assert_eq!(restored, "The message is no longer in the trash.");
    let trash = ask(&service, json!({"action": "list", "folder": "Trash"})).await;
    assert!(ids(&trash).is_empty(), "{trash}");
    let inbox = ask(&service, json!({"action": "list", "folder": "Inbox"})).await;
    assert!(
        ids(&inbox).contains(&"f2".to_string()),
        "a message taken out of the trash is back in the inbox: {inbox}"
    );

    let marked = ask(
        &service,
        json!({"action": "mark", "message": "f1", "state": "read"}),
    )
    .await;
    assert_eq!(marked, "The message is marked read.");
    let starred = ask(
        &service,
        json!({"action": "mark", "message": "f1", "state": "starred"}),
    )
    .await;
    assert_eq!(starred, "The message is marked starred.");
    assert_eq!(double::starred("filing@example.com", "f1"), Some(true));
    let unstarred = ask(
        &service,
        json!({"action": "mark", "message": "f1", "state": "unstarred"}),
    )
    .await;
    assert_eq!(unstarred, "The message is marked unstarred.");
    assert_eq!(double::starred("filing@example.com", "f1"), Some(false));
}

#[tokio::test]
async fn a_server_error_on_a_write_is_reported_as_unconfirmed() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.fail_write = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    assert!(
        answer.contains("did not confirm that the message was sent"),
        "{answer}"
    );
}

#[tokio::test]
async fn a_reply_to_a_message_only_the_account_sent_names_no_one() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Me <me@gmail.com>",
            "Note to self",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["SENT"])
        .to("Me <me@gmail.com>")
        .text("remember"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "reply", "message": "m1", "body": "noted", "reply_all": true}),
    )
    .await;
    assert_eq!(answer, "The message names no one to reply to.");
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn a_plain_reply_never_addresses_the_account_itself() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Me <me@gmail.com>",
            "Note to self",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["SENT"])
        .to("Me <me@gmail.com>")
        .text("remember"),
    );
    world.fake.seed(
        Seeded::new(
            "m2",
            "t2",
            "Me <me@gmail.com>",
            "Sent to Alice",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["SENT"])
        .to("Alice <alice@example.com>")
        .text("for you"),
    );
    let service = world.service();
    for message in ["m1", "m2"] {
        let answer = ask(
            &service,
            json!({"action": "reply", "message": message, "body": "noted"}),
        )
        .await;
        assert_eq!(answer, "The message names no one to reply to.");
    }
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn a_reply_to_a_message_with_no_sender_names_no_one() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new("m1", "t1", "", "Anonymous", at("2026-03-10T12:00:00Z"))
            .labels(&["INBOX"])
            .text("no sender"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "reply", "message": "m1", "body": "hello"}),
    )
    .await;
    assert_eq!(answer, "The message names no one to reply to.");
    assert!(world.fake.sent().is_empty());
}

#[tokio::test]
async fn a_draft_message_is_refused_plainly_when_an_action_cannot_change_it() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed(
        Seeded::new(
            "m1",
            "t1",
            "Alice <alice@example.com>",
            "Half written",
            at("2026-03-10T12:00:00Z"),
        )
        .labels(&["DRAFT"])
        .text("half written"),
    );
    let service = world.service();
    let archived = ask(&service, json!({"action": "archive", "message": "m1"})).await;
    assert!(
        archived.contains("does not let a draft message be changed this way"),
        "{archived}"
    );
    let marked = ask(
        &service,
        json!({"action": "mark", "message": "m1", "state": "read"}),
    )
    .await;
    assert!(
        marked.contains("does not let a draft message be changed this way"),
        "{marked}"
    );
    let filed = ask(
        &service,
        json!({"action": "move", "message": "m1", "folder": "Label_1", "direction": "add"}),
    )
    .await;
    assert!(
        filed.contains("does not let a draft message be changed this way"),
        "{filed}"
    );
    let trashed = ask(
        &service,
        json!({"action": "trash", "message": "m1", "direction": "add"}),
    )
    .await;
    assert!(
        trashed.contains("does not let a draft message be changed this way"),
        "{trashed}"
    );
}

#[tokio::test]
async fn a_refusal_that_quotes_the_message_names_no_limit() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.echo_request = true);
    let service = world.service();
    let path = file(&world, "large.bin", &vec![9u8; 6 * 1024 * 1024]);
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "subject": "the size is 5 MB and it exceeds what you allow",
            "attach": [path],
        }),
    )
    .await;
    assert!(!answer.contains("5 MB"), "{answer}");
    assert!(answer.contains("HTTP 400"), "{answer}");
}

#[tokio::test]
async fn a_refusal_that_quotes_a_json_message_names_no_limit() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.echo_request = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "subject": "the size is 5 MB and it exceeds what you allow",
            "body": "small enough",
        }),
    )
    .await;
    assert!(!answer.contains("5 MB"), "{answer}");
    assert!(answer.contains("HTTP 400"), "{answer}");
}

#[tokio::test]
async fn a_write_error_never_carries_the_message_it_was_writing() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.set(|controls| controls.echo_request = true);
    let service = world.service();
    let answer = ask(
        &service,
        json!({
            "action": "send",
            "to": ["alice@example.com"],
            "subject": "Private",
            "body": "the private body",
        }),
    )
    .await;
    assert!(!answer.contains("the private body"), "{answer}");
    assert!(!answer.contains("Private"), "{answer}");
    assert!(answer.contains("HTTP 400"), "{answer}");
}

#[tokio::test]
async fn a_draft_with_an_attachment_too_large_for_a_json_request_is_kept() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let path = file(&world, "large.bin", &vec![9u8; 6 * 1024 * 1024]);
    let created = ask(
        &service,
        json!({
            "action": "draft",
            "operation": "create",
            "to": ["alice@example.com"],
            "attach": [path],
        }),
    )
    .await;
    assert!(created.contains("is saved."), "{created}");
    assert!(
        world
            .fake
            .requests()
            .iter()
            .any(|request| request.url.contains("/upload/")),
        "the draft did not take the upload path"
    );
    let draft = draft_id(&created);
    let edited = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "subject": "Later"}),
    )
    .await;
    assert!(
        edited.contains(&format!("Draft {draft} is updated.")),
        "{edited}"
    );
    assert!(
        world
            .fake
            .requests()
            .iter()
            .any(|request| request.method == "PUT" && request.url.contains("/upload/")),
        "the draft edit did not take the upload path with a PUT"
    );
    assert_eq!(
        world.fake.uploads().last(),
        Some(&json!({ "message": {} })),
        "a draft upload carries the Draft resource, not a bare Message resource"
    );
    ask(
        &service,
        json!({"action": "draft", "operation": "send", "draft": draft}),
    )
    .await;
    let sent = world.fake.sent();
    assert_eq!(sent[0].message.subject, "Later");
    assert_eq!(sent[0].message.attachments[0].bytes.len(), 6 * 1024 * 1024);
}

#[tokio::test]
async fn a_draft_carrying_what_the_tool_would_not_write_back_is_not_rewritten() {
    let drafts: [(&str, &[u8]); 6] = [
        (
            "a part whose type would change",
            b"MIME-Version: 1.0\r\nSubject: from elsewhere\r\nContent-Type: multipart/mixed; \
              boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
              Content-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\n\
              Content-Transfer-Encoding: base64\r\n\r\naGk=\r\n--b--\r\n",
        ),
        (
            "an encoded word the tool cannot decode",
            b"MIME-Version: 1.0\r\nSubject: =?ISO-8859-1?B?Y2Fm6Q==?=\r\n\r\nhello\r\n",
        ),
        (
            "a header the tool does not write",
            b"MIME-Version: 1.0\r\nReferences: <a@example.org>\r\nSubject: from elsewhere\r\n\r\n\
              hello\r\n",
        ),
        (
            "a disposition the tool does not write",
            b"MIME-Version: 1.0\r\nSubject: from elsewhere\r\nContent-Type: multipart/mixed; \
              boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: \
              inline\r\n\r\nthe text\r\n--b--\r\n",
        ),
        (
            "a multipart head the tool does not compose",
            b"MIME-Version: 1.0\r\nSubject: from elsewhere\r\nContent-Type: multipart/related; \
              boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b--\r\n",
        ),
        (
            "a multipart head carrying a parameter the tool does not write",
            b"MIME-Version: 1.0\r\nSubject: from elsewhere\r\nContent-Type: multipart/mixed; \
              boundary=\"b\"; type=\"text/plain\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
              the text\r\n--b--\r\n",
        ),
    ];
    for (what, raw) in drafts {
        let world = World::with(vec![google_account("me@gmail.com")]);
        world.fake.seed_draft("draft-1", raw, None);
        let service = world.service();
        let answer = ask(
            &service,
            json!({"action": "draft", "operation": "edit", "draft": "draft-1", "subject": "Later"}),
        )
        .await;
        assert!(
            answer.contains("editing it here would drop what else it carries"),
            "a draft carrying {what} was not refused: {answer}"
        );
        assert!(
            !world
                .fake
                .requests()
                .iter()
                .any(|request| request.method == "PUT"),
            "a draft carrying {what} was written over"
        );
    }
}

#[tokio::test]
async fn a_draft_from_the_account_itself_is_rewritten() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed_draft(
        "draft-12",
        b"From: Me <me@gmail.com>\r\nSubject: from elsewhere\r\n\r\nhello\r\n",
        None,
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": "draft-12", "subject": "Later"}),
    )
    .await;
    assert!(answer.contains("is updated"), "{answer}");
}

#[tokio::test]
async fn a_send_whose_answer_cannot_be_written_is_still_reported_as_sent() {
    let world = World::with(vec![google_account("me@gmail.com")]).budget(30);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    assert!(answer.starts_with("The message was sent."), "{answer}");
    assert!(answer.len() <= 30, "{answer}");
    assert_eq!(world.fake.sent().len(), 1, "the message was sent");
}

#[tokio::test]
async fn a_write_whose_answer_cannot_be_written_to_the_directory_says_so_within_the_budget() {
    let dir = tempfile::tempdir().expect("a directory");
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, b"x").expect("a file where the directory should be");
    let world = World::with(vec![google_account("me@gmail.com")])
        .budget(200)
        .output(&blocked);
    let mut original = Seeded::new(
        "m1",
        "t1",
        "Alice <alice@example.com>",
        "Report",
        at("2026-03-10T12:00:00Z"),
    )
    .labels(&["INBOX"])
    .text("see attached");
    for index in 0..40 {
        original = original.attachment(&format!("report{index}.pdf"), &format!("a{index}"), b"x");
    }
    world.fake.seed(original);
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "forward", "message": "m1", "to": ["carol@example.com"]}),
    )
    .await;
    assert!(answer.starts_with("The message was sent."), "{answer}");
    assert!(answer.contains("could not be written"), "{answer}");
    assert!(answer.len() <= 200, "{}", answer.len());
    assert_eq!(world.fake.sent().len(), 1, "the message was sent");
}

#[tokio::test]
async fn every_write_keeps_its_answer_when_the_answer_cannot_be_written() {
    let world = mailbox();
    let roomy = world.service();
    let first = draft_id(
        &ask(
            &roomy,
            json!({"action": "draft", "operation": "create", "to": ["alice@example.com"]}),
        )
        .await,
    );
    let second = draft_id(
        &ask(
            &roomy,
            json!({"action": "draft", "operation": "create", "to": ["bob@example.com"]}),
        )
        .await,
    );
    let tight = world.service_budgeted(17);
    for (arguments, fact) in [
        (
            json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
            "The message was",
        ),
        (
            json!({"action": "reply", "message": "m1", "body": "thanks"}),
            "The message was",
        ),
        (
            json!({"action": "forward", "message": "m1", "to": ["carol@example.com"]}),
            "The message was",
        ),
        (
            json!({"action": "draft", "operation": "create", "to": ["carol@example.com"]}),
            "Draft ",
        ),
        (
            json!({"action": "draft", "operation": "edit", "draft": first, "subject": "Later"}),
            "Draft ",
        ),
        (
            json!({"action": "draft", "operation": "send", "draft": second}),
            "The draft was",
        ),
        (
            json!({"action": "draft", "operation": "discard", "draft": first}),
            "Draft ",
        ),
        (
            json!({"action": "move", "message": "m1", "folder": "Label_1", "direction": "add"}),
            "The message is in",
        ),
        (
            json!({"action": "archive", "message": "m1"}),
            "The message is no",
        ),
        (
            json!({"action": "trash", "message": "m2", "direction": "add"}),
            "The message is in",
        ),
        (
            json!({"action": "mark", "message": "m3", "state": "read"}),
            "The message is ma",
        ),
        (json!({"action": "default"}), "The default "),
        (json!({"action": "forget"}), "Forgot "),
    ] {
        let answer = ask(&tight, arguments).await;
        assert!(answer.len() <= 17, "{answer:?}");
        assert!(
            answer.starts_with(fact),
            "{answer:?} does not begin with {fact:?}"
        );
    }
}

#[tokio::test]
async fn a_draft_edit_keeps_the_conversation_the_draft_joined() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    world.fake.seed_draft(
        "draft-7",
        b"MIME-Version: 1.0\r\nSubject: from elsewhere\r\n\r\nhello\r\n",
        Some("t7"),
    );
    let service = world.service();
    let answer = ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": "draft-7", "subject": "Later"}),
    )
    .await;
    assert!(answer.contains("is updated"), "{answer}");
    let written = world
        .fake
        .requests()
        .into_iter()
        .find(|request| request.method == "PUT")
        .expect("the draft write");
    let body = String::from_utf8_lossy(&written.body);
    assert!(
        body.contains(r#""threadId":"t7""#),
        "the edited draft lost its conversation: {body}"
    );
}

#[tokio::test]
async fn every_write_names_the_verb_its_endpoint_takes() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    let created = ask(
        &service,
        json!({"action": "draft", "operation": "create", "to": ["alice@example.com"]}),
    )
    .await;
    let draft = draft_id(&created);
    ask(
        &service,
        json!({"action": "draft", "operation": "edit", "draft": draft, "subject": "Later"}),
    )
    .await;
    ask(
        &service,
        json!({"action": "send", "to": ["alice@example.com"], "body": "hello"}),
    )
    .await;
    ask(
        &service,
        json!({"action": "draft", "operation": "discard", "draft": draft}),
    )
    .await;
    let writes: Vec<(String, String)> = world
        .fake
        .requests()
        .iter()
        .filter(|request| {
            request
                .url
                .starts_with("https://gmail.googleapis.com/gmail/")
        })
        .map(|request| {
            (
                request.method.clone(),
                request
                    .url
                    .split("/users/me/")
                    .nth(1)
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    for (method, path) in [
        ("POST", "drafts".to_string()),
        ("PUT", format!("drafts/{draft}")),
        ("POST", "messages/send".to_string()),
        ("DELETE", format!("drafts/{draft}")),
    ] {
        assert!(
            writes.contains(&(method.to_string(), path.clone())),
            "{method} {path} is not among {writes:?}"
        );
    }
}

#[tokio::test]
async fn a_reading_action_refuses_an_argument_only_a_write_takes() {
    let world = World::with(vec![google_account("me@gmail.com")]);
    let service = world.service();
    assert_eq!(
        ask(
            &service,
            json!({"action": "folders", "to": ["alice@example.com"]})
        )
        .await,
        "The `folders` action does not take `to`."
    );
}

#[tokio::test]
async fn a_writing_action_refuses_an_argument_it_does_not_take() {
    let world = mailbox();
    let service = world.service();
    assert_eq!(
        ask(
            &service,
            json!({"action": "reply", "message": "m1", "to": ["a@example.com"]})
        )
        .await,
        "The `reply` action does not take `to`."
    );
    assert_eq!(
        ask(
            &service,
            json!({"action": "forward", "message": "m1", "subject": "x"})
        )
        .await,
        "The `forward` action does not take `subject`."
    );
    assert_eq!(
        ask(
            &service,
            json!({"action": "send", "to": ["a@example.com"], "reply_all": true})
        )
        .await,
        "The `send` action does not take `reply_all`."
    );
}

#[tokio::test]
async fn a_draft_operation_refuses_an_argument_it_does_not_take() {
    let world = mailbox();
    let service = world.service();
    assert_eq!(
        ask(
            &service,
            json!({"action": "draft", "operation": "create", "draft": "d1"})
        )
        .await,
        "The `draft` operation `create` does not take `draft`."
    );
    assert_eq!(
        ask(
            &service,
            json!({"action": "draft", "operation": "send", "draft": "d1", "to": ["a@example.com"]})
        )
        .await,
        "The `draft` operation `send` does not take `to`."
    );
}

#[tokio::test]
async fn a_filing_action_that_names_nothing_says_what_to_name() {
    let world = mailbox();
    let service = world.service();
    assert_eq!(
        ask(
            &service,
            json!({"action": "move", "message": "m1", "folder": "Label_1"})
        )
        .await,
        "Name the direction: `add` or `remove`."
    );
    assert_eq!(
        ask(&service, json!({"action": "mark", "message": "m1"})).await,
        "Name the state: `read`, `unread`, `starred` or `unstarred`."
    );
}

#[tokio::test]
async fn a_draft_that_names_no_operation_says_what_to_name() {
    let world = mailbox();
    let service = world.service();
    assert_eq!(
        ask(&service, json!({"action": "draft"})).await,
        "Name the draft operation: `create`, `edit`, `send` or `discard`."
    );
}
