//! A consumer outside the crate: it assembles the service bundle, reads and writes the message
//! types, and implements every trait a host supplies.

use async_trait::async_trait;
use mahbot_integrations::channels::{
    Accounts, BurstRecord, Button, Capabilities, Channel, ChannelCredential, ChannelMessage,
    ChannelServices, CredentialOwner, GenerationKind, IntakeJournal, IntakeLedger, Keyboard,
    LocalRelay, MenuCommand, MessageOrigin, Operations, Outbound, OutboundHttp, RelayMode,
    SendFailure, SendMessage, SendOutcome, SenderIdentity, Staging, WindDown,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct Ledger;

#[async_trait]
impl IntakeLedger for Ledger {
    fn claim(
        &self,
        _channel: &'static str,
        _claim: Arc<str>,
        _account_id: &str,
    ) -> Arc<dyn IntakeJournal> {
        Arc::new(Journal)
    }

    async fn age_out(&self, _channel: &'static str) -> anyhow::Result<u64> {
        Ok(0)
    }

    fn new_claim(&self) -> String {
        "claim".to_string()
    }
}

struct Journal;

#[async_trait]
impl IntakeJournal for Journal {
    fn account_id(&self) -> &str {
        "account"
    }

    async fn hold(&self, updates: &[&serde_json::Value]) -> anyhow::Result<Vec<i64>> {
        Ok(updates
            .iter()
            .filter_map(|update| update["update_id"].as_i64())
            .collect())
    }

    async fn settle(&self, _ids: &[i64]) -> bool {
        true
    }

    async fn settle_keeping_payload(&self, _ids: &[i64]) -> bool {
        true
    }

    async fn take_over(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        Ok(Vec::new())
    }

    async fn record_burst(&self, _record: &BurstRecord) {}
}

struct Relay;

impl LocalRelay for Relay {
    fn mode(&self) -> RelayMode {
        RelayMode::Platform
    }

    fn address(&self) -> Option<String> {
        None
    }

    fn incoming_dir(&self) -> Option<PathBuf> {
        None
    }

    fn ready(&self) -> bool {
        true
    }
}

struct Stage;

impl Staging for Stage {
    fn root(&self) -> PathBuf {
        PathBuf::from("/tmp/stage")
    }

    fn dir_name(&self, scope: &str, id: i64) -> String {
        format!("{scope}-{id}")
    }

    fn contains(&self, path: &Path, roots: &[PathBuf]) -> bool {
        roots.iter().any(|root| path.starts_with(root))
    }
}

struct Http;

#[async_trait]
impl OutboundHttp for Http {
    fn client(&self, _bound: Duration) -> reqwest::Client {
        unreachable!("the consumer makes no request, so no client is built")
    }

    fn client_without_redirects(&self, _bound: Duration) -> reqwest::Client {
        unreachable!("the consumer makes no request, so no client is built")
    }

    async fn get_guarded(
        &self,
        _client: &reqwest::Client,
        _url: &str,
    ) -> anyhow::Result<reqwest::Response> {
        anyhow::bail!("the consumer makes no request")
    }

    async fn error_body(&self, _response: reqwest::Response, _context: &str) -> String {
        String::new()
    }
}

struct Credential;

impl ChannelCredential for Credential {
    fn value(&self) -> Option<String> {
        Some("token".to_string())
    }
}

struct AccountBook;

#[async_trait]
impl Accounts for AccountBook {
    async fn resolve_sender(
        &self,
        _channel: &str,
        sender: &SenderIdentity,
        _address: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(sender.nickname.clone())
    }

    async fn resolve_address(&self, _channel: &str, _address: &str) -> Option<String> {
        None
    }

    async fn command_menu(&self, _user_name: &str) -> Vec<MenuCommand> {
        vec![MenuCommand::Board]
    }
}

struct ControlPlane;

#[async_trait]
impl Operations for ControlPlane {
    async fn board_listing(&self, _user_name: &str) -> String {
        String::new()
    }

    async fn archive(&self, _user_name: &str, _command: &str, _stray: bool) -> String {
        String::new()
    }

    async fn clear_session(&self, _message: &ChannelMessage) {}

    fn unreadable_notice(&self) -> &'static str {
        "nothing readable"
    }

    async fn note_unreadable(&self, _user_name: &str, _kind: &'static str) {}

    async fn request_update(&self, _message: &ChannelMessage) {}

    fn media_models(&self, _kind: GenerationKind) -> Vec<String> {
        Vec::new()
    }

    async fn active_media_model(&self, _user_name: &str, _kind: GenerationKind) -> String {
        String::new()
    }

    async fn set_media_model(
        &self,
        _user_name: &str,
        _kind: GenerationKind,
        _model: &str,
    ) -> Result<String, String> {
        Ok(String::new())
    }

    fn record_refused_marker(
        &self,
        _written: &str,
        _reason: &str,
        _path: &Path,
        _roots: &[PathBuf],
    ) {
    }

    fn record_repaired_marker(&self, _written: &str, _repaired: &Path, _roots: &[PathBuf]) {}
}

struct Delivery;

#[async_trait]
impl Outbound for Delivery {
    async fn send(&self, _channel: &str, _message: &SendMessage) -> anyhow::Result<()> {
        Ok(())
    }

    async fn reply(&self, _message: &ChannelMessage, _content: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn can_edit(&self, _channel: &str) -> bool {
        false
    }

    async fn edit(
        &self,
        _channel: &str,
        _origin: &MessageOrigin,
        _message: &SendMessage,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn can_answer(&self, _channel: &str) -> bool {
        false
    }

    async fn answer(
        &self,
        _channel: &str,
        _origin: &MessageOrigin,
        _text: Option<String>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Shutdown;

#[async_trait]
impl WindDown for Shutdown {
    fn is_draining(&self) -> bool {
        false
    }

    fn is_aborting(&self) -> bool {
        false
    }

    async fn draining(&self) {}

    async fn stopped(&self) {}

    async fn pause(&self, _duration: Duration) {}
}

struct Echo;

#[async_trait]
impl Channel for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    async fn send(&self, _message: &SendMessage) -> Result<SendOutcome, SendFailure> {
        Ok(SendOutcome::default())
    }

    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        Ok(())
    }
}

fn bundle() -> ChannelServices {
    ChannelServices::builder()
        .intake(Arc::new(Ledger))
        .relay(Arc::new(Relay))
        .staging(Arc::new(Stage))
        .http(Arc::new(Http))
        .credential(Arc::new(Credential))
        .accounts(Arc::new(AccountBook))
        .operations(Arc::new(ControlPlane))
        .outbound(Arc::new(Delivery))
        .wind_down(Arc::new(Shutdown))
        .build()
        .expect("every service was supplied")
}

#[test]
fn a_host_can_assemble_the_bundle() {
    let services = bundle();

    assert_eq!(services.credential.value().as_deref(), Some("token"));
}

#[test]
fn a_bundle_missing_a_service_is_refused() {
    let Err(error) = ChannelServices::builder().intake(Arc::new(Ledger)).build() else {
        panic!("a bundle with one service was built");
    };
    assert!(error.to_string().contains("local relay"));
}

#[test]
fn a_host_can_build_and_read_the_message_types() {
    let mut message = ChannelMessage::new("alice", "echo", "hello");
    message.reply_target = "chat-1".to_string();
    message.urgent = true;
    message.origin = Some(MessageOrigin::conversation("chat-1").message(9));

    assert_eq!(message.user_name, "alice");
    assert_eq!(message.content, "hello");
    assert!(message.urgent);
    assert_eq!(
        message.origin.as_ref().and_then(|origin| origin.message),
        Some(9)
    );

    let sent = SendMessage::new("hello", "chat-1").keyboard(Keyboard::new(vec![vec![
        Button::action("Yes", "yes"),
        Button::link("Docs", "https://example.com"),
    ]]));
    assert_eq!(sent.recipient, "chat-1");
    assert_eq!(
        sent.keyboard.as_ref().expect("a keyboard").rows[0][1]
            .url
            .as_deref(),
        Some("https://example.com")
    );

    let failure = SendFailure::new(anyhow::anyhow!("boom"))
        .delivered(true)
        .refused(Vec::new());
    assert!(failure.delivered);
    assert!(std::error::Error::source(&failure).is_some());

    let burst = BurstRecord::new("alice", "chat-1", 2, "quiet", "now", "then");
    assert_eq!(burst.parts, 2);
}

#[test]
fn a_host_can_implement_the_channel_trait() {
    let channel: Arc<dyn Channel> = Arc::new(Echo);

    assert_eq!(channel.name(), "echo");
    assert_eq!(channel.capabilities(), Capabilities::default());
    assert!(channel.is_ready());
}

#[test]
fn a_host_can_claim_its_credential_keys() {
    let owner = CredentialOwner::new("echo", &["echo_token"], |value| {
        Box::pin(async move { Ok(value) })
    });

    assert_eq!(owner.channel, "echo");
    assert_eq!(owner.keys, &["echo_token"]);
}
