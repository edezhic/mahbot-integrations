//! The mail seam: one neutral request and neutral results, translated by each provider's backend.
//!
//! Nothing here requires a server to filter, order, thread or page: a backend does the work itself
//! where its provider will not. A backend that cannot answer part of a request says which part, and
//! one whose provider has no offset pages by the continuation it was given. An identifier a backend
//! returns is opaque and must stay usable across calls and across a restart.
//!
//! A listing skips and counts a message the provider no longer has, and a conversation skips and
//! counts a message whose own content cannot be read; either way the rest of the answer stands.
//! Any other failure of a request stops the call with its reason, so an outage is never answered as
//! an empty folder or an empty conversation.
//!
//! Search words that a backend's own filtering would leave empty are refused, never sent as a
//! search for all mail.

use async_trait::async_trait;

/// One message as a listing shows it.
#[derive(Debug, Clone)]
pub(crate) struct MessageSummary {
    pub id: String,
    pub from: String,
    pub subject: String,
    /// Seconds since the Unix epoch.
    pub date: i64,
    pub unread: bool,
    pub attachments: bool,
}

/// One attachment as a message carries it.
#[derive(Debug, Clone)]
pub(crate) struct AttachmentInfo {
    pub name: String,
    /// Opaque: passed back unchanged, with no documented meaning.
    pub handle: String,
    pub size: u64,
    pub media_type: String,
}

/// One message in full.
#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub id: String,
    pub thread: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    /// Seconds since the Unix epoch.
    pub date: i64,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<AttachmentInfo>,
}

/// One place an account files messages under.
#[derive(Debug, Clone)]
pub(crate) struct Folder {
    pub id: String,
    pub name: String,
    /// One of the folders every account has.
    pub standard: bool,
}

/// The folders an account has.
#[derive(Debug, Clone)]
pub(crate) struct FolderList {
    pub folders: Vec<Folder>,
    /// Whether one message may sit in more than one of them.
    pub overlapping: bool,
}

/// Which part of a request a provider could not answer as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    Attachments,
    Words,
}

impl Filter {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Attachments => "attachments",
            Self::Words => "words",
        }
    }
}

/// How a filter fell short of the meaning the tool promised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoteKind {
    /// Applied with a different meaning.
    Approximated,
    /// Not applied at all.
    NotApplied,
}

/// One filter the provider could not honour as asked.
#[derive(Debug, Clone)]
pub(crate) struct QueryNote {
    pub filter: Filter,
    pub kind: NoteKind,
}

/// One conversation in order, as `thread` answers it.
#[derive(Debug, Clone)]
pub(crate) struct Conversation {
    pub messages: Vec<Message>,
    /// How many messages the provider returned that could not be read.
    pub unreadable: usize,
}

/// One page of a listing.
#[derive(Debug, Clone)]
pub(crate) struct MessagePage {
    pub messages: Vec<MessageSummary>,
    /// The continuation to pass back for the next page, when there is one.
    pub continuation: Option<String>,
    pub notes: Vec<QueryNote>,
    /// How many messages the provider listed but could not be read.
    pub unreadable: usize,
}

/// The neutral request a listing answers.
#[derive(Debug, Clone, Default)]
pub(crate) struct MailQuery {
    pub folder: Option<String>,
    pub words: Option<String>,
    pub unread: Option<bool>,
    pub sender: Option<String>,
    pub subject: Option<String>,
    /// Seconds since the Unix epoch, inclusive.
    pub after: Option<i64>,
    /// Seconds since the Unix epoch, exclusive.
    pub before: Option<i64>,
    pub attachments: Option<bool>,
    pub limit: usize,
    pub continuation: Option<String>,
}

/// What a backend is told about the account it acts for.
///
/// `address` is for a backend that keys its own store by the account's address; the shipped Gmail
/// backend does not. `credential` is what the backend presents to the provider, in whatever form
/// the provider's backend expects.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the shipped backend does not read the address")
)]
pub(crate) struct AccountContext<'a> {
    pub address: &'a str,
    pub credential: &'a str,
}

/// One attachment's bytes, exactly as the sender sent them.
pub(crate) struct Attachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Why a backend could not answer.
#[derive(Debug)]
pub(crate) enum BackendError {
    /// The provider refused because the account has not granted the permission.
    Permission,
    /// The provider no longer has what the request names.
    Gone,
    /// The provider no longer accepts the credential.
    Credential,
    /// Anything else, worded as the answer a person reads; a reason taken from the provider keeps
    /// the provider's words.
    Failed(String),
}

/// What one provider's mail backend does. A backend translates a neutral request to its provider,
/// or does the work itself.
#[async_trait]
pub(crate) trait MailBackend: Send + Sync {
    async fn folders(&self, account: &AccountContext<'_>) -> Result<FolderList, BackendError>;

    async fn list(
        &self,
        account: &AccountContext<'_>,
        query: &MailQuery,
    ) -> Result<MessagePage, BackendError>;

    async fn read(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<Message, BackendError>;

    async fn thread(
        &self,
        account: &AccountContext<'_>,
        thread: &str,
    ) -> Result<Conversation, BackendError>;

    async fn attachment(
        &self,
        account: &AccountContext<'_>,
        handle: &str,
    ) -> Result<Attachment, BackendError>;
}

/// Whether `haystack` contains `needle`, ignoring case.
pub(crate) fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}
