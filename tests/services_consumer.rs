//! A consumer outside the crate: it supplies the host's ports, plays the provider through them, and
//! drives the mail service over the package's public API only.
//!
//! The storage is in memory and keeps the conditional write the interface promises. The HTTP port is
//! a fake Google answering the token, revocation and Gmail endpoints with the JSON the package's
//! backend deserialises, and the clock stands still. One authorization runs through the real
//! loopback listener, and every action is answered from the seeded mailbox.

use async_trait::async_trait;
use mahbot_integrations::services::contract::{
    AccountId, AccountRecord, AccountStore, AuthorizationOutcome, AuthorizationRequest, Clock,
    GOOGLE, ProviderRegistration, ServiceBundle,
};
use mahbot_integrations::services::mail::MailService;
use serde_json::json;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

// The shared test files name `crate::services`, so this mirrors it for the out-of-crate build.
mod services {
    pub use mahbot_integrations::services::{contract, mail};
}

// The consumer uses only part of each shared file; the in-crate copies catch unused surface.
#[path = "../src/services/mail/fake.rs"]
#[allow(dead_code)]
mod fake;
#[path = "../src/services/mail/harness.rs"]
#[allow(dead_code)]
mod harness;

use self::fake::{FakeGoogle, Seeded};
use self::harness::{
    ask, at, browser, continuation, drive_authorization, handle_of, ids, saved_file,
};

const CLIENT_ID: &str = "client-id";
const CLIENT_SECRET: &str = "client-secret";
const REDIRECT_PATH: &str = "/oauth2/callback";
const CODE: &str = "code-1";
const GMAIL_READONLY: &str = "https://www.googleapis.com/auth/gmail.readonly";

/// The host's account storage, in memory, holding each record in the serialized form a host would
/// persist and rebuilding it on read.
#[derive(Default)]
struct Store {
    accounts: Mutex<Vec<serde_json::Value>>,
}

impl Store {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Every account the storage holds, rebuilt from its stored form.
    fn snapshot(&self) -> Vec<AccountRecord> {
        self.lock()
            .iter()
            .map(|value| serde_json::from_value(value.clone()).expect("a stored account"))
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<serde_json::Value>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl AccountStore for Store {
    async fn list(&self) -> anyhow::Result<Vec<AccountRecord>> {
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
        let mut accounts = self.lock();
        let found = accounts.iter().position(|value| {
            serde_json::from_value::<AccountRecord>(value.clone())
                .is_ok_and(|account| account.id() == next.id())
        });
        let current = found.map(|index| {
            serde_json::from_value::<AccountRecord>(accounts[index].clone())
                .expect("a stored account")
        });
        if current.as_ref() != expected {
            return Ok(false);
        }
        let value = serde_json::to_value(next).expect("a record serializes");
        match found {
            Some(index) => accounts[index] = value,
            None => accounts.push(value),
        }
        Ok(true)
    }

    async fn remove(&self, id: &AccountId) -> anyhow::Result<()> {
        self.lock().retain(|value| {
            serde_json::from_value::<AccountRecord>(value.clone())
                .is_ok_and(|account| account.id() != *id)
        });
        Ok(())
    }

    async fn set_default(&self, id: &AccountId) -> anyhow::Result<()> {
        for value in self.lock().iter_mut() {
            let mut account: AccountRecord =
                serde_json::from_value(value.clone()).expect("a stored account");
            account.default = account.id() == *id;
            *value = serde_json::to_value(&account).expect("a record serializes");
        }
        Ok(())
    }
}

/// A clock that stands still: no test waits, and the authorization limit is never reached.
struct StillClock {
    now: i64,
}

#[async_trait]
impl Clock for StillClock {
    fn now(&self) -> i64 {
        self.now
    }

    async fn sleep(&self, _duration: Duration) {
        std::future::pending().await
    }
}

/// One test's world: the fake provider, the host's storage, and a directory files are written into.
struct World {
    dir: tempfile::TempDir,
    store: Arc<Store>,
    fake: Arc<FakeGoogle>,
}

impl World {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary directory"),
            store: Store::new(),
            fake: FakeGoogle::new(),
        }
    }

    /// A service over this world's ports, as its host would build one.
    fn service(&self) -> MailService {
        let bundle = ServiceBundle::builder()
            .provider(ProviderRegistration::new(
                GOOGLE,
                CLIENT_ID,
                CLIENT_SECRET,
                REDIRECT_PATH,
            ))
            .accounts(self.store.clone())
            .output(self.dir.path())
            .http(self.fake.clone())
            .clock(Arc::new(StillClock { now: 1_000 }))
            .answer_budget(8192)
            .authorization_limit(Duration::from_secs(60))
            .build()
            .expect("every port was supplied");
        MailService::new(bundle)
    }

    /// The mailbox the fake holds: plain, HTML-only and unusually encoded bodies, one attachment,
    /// one conversation of two messages, and enough messages in the inbox to page through.
    fn seed_mailbox(&self) {
        self.fake.seed(
            Seeded::new(
                "m1",
                "t1",
                "Boss <boss@corp.example>",
                "Quarterly report",
                at("2026-03-10T12:00:00Z"),
            )
            .labels(&["INBOX", "UNREAD"])
            .to("me@gmail.com")
            .cc("carol@example.com")
            .text("the quarterly report is ready"),
        );
        self.fake.seed(
            Seeded::new(
                "m2",
                "t2",
                "Alice <alice@example.com>",
                "Lunch",
                at("2026-03-11T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .to("me@gmail.com")
            .text("lunch on friday"),
        );
        self.fake.seed(
            Seeded::new(
                "m3",
                "t3",
                "Boss <boss@corp.example>",
                "Budget",
                at("2026-04-01T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .to("me@gmail.com")
            .text("the budget is approved")
            .attachment("report.pdf", "a1", b"the sender's bytes"),
        );
        self.fake.seed(
            Seeded::new(
                "m4",
                "t4",
                "Alice <alice@example.com>",
                "Html only",
                at("2026-03-12T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .to("me@gmail.com")
            .html("<p>the <b>html</b> body</p>"),
        );
        // "Grüße" in ISO-8859-1.
        self.fake.seed(
            Seeded::new(
                "m5",
                "t5",
                "Alice <alice@example.com>",
                "Latin",
                at("2026-03-13T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .to("me@gmail.com")
            .part("text/plain", "iso-8859-1", &[0x47, 0x72, 0xfc, 0xdf, 0x65]),
        );
        self.fake.seed(
            Seeded::new(
                "m6",
                "t1",
                "Alice <alice@example.com>",
                "Re: Quarterly report",
                at("2026-03-14T12:00:00Z"),
            )
            .labels(&["INBOX"])
            .to("me@gmail.com")
            .text("thanks, I read it"),
        );
    }
}

/// One authorization the fake consents to, from the URL the service built to the ending it reached.
async fn authorize(
    service: &MailService,
    fake: &FakeGoogle,
    address: &str,
) -> AuthorizationOutcome {
    fake.set(|controls| controls.email = address.to_string());
    let request = AuthorizationRequest::default().provider("google");
    drive_authorization(service, request, |url| fake.authorize(url)).await
}

#[tokio::test]
async fn the_tool_surface_is_the_one_a_host_wraps() {
    let world = World::new();
    let service = world.service();
    let tool = service.tool();

    assert_eq!(tool.name, "mail");
    assert!(!tool.description.is_empty());
    assert!(!tool.reference.is_empty());
    assert!(
        !tool.schema["properties"]["action"]["enum"]
            .as_array()
            .expect("the action enum")
            .is_empty()
    );
    assert!(
        tool.usable,
        "a service with a Google registration can do work"
    );
}

#[tokio::test]
async fn an_authorization_is_proved_with_pkce_and_stored_through_the_host() {
    let world = World::new();
    world
        .fake
        .set(|controls| controls.email = "me@gmail.com".to_string());
    let service = world.service();

    let authorization = service
        .begin_authorization(AuthorizationRequest::default().provider("google"))
        .await
        .expect("the operation starts");
    let url = url::Url::parse(authorization.url()).expect("an authorization URL");
    assert_eq!(url.host_str(), Some("accounts.google.com"));
    let params: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let param = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(param("code_challenge_method"), Some("S256"));
    assert!(!param("code_challenge").unwrap_or_default().is_empty());
    let redirect_uri = param("redirect_uri").expect("a redirect");
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:"),
        "{redirect_uri}"
    );
    assert!(redirect_uri.ends_with(REDIRECT_PATH), "{redirect_uri}");
    let state = param("state").expect("a state");

    // The provider consents, and its answer carries the code and the state the redirect must echo.
    let redirect = world.fake.authorize(authorization.url());
    assert!(
        redirect.starts_with(&format!("{redirect_uri}?code={CODE}&state={state}")),
        "{redirect}"
    );
    let (answered, outcome) = tokio::join!(browser(&redirect), authorization.finish());
    assert!(answered.contains("200 OK"), "{answered}");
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
    assert_eq!(stored[0].provider, "google");
    assert_eq!(stored[0].credentials.access, "access-1");
    assert_eq!(stored[0].credentials.refresh.as_deref(), Some("refresh-1"));
    assert!(
        stored[0]
            .credentials
            .granted
            .iter()
            .any(|scope| scope == GMAIL_READONLY),
        "the grant the provider issued was not stored"
    );
    assert!(!stored[0].default);

    // The exchange was the only request the provider saw, and no token travelled in its URL.
    let requests = world.fake.requests();
    assert_eq!(requests.len(), 1, "the exchange was the only request");
    assert!(requests[0].url.ends_with("/token"), "{}", requests[0].url);
    for token in world.fake.tokens() {
        assert!(!requests[0].url.contains(&token), "{}", requests[0].url);
    }
}

#[tokio::test]
async fn every_action_answers_over_the_hosts_ports() {
    let world = World::new();
    world.seed_mailbox();
    let service = world.service();
    assert_eq!(
        authorize(&service, &world.fake, "me@gmail.com").await,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );

    let accounts = ask(&service, json!({"action": "accounts"})).await;
    assert_eq!(
        accounts,
        "me@gmail.com — google — usable\nNo account is the default."
    );

    let folders = ask(&service, json!({"action": "folders"})).await;
    assert!(
        folders
            .lines()
            .any(|line| line == "- INBOX — INBOX (standard)"),
        "{folders}"
    );
    assert!(
        folders.lines().any(|line| line == "- Work — Label_1"),
        "{folders}"
    );
    assert!(!folders.contains("CATEGORY_SOCIAL"), "{folders}");
    assert!(folders.contains("A message may sit in more than one folder."));

    let listing = ask(&service, json!({"action": "list", "folder": "INBOX"})).await;
    assert_eq!(
        ids(&listing),
        ["m3", "m6", "m5", "m4", "m2", "m1"],
        "{listing}"
    );

    let first = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "limit": 2}),
    )
    .await;
    assert_eq!(ids(&first), ["m3", "m6"], "{first}");
    let next = continuation(&first).expect("a continuation");
    let second = ask(
        &service,
        json!({"action": "list", "folder": "INBOX", "limit": 2, "continuation": next}),
    )
    .await;
    assert_eq!(ids(&second), ["m5", "m4"], "{second}");

    let found = ask(
        &service,
        json!({"action": "search", "words": "budget approved"}),
    )
    .await;
    assert_eq!(ids(&found), ["m3"], "{found}");
    assert!(found.contains("Approximate: words"), "{found}");

    // A word that looks like a provider operator is searched for literally, never as one.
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

    let plain = ask(&service, json!({"action": "read", "message": "m1"})).await;
    assert!(plain.contains("From: Boss <boss@corp.example>"), "{plain}");
    assert!(plain.contains("To: me@gmail.com"), "{plain}");
    assert!(plain.contains("Cc: carol@example.com"), "{plain}");
    assert!(plain.contains("Subject: Quarterly report"), "{plain}");
    assert!(plain.contains("Thread: t1"), "{plain}");
    assert!(plain.contains("the quarterly report is ready"), "{plain}");

    let conversation = ask(&service, json!({"action": "thread", "thread": "t1"})).await;
    assert!(
        conversation.starts_with("Conversation t1 — 2 messages"),
        "{conversation}"
    );
    let first_at = conversation.find("Message: m1").expect("the first message");
    let second_at = conversation
        .find("Message: m6")
        .expect("the second message");
    assert!(first_at < second_at, "{conversation}");

    let with_attachment = ask(&service, json!({"action": "read", "message": "m3"})).await;
    assert!(with_attachment.contains("report.pdf"), "{with_attachment}");
    let saved = ask(
        &service,
        json!({"action": "attachment", "handle": handle_of(&with_attachment)}),
    )
    .await;
    assert!(saved.contains("Saved report.pdf"), "{saved}");
    let path = saved_file(&saved);
    assert_eq!(
        tokio::fs::read(&path).await.expect("the saved file"),
        b"the sender's bytes"
    );

    let default = ask(&service, json!({"action": "default"})).await;
    assert_eq!(default, "The default account is now me@gmail.com.");
    assert_eq!(
        ask(&service, json!({"action": "accounts"})).await,
        "me@gmail.com — google — usable — default"
    );

    let forgot = ask(&service, json!({"action": "forget"})).await;
    assert_eq!(forgot, "Forgot me@gmail.com. There is no mail account.");
    assert_eq!(world.fake.revoked(), ["refresh-1"]);
    assert!(world.store.snapshot().is_empty());
    assert_eq!(
        ask(&service, json!({"action": "accounts"})).await,
        "There is no mail account."
    );
}

#[tokio::test]
async fn a_second_service_over_the_same_storage_sees_the_account() {
    let world = World::new();
    world.seed_mailbox();
    // The access token is already past its life, so the second service has to reach the provider
    // with the refresh token the first one stored.
    world.fake.set(|controls| controls.expires_in = Some(0));
    let first = world.service();
    assert_eq!(
        authorize(&first, &world.fake, "me@gmail.com").await,
        AuthorizationOutcome::Authorized {
            address: "me@gmail.com".to_string(),
            provider: "google".to_string(),
        }
    );

    // The second service is built the way any service is; the storage is all the two share, and it
    // authorizes nothing again.
    let second = world.service();
    assert_eq!(
        ask(&second, json!({"action": "accounts"})).await,
        "me@gmail.com — google — usable\nNo account is the default."
    );
    let folders = ask(&second, json!({"action": "folders"})).await;
    assert!(
        folders
            .lines()
            .any(|line| line == "- INBOX — INBOX (standard)"),
        "{folders}"
    );
    assert_eq!(
        world.fake.refresh_requests(),
        1,
        "the stored refresh token was not presented exactly once"
    );
}
