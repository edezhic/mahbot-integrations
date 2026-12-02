//! A second backend for the tests: its provider filters, orders, threads and pages nothing, so the
//! backend does all of it, and it cannot apply one filter at all.
//!
//! This is a test double, not a shipped provider: it is compiled only for tests and is reachable
//! only by the provider identifier it registers.

use super::backend::{
    AccountContext, Attachment, AttachmentInfo, BackendError, Conversation, Filter, Folder,
    FolderList, MailBackend, MailQuery, Message, MessagePage, MessageSummary, NoteKind, QueryNote,
    contains,
};
use crate::services::provider::{Permission, ProviderProfile};
use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) const PROVIDER: &str = "sandbox";

struct Sandbox;

impl ProviderProfile for Sandbox {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn values(&self) -> &'static [&'static str] {
        &["tenant"]
    }

    fn authorization_endpoint(
        &self,
        _values: &std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<String> {
        Ok("https://sandbox.invalid/authorize".to_string())
    }

    fn token_endpoint(
        &self,
        _values: &std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<String> {
        Ok("https://sandbox.invalid/token".to_string())
    }

    fn scopes(&self) -> &'static [&'static str] {
        &["mail"]
    }

    fn scope_for(&self, permission: Permission) -> &'static str {
        match permission {
            Permission::MailRead => "mail",
        }
    }

    fn address_claim(&self) -> &'static str {
        "email"
    }
}

pub(crate) fn parts(
    provider: &str,
) -> Option<(&'static dyn ProviderProfile, Arc<dyn MailBackend>)> {
    static PROFILE: Sandbox = Sandbox;
    (provider == PROVIDER).then(|| {
        (
            &PROFILE as &'static dyn ProviderProfile,
            Arc::new(SandboxBackend) as Arc<dyn MailBackend>,
        )
    })
}

/// One message the fake provider holds.
pub(crate) struct Seeded {
    pub account: String,
    pub folders: Vec<String>,
    pub unread: bool,
    pub message: Message,
}

static STORE: Mutex<Vec<Seeded>> = Mutex::new(Vec::new());

/// Put one message in the fake provider, in every folder named.
///
/// The account address is the isolation key: a test must use one no other test seeds.
pub(crate) fn seed(account: &str, folders: &[&str], unread: bool, message: Message) {
    STORE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Seeded {
            account: account.to_string(),
            folders: folders.iter().map(|folder| (*folder).to_string()).collect(),
            unread,
            message,
        });
}

/// The messages seeded for one account.
fn snapshot(account: &str) -> Vec<Seeded> {
    STORE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|seeded| seeded.account == account)
        .map(|seeded| Seeded {
            account: seeded.account.clone(),
            folders: seeded.folders.clone(),
            unread: seeded.unread,
            message: seeded.message.clone(),
        })
        .collect()
}

struct SandboxBackend;

#[async_trait]
impl MailBackend for SandboxBackend {
    async fn folders(&self, account: &AccountContext<'_>) -> Result<FolderList, BackendError> {
        let mut ids = BTreeSet::new();
        for seeded in snapshot(account.address) {
            ids.extend(seeded.folders);
        }
        let mut folders: Vec<Folder> = ids
            .into_iter()
            .map(|id| Folder {
                standard: id == "Inbox",
                name: id.clone(),
                id,
            })
            .collect();
        if folders.is_empty() {
            folders.push(Folder {
                id: "Inbox".to_string(),
                name: "Inbox".to_string(),
                standard: true,
            });
        }
        Ok(FolderList {
            folders,
            overlapping: false,
        })
    }

    async fn list(
        &self,
        account: &AccountContext<'_>,
        query: &MailQuery,
    ) -> Result<MessagePage, BackendError> {
        page(account.address, query)
    }

    async fn read(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<Message, BackendError> {
        snapshot(account.address)
            .into_iter()
            .map(|seeded| seeded.message)
            .find(|candidate| candidate.id == message)
            .ok_or_else(|| {
                BackendError::Failed(format!("No message has the identifier {message}."))
            })
    }

    async fn thread(
        &self,
        account: &AccountContext<'_>,
        thread: &str,
    ) -> Result<Conversation, BackendError> {
        let mut messages: Vec<Message> = snapshot(account.address)
            .into_iter()
            .map(|seeded| seeded.message)
            .filter(|message| message.thread == thread)
            .collect();
        messages.sort_by_key(|message| message.date);
        Ok(Conversation {
            messages,
            unreadable: 0,
        })
    }

    async fn attachment(
        &self,
        account: &AccountContext<'_>,
        handle: &str,
    ) -> Result<Attachment, BackendError> {
        snapshot(account.address)
            .into_iter()
            .flat_map(|seeded| seeded.message.attachments)
            .find(|attachment| attachment.handle == handle)
            .map(|attachment| Attachment {
                name: attachment.name.clone(),
                bytes: attachment.name.into_bytes(),
            })
            .ok_or_else(|| {
                BackendError::Failed(
                    "No attachment has that handle; `read` names the handles of a message."
                        .to_string(),
                )
            })
    }
}

fn page(address: &str, query: &MailQuery) -> Result<MessagePage, BackendError> {
    let mut matched: Vec<Seeded> = snapshot(address)
        .into_iter()
        .filter(|seeded| matches(seeded, query))
        .collect();
    matched.sort_by_key(|seeded| std::cmp::Reverse(seeded.message.date));
    let start = match query.continuation.as_deref() {
        Some(continuation) => decode(continuation).ok_or_else(|| {
            BackendError::Failed(
                "The continuation is not one this provider issued; pass back the one a page returned."
                    .to_string(),
            )
        })?,
        None => 0,
    };
    let messages: Vec<MessageSummary> = matched
        .iter()
        .skip(start)
        .take(query.limit)
        .map(|seeded| MessageSummary {
            id: seeded.message.id.clone(),
            from: seeded.message.from.clone(),
            subject: seeded.message.subject.clone(),
            date: seeded.message.date,
            unread: seeded.unread,
            attachments: !seeded.message.attachments.is_empty(),
        })
        .collect();
    let consumed = start + messages.len();
    let continuation = (consumed < matched.len()).then(|| encode(consumed));
    let notes = query
        .attachments
        .is_some()
        .then_some(QueryNote {
            filter: Filter::Attachments,
            kind: NoteKind::NotApplied,
        })
        .into_iter()
        .collect();
    Ok(MessagePage {
        messages,
        continuation,
        notes,
        unreadable: 0,
    })
}

fn encode(offset: usize) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(offset.to_string().as_bytes())
}

fn decode(continuation: &str) -> Option<usize> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(continuation)
        .ok()?;
    String::from_utf8(bytes).ok()?.parse().ok()
}

fn matches(seeded: &Seeded, query: &MailQuery) -> bool {
    if query.words.is_some()
        && !query.folder.as_deref().is_some_and(is_hidden)
        && seeded.folders.iter().any(|folder| is_hidden(folder))
    {
        return false;
    }
    let message = &seeded.message;
    if let Some(folder) = &query.folder
        && !seeded.folders.iter().any(|candidate| candidate == folder)
    {
        return false;
    }
    if query.unread.is_some_and(|wanted| wanted != seeded.unread) {
        return false;
    }
    if query
        .sender
        .as_deref()
        .is_some_and(|sender| !contains(&message.from, sender))
    {
        return false;
    }
    if query
        .subject
        .as_deref()
        .is_some_and(|subject| !contains(&message.subject, subject))
    {
        return false;
    }
    if query.after.is_some_and(|after| message.date < after) {
        return false;
    }
    if query.before.is_some_and(|before| message.date >= before) {
        return false;
    }
    if let Some(words) = &query.words {
        let haystack = format!("{} {} {}", message.from, message.subject, message.body);
        if !words
            .split_whitespace()
            .all(|word| contains(&haystack, word))
        {
            return false;
        }
    }
    true
}

/// Whether a folder is one a search leaves out unless it is named.
fn is_hidden(folder: &str) -> bool {
    folder.eq_ignore_ascii_case("SPAM") || folder.eq_ignore_ascii_case("TRASH")
}

/// One attachment the tests hand a message.
pub(crate) fn attachment(name: &str, size: u64) -> AttachmentInfo {
    AttachmentInfo {
        name: name.to_string(),
        handle: format!("handle:{name}"),
        size,
        media_type: "application/octet-stream".to_string(),
    }
}
