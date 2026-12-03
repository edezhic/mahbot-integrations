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
//!
//! A write that the provider may have accepted before the transport failed is reported as
//! unconfirmed rather than failed, so a person is never told a message did not go when it may have.
//! A write is retried only where the provider refused it before accepting it.

use async_trait::async_trait;
use strum::{EnumIter, IntoEnumIterator, IntoStaticStr};

pub(crate) use super::mime::{Outgoing, OutgoingAttachment};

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

/// What the provider confirmed about a message it accepted.
#[derive(Debug, Clone)]
pub(crate) struct Sent {
    /// Where the provider filed it, by the provider's own name; `None` when it names no place.
    pub location: Option<String>,
}

/// Whether an action puts something in a place or takes it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum Direction {
    Add,
    Remove,
}

/// The state `mark` sets on one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum Mark {
    Read,
    Unread,
    Starred,
    Unstarred,
}

/// A closed set of names one argument can carry.
pub(crate) trait Named: Sized {
    /// The value `name` spells, without regard to case.
    fn parse(name: &str) -> Option<Self>;
    /// Every name, in the order the tool lists them.
    fn names() -> Vec<&'static str>;
}

// Implements [`Named`] for an enum whose `name` is its `Into` conversion.
macro_rules! names {
    ($enum:ident) => {
        impl Named for $enum {
            fn parse(name: &str) -> Option<Self> {
                Self::iter().find(|value| value.name().eq_ignore_ascii_case(name))
            }

            fn names() -> Vec<&'static str> {
                Self::iter().map(Self::name).collect()
            }
        }

        impl $enum {
            pub(crate) fn name(self) -> &'static str {
                self.into()
            }
        }
    };
}

names!(Direction);
names!(Mark);

pub(crate) use names;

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
/// `address` is the account's own address, which a backend keys its own store by or matches a
/// message's `From` against. `credential` is what the backend presents to the provider, in whatever
/// form the provider's backend expects.
pub(crate) struct AccountContext<'a> {
    pub address: &'a str,
    pub credential: &'a str,
}

impl<'a> AccountContext<'a> {
    /// What one backend call acts for.
    pub(crate) fn new(address: &'a str, credential: &'a str) -> Self {
        Self {
            address,
            credential,
        }
    }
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
    /// A change the provider may have applied before the transport failed, with the reason.
    Unconfirmed(String),
    /// The provider refuses a message of this size, stating the limit it applies in bytes.
    TooLarge(u64),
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

    /// Send one message.
    async fn send(
        &self,
        account: &AccountContext<'_>,
        message: &Outgoing,
    ) -> Result<Sent, BackendError>;

    /// The message one draft holds, or the refusal that says it carries something this tool cannot
    /// read back.
    async fn draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Outgoing, BackendError>;

    /// Store `message` as a draft, replacing the one `draft` names or creating one when it is
    /// `None`, and return the draft's opaque identifier.
    async fn save_draft(
        &self,
        account: &AccountContext<'_>,
        draft: Option<&str>,
        message: &Outgoing,
    ) -> Result<String, BackendError>;

    /// Send the draft and remove it from the drafts.
    async fn send_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Sent, BackendError>;

    /// Remove the draft without sending it.
    async fn discard_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<(), BackendError>;

    /// Put the message in `folder`, or take it out of it. A folder the account does not have is an
    /// error, never a new folder.
    async fn file(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        folder: &str,
        direction: Direction,
    ) -> Result<(), BackendError>;

    /// Remove the message from the account's inbox.
    async fn archive(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<(), BackendError>;

    /// Put the message in the account's trash, or take it out of it.
    async fn trash(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        direction: Direction,
    ) -> Result<(), BackendError>;

    /// Set the message's state.
    async fn mark(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        mark: Mark,
    ) -> Result<(), BackendError>;

    /// The largest message the provider accepts, in bytes, when it states a limit; `None` states
    /// none, so a file the caller names is read whatever its size.
    fn message_limit(&self) -> Option<u64>;
}

/// Whether `haystack` contains `needle`, ignoring case.
pub(crate) fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}
