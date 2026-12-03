//! A second backend for the tests: its provider filters, orders, threads and pages nothing, so the
//! backend does all of it, and it cannot apply one filter at all. It also does every writing action
//! itself in memory, which is what makes it prove the seam is not Google-shaped.
//!
//! This is a test double, not a shipped provider: it is compiled only for tests and is reachable
//! only by the provider identifier it registers.

use super::backend::{
    AccountContext, Attachment, AttachmentInfo, BackendError, Conversation, Direction, Filter,
    Folder, FolderList, MailBackend, MailQuery, Mark, Message, MessagePage, MessageSummary,
    NoteKind, Outgoing, QueryNote, Sent, contains,
};
use crate::services::provider::{Permission, ProviderProfile};
use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
            Permission::MailRead | Permission::MailWrite => "mail",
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
    pub starred: bool,
    pub message: Message,
    /// The bytes this backend was given for the handles it wrote; a seeded message has none.
    pub stored: Vec<(String, Vec<u8>)>,
}

/// One draft the fake provider holds.
struct Draft {
    account: String,
    id: String,
    message: Outgoing,
}

/// Everything the fake provider holds, and the counter its identifiers come from.
struct Store {
    messages: Vec<Seeded>,
    drafts: Vec<Draft>,
    next: usize,
}

static STORE: Mutex<Store> = Mutex::new(Store {
    messages: Vec::new(),
    drafts: Vec::new(),
    next: 0,
});

/// The store, with a poisoned lock treated as intact: every write under it is whole.
fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Put one message in the fake provider, in every folder named.
///
/// The account address is the isolation key: a test must use one no other test seeds.
pub(crate) fn seed(account: &str, folders: &[&str], unread: bool, message: Message) {
    store().messages.push(Seeded {
        account: account.to_string(),
        folders: folders.iter().map(|folder| (*folder).to_string()).collect(),
        unread,
        starred: false,
        message,
        stored: Vec::new(),
    });
}

/// The messages seeded for one account.
fn snapshot(account: &str) -> Vec<Seeded> {
    store()
        .messages
        .iter()
        .filter(|seeded| seeded.account == account)
        .map(|seeded| Seeded {
            account: seeded.account.clone(),
            folders: seeded.folders.clone(),
            unread: seeded.unread,
            starred: seeded.starred,
            message: seeded.message.clone(),
            stored: seeded.stored.clone(),
        })
        .collect()
}

struct SandboxBackend;

#[async_trait]
impl MailBackend for SandboxBackend {
    async fn folders(&self, account: &AccountContext<'_>) -> Result<FolderList, BackendError> {
        let store = store();
        let folders: Vec<Folder> = folder_ids(&store, account.address)
            .into_iter()
            .map(|id| Folder {
                standard: id == "Inbox",
                name: id.clone(),
                id,
            })
            .collect();
        Ok(FolderList {
            folders,
            overlapping: true,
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
            .find_map(|seeded| {
                let attachment = seeded
                    .message
                    .attachments
                    .iter()
                    .find(|attachment| attachment.handle == handle)?;
                let bytes = seeded
                    .stored
                    .iter()
                    .find(|(stored, _)| stored == handle)
                    .map_or_else(
                        || attachment.name.clone().into_bytes(),
                        |(_, bytes)| bytes.clone(),
                    );
                Some(Attachment {
                    name: attachment.name.clone(),
                    bytes,
                })
            })
            .ok_or_else(|| {
                BackendError::Failed(
                    "No attachment has that handle; `read` names the handles of a message."
                        .to_string(),
                )
            })
    }

    async fn send(
        &self,
        account: &AccountContext<'_>,
        message: &Outgoing,
    ) -> Result<Sent, BackendError> {
        let mut store = store();
        Ok(record_sent(&mut store, account.address, message))
    }

    async fn draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Outgoing, BackendError> {
        store()
            .drafts
            .iter()
            .find(|candidate| candidate.account == account.address && candidate.id == draft)
            .map(|candidate| candidate.message.clone())
            .ok_or_else(no_draft)
    }

    async fn save_draft(
        &self,
        account: &AccountContext<'_>,
        draft: Option<&str>,
        message: &Outgoing,
    ) -> Result<String, BackendError> {
        let mut store = store();
        if let Some(id) = draft {
            let stored = store
                .drafts
                .iter_mut()
                .find(|candidate| candidate.account == account.address && candidate.id == id)
                .ok_or_else(no_draft)?;
            stored.message = message.clone();
            return Ok(id.to_string());
        }
        let next = store.next;
        store.next += 1;
        let id = format!("draft-{next}");
        store.drafts.push(Draft {
            account: account.address.to_string(),
            id: id.clone(),
            message: message.clone(),
        });
        Ok(id)
    }

    async fn send_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Sent, BackendError> {
        let mut store = store();
        let position = store
            .drafts
            .iter()
            .position(|candidate| candidate.account == account.address && candidate.id == draft)
            .ok_or_else(no_draft)?;
        let removed = store.drafts.remove(position);
        Ok(record_sent(&mut store, account.address, &removed.message))
    }

    async fn discard_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<(), BackendError> {
        let mut store = store();
        let position = store
            .drafts
            .iter()
            .position(|candidate| candidate.account == account.address && candidate.id == draft)
            .ok_or_else(no_draft)?;
        store.drafts.remove(position);
        Ok(())
    }

    async fn file(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        folder: &str,
        direction: Direction,
    ) -> Result<(), BackendError> {
        let mut store = store();
        let folders = folder_ids(&store, account.address);
        let held = held_message(&mut store, account.address, message)?;
        if !folders.contains(folder) {
            return Err(BackendError::Failed(format!(
                "No folder has the identifier {folder}; `folders` lists them."
            )));
        }
        match direction {
            Direction::Add => {
                if !held.folders.iter().any(|candidate| candidate == folder) {
                    held.folders.push(folder.to_string());
                }
            }
            Direction::Remove => held.folders.retain(|candidate| candidate != folder),
        }
        Ok(())
    }

    async fn archive(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<(), BackendError> {
        let mut store = store();
        held_message(&mut store, account.address, message)?
            .folders
            .retain(|folder| folder != "Inbox");
        Ok(())
    }

    async fn trash(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        direction: Direction,
    ) -> Result<(), BackendError> {
        let mut store = store();
        let held = held_message(&mut store, account.address, message)?;
        match direction {
            Direction::Add => {
                held.folders.retain(|folder| folder != "Inbox");
                if !held.folders.iter().any(|folder| folder == "Trash") {
                    held.folders.push("Trash".to_string());
                }
            }
            Direction::Remove => {
                held.folders.retain(|folder| folder != "Trash");
                if !held.folders.iter().any(|folder| folder == "Inbox") {
                    held.folders.push("Inbox".to_string());
                }
            }
        }
        Ok(())
    }

    async fn mark(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        mark: Mark,
    ) -> Result<(), BackendError> {
        let mut store = store();
        let held = held_message(&mut store, account.address, message)?;
        match mark {
            Mark::Read => held.unread = false,
            Mark::Unread => held.unread = true,
            Mark::Starred => held.starred = true,
            Mark::Unstarred => held.starred = false,
        }
        Ok(())
    }

    fn message_limit(&self) -> Option<u64> {
        None
    }
}

/// The folder identifiers `account` answers for: the standard ones and those its messages carry.
fn folder_ids(store: &Store, account: &str) -> BTreeSet<String> {
    let mut ids: BTreeSet<String> = ["Inbox", "Sent", "Trash"]
        .into_iter()
        .map(str::to_string)
        .collect();
    for seeded in store
        .messages
        .iter()
        .filter(|seeded| seeded.account == account)
    {
        ids.extend(seeded.folders.iter().cloned());
    }
    ids
}

/// The stored message `account` holds under `id`.
fn held_message<'a>(
    store: &'a mut Store,
    account: &str,
    id: &str,
) -> Result<&'a mut Seeded, BackendError> {
    store
        .messages
        .iter_mut()
        .find(|seeded| seeded.account == account && seeded.message.id == id)
        .ok_or(BackendError::Gone)
}

/// Whether the fake provider holds the message `id` for `account` as starred, or `None` when it
/// holds no such message.
pub(crate) fn starred(account: &str, id: &str) -> Option<bool> {
    store()
        .messages
        .iter()
        .find(|seeded| seeded.account == account && seeded.message.id == id)
        .map(|seeded| seeded.starred)
}

/// Store `message` as sent for `account` and answer where it was filed.
fn record_sent(store: &mut Store, account: &str, message: &Outgoing) -> Sent {
    let next = store.next;
    store.next += 1;
    let thread = message.thread.clone().unwrap_or_else(|| format!("t{next}"));
    let mut attachments = Vec::with_capacity(message.attachments.len());
    let mut stored = Vec::with_capacity(message.attachments.len());
    for attachment in &message.attachments {
        let handle = format!("handle:{}", attachment.name);
        attachments.push(AttachmentInfo {
            name: attachment.name.clone(),
            handle: handle.clone(),
            size: attachment.bytes.len() as u64,
            media_type: "application/octet-stream".to_string(),
        });
        stored.push((handle, attachment.bytes.clone()));
    }
    store.messages.push(Seeded {
        account: account.to_string(),
        folders: vec!["Sent".to_string()],
        unread: false,
        starred: false,
        message: Message {
            id: format!("s{next}"),
            thread,
            from: account.to_string(),
            to: message.to.clone(),
            cc: message.cc.clone(),
            date: 0,
            subject: message.subject.clone(),
            body: message.body.clone(),
            attachments,
        },
        stored,
    });
    Sent {
        location: Some("Sent".to_string()),
    }
}

/// The failure `draft`, `save_draft`, `send_draft` and `discard_draft` answer for an unknown draft.
fn no_draft() -> BackendError {
    BackendError::Failed(
        "No draft has that identifier; `draft` names the identifier it returned.".to_string(),
    )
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
