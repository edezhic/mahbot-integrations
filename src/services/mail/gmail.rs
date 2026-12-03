//! Gmail, over the host's HTTP port.
//!
//! The filters are applied here on the message's own timestamp and text, so the meaning the tool
//! promised is the meaning the caller gets; only the word search is the provider's own, and that
//! is reported as approximate. An identifier this backend returns is Gmail's own stable identifier,
//! and an attachment handle is the message's identifier and the part's position in its part tree.
//! A page asks for each listed message's headers, so a large `limit` costs proportionally more
//! requests, and a conversation arrives in one answer. Gmail lists newest first, and the page is
//! re-sorted by the message's own timestamp.

use super::backend::{
    AccountContext, Attachment, AttachmentInfo, BackendError, Conversation, Direction, Filter,
    Folder, FolderList, MailBackend, MailQuery, Mark, Message, MessagePage, MessageSummary,
    NoteKind, Outgoing, QueryNote, Sent, contains,
};
use super::mime;
use crate::services::contract::{HttpPort, HttpRequest, HttpResponse};
use crate::services::redact;
use crate::services::text;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use regex::Regex;
use serde::Deserialize;
use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const UPLOAD: &str = "https://gmail.googleapis.com/upload/gmail/v1/users/me";
const STANDARD: [&str; 5] = ["INBOX", "SENT", "DRAFT", "SPAM", "TRASH"];
const STALE_HANDLE: &str = "The handle no longer names an attachment of this message; `read` the message again for current handles.";
/// The most bytes of a request body compared against a refusal, to tell an echoed request from the
/// provider's own words.
const ECHO_HEAD: usize = 64;
/// The shortest run of a message recognised as the caller's own text in a refusal.
const ECHO_RUN: usize = 12;
/// The longest run of a message compared against a refusal.
const ECHO_RUN_MAX: usize = 64;
/// The most runs of one message compared against a refusal.
const ECHO_RUNS: usize = 64;
/// The largest JSON body one request may carry; a message that would need more goes as an upload.
const SIMPLE_REQUEST_LIMIT: usize = 5 * 1024 * 1024;
/// The ceiling Gmail states for one message.
const MESSAGE_LIMIT: u64 = 35 * 1024 * 1024;

pub(crate) struct Gmail {
    http: Arc<dyn HttpPort>,
}

impl Gmail {
    pub(crate) fn new(http: Arc<dyn HttpPort>) -> Self {
        Self { http }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        account: &AccountContext<'_>,
        url: &str,
    ) -> Result<T, BackendError> {
        let request = HttpRequest::new("GET", url)
            .header("authorization", format!("Bearer {}", account.credential))
            .header("accept", "application/json");
        let response = self.http.execute(request).await.map_err(|error| {
            BackendError::Failed(format!(
                "The request to the provider failed: {}",
                redact::clean(&format!("{error:#}"), &[account.credential])
            ))
        })?;
        if (200..300).contains(&response.status) {
            return serde_json::from_slice(&response.body).map_err(|_| {
                BackendError::Failed(
                    "The provider answered something that is not JSON.".to_string(),
                )
            });
        }
        Err(classify(account, &response))
    }

    /// Performs one request that changes the account, answering what the provider said.
    ///
    /// A request whose transport failed is `Unconfirmed`: the provider may have applied the change
    /// before the answer was lost, so the caller must not report it as refused. `private` is the
    /// text the request carries, which a refusal must never be read as quoting.
    async fn write(
        &self,
        account: &AccountContext<'_>,
        method: &str,
        url: &str,
        body: Option<(&str, Vec<u8>)>,
        private: &[&[u8]],
    ) -> Result<HttpResponse, BackendError> {
        let mut request = HttpRequest::new(method, url)
            .header("authorization", format!("Bearer {}", account.credential))
            .header("accept", "application/json");
        if let Some((media_type, bytes)) = body {
            request = request.header("content-type", media_type).body(bytes);
        }
        let head = request.body[..request.body.len().min(ECHO_HEAD)].to_vec();
        // A transport error may quote the request, and the request carries a private message, so
        // nothing of it reaches the answer.
        let response = self.http.execute(request).await.map_err(|_| {
            BackendError::Unconfirmed("The request to the provider failed.".to_string())
        })?;
        if (200..300).contains(&response.status) {
            return Ok(response);
        }
        Err(classify_write(account, &response, &head, private))
    }

    /// Adds or removes one label on one message.
    async fn modify(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        body: Vec<u8>,
    ) -> Result<(), BackendError> {
        self.write(
            account,
            "POST",
            &format!("{BASE}/messages/{}/modify", encode(message)),
            Some(("application/json", body)),
            &[],
        )
        .await?;
        Ok(())
    }

    /// Refuses a draft plainly: Gmail does not let a draft's labels change, and its own refusal
    /// names a label rather than saying why.
    async fn mutable(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<(), BackendError> {
        let held: MessageBody = self
            .get(
                account,
                &format!("{BASE}/messages/{}?format=minimal", encode(message)),
            )
            .await?;
        if held.labels.iter().any(|label| label == "DRAFT") {
            return Err(BackendError::Failed(
                "Gmail does not let a draft message be changed this way; send or discard it instead."
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// One composed message as the request that carries it: the resource as a JSON body when the
    /// message fits one, otherwise a `multipart/related` upload whose metadata part is the same
    /// resource with the message bytes left to the media part. `wrap` puts the message resource
    /// inside the resource its endpoint takes. `method` is the verb both endpoints take, and `path`
    /// the endpoint under each base.
    async fn submit(
        &self,
        account: &AccountContext<'_>,
        message: &Outgoing,
        wrap: impl FnOnce(serde_json::Value) -> serde_json::Value,
        method: &str,
        path: &str,
    ) -> Result<HttpResponse, BackendError> {
        let bytes = mime::compose(message);
        let private = [bytes.as_slice(), message.body.as_bytes()];
        if fits_json(&bytes) {
            let resource = wrap(message_resource(Some(&bytes), message.thread.as_deref()));
            return self
                .write(
                    account,
                    method,
                    &format!("{BASE}/{path}"),
                    Some(("application/json", resource.to_string().into_bytes())),
                    &private,
                )
                .await;
        }
        let metadata = wrap(message_resource(None, message.thread.as_deref())).to_string();
        let boundary = upload_boundary(&bytes);
        let content_type = format!("multipart/related; boundary={boundary}");
        let body = upload_body(&metadata, &bytes, &boundary);
        self.write(
            account,
            method,
            &format!("{UPLOAD}/{path}?uploadType=multipart"),
            Some((&content_type, body)),
            &private,
        )
        .await
    }
}

fn full(message: &MessageBody) -> Result<Message, BackendError> {
    let payload = message.payload.as_ref();
    let mut attachments = Vec::new();
    if let Some(payload) = payload {
        collect_attachments(message, payload, &mut attachments);
    }
    let body = match payload {
        Some(payload) => body_text(payload)?,
        None => String::new(),
    };
    Ok(Message {
        id: message.id.clone(),
        thread: message.thread.clone(),
        from: payload.map_or_else(String::new, |payload| header(payload, "From")),
        to: mime::split_addresses(
            &payload.map_or_else(String::new, |payload| header(payload, "To")),
        ),
        cc: mime::split_addresses(
            &payload.map_or_else(String::new, |payload| header(payload, "Cc")),
        ),
        date: internal(message),
        subject: payload.map_or_else(String::new, |payload| header(payload, "Subject")),
        body,
        attachments,
    })
}

#[async_trait]
impl MailBackend for Gmail {
    async fn folders(&self, account: &AccountContext<'_>) -> Result<FolderList, BackendError> {
        let body: Labels = self.get(account, &format!("{BASE}/labels")).await?;
        let folders = body
            .labels
            .into_iter()
            .filter(|label| label.kind != "system" || STANDARD.contains(&label.id.as_str()))
            .map(|label| Folder {
                standard: STANDARD.contains(&label.id.as_str()),
                id: label.id,
                name: label.name,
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
        let words = query.words.as_deref();
        let mut url = format!("{BASE}/messages?maxResults={}", query.limit);
        if let Some(folder) = &query.folder {
            let _ = write!(url, "&labelIds={}", encode(folder));
        }
        let in_spam_or_trash = query.folder.as_deref().is_some_and(|folder| {
            folder.eq_ignore_ascii_case("SPAM") || folder.eq_ignore_ascii_case("TRASH")
        });
        if in_spam_or_trash {
            // Gmail leaves spam and trash out of a listing unless it is asked for them.
            url.push_str("&includeSpamTrash=true");
        }
        if let Some(words) = words {
            let mut terms = words_query(words);
            if terms.is_empty() {
                return Err(BackendError::Failed(
                    "The words hold nothing to search for; name other words.".to_string(),
                ));
            }
            if !in_spam_or_trash {
                terms.push_str(" -in:spam -in:trash");
            }
            let _ = write!(url, "&q={}", encode(&terms));
        }
        if let Some(continuation) = &query.continuation {
            let _ = write!(url, "&pageToken={}", encode(continuation));
        }
        let listing: Listing = self.get(account, &url).await?;
        let mut messages = Vec::new();
        let mut attachments_unknown = false;
        let mut unreadable = 0;
        for listed in listing.messages {
            let metadata: MessageBody = match self
                .get(
                    account,
                    &format!(
                        "{BASE}/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=Subject",
                        encode(&listed.id)
                    ),
                )
                .await
            {
                Ok(metadata) => metadata,
                // A message deleted between the listing and this request leaves the rest of the
                // page readable. Anything else — an outage, a throttle, a refusal — stops the
                // call with its reason rather than answering an empty page.
                Err(BackendError::Gone) => {
                    unreadable += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let known = metadata.payload.is_some();
            if query.attachments.is_some() && !known {
                attachments_unknown = true;
            }
            if let Some(summary) = summarise(&metadata, query, known) {
                messages.push(summary);
            }
        }
        messages.sort_by_key(|message| Reverse(message.date));
        let mut notes = Vec::new();
        if words.is_some() {
            notes.push(QueryNote {
                filter: Filter::Words,
                kind: NoteKind::Approximated,
            });
        }
        if attachments_unknown {
            notes.push(QueryNote {
                filter: Filter::Attachments,
                kind: NoteKind::NotApplied,
            });
        }
        Ok(MessagePage {
            messages,
            continuation: listing.next,
            notes,
            unreadable,
        })
    }

    async fn read(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<Message, BackendError> {
        let body: MessageBody = self
            .get(
                account,
                &format!("{BASE}/messages/{}?format=full", encode(message)),
            )
            .await?;
        Ok(full(&body)?)
    }

    async fn thread(
        &self,
        account: &AccountContext<'_>,
        thread: &str,
    ) -> Result<Conversation, BackendError> {
        let body: ConversationBody = self
            .get(
                account,
                &format!("{BASE}/threads/{}?format=full", encode(thread)),
            )
            .await?;
        let mut messages = Vec::with_capacity(body.messages.len());
        let mut unreadable = 0;
        for message in &body.messages {
            // `full` reads only the message it was handed, so a failure is that message's own: one
            // unreadable message must not hide the rest of the conversation.
            match full(message) {
                Ok(message) => messages.push(message),
                Err(_) => unreadable += 1,
            }
        }
        messages.sort_by_key(|message| message.date);
        Ok(Conversation {
            messages,
            unreadable,
        })
    }

    async fn attachment(
        &self,
        account: &AccountContext<'_>,
        handle: &str,
    ) -> Result<Attachment, BackendError> {
        let parts = Handle::parse(handle)?;
        let message: MessageBody = self
            .get(
                account,
                &format!("{BASE}/messages/{}?format=full", encode(&parts.message)),
            )
            .await?;
        let payload = message.payload.as_ref().ok_or_else(|| {
            BackendError::Failed("The provider returned a message with no parts.".to_string())
        })?;
        let mut walked = Vec::new();
        walk(payload, &mut walked);
        let part = walked
            .get(parts.part)
            .ok_or_else(|| BackendError::Failed(STALE_HANDLE.to_string()))?;
        let body = part
            .body
            .as_ref()
            .filter(|body| {
                !part.filename.is_empty() && (body.attachment.is_some() || body.data.is_some())
            })
            .ok_or_else(|| BackendError::Failed(STALE_HANDLE.to_string()))?;
        let bytes = if let Some(attachment) = body.attachment.as_deref() {
            let fetched: AttachmentBody = self
                .get(
                    account,
                    &format!(
                        "{BASE}/messages/{}/attachments/{}",
                        encode(&parts.message),
                        encode(attachment)
                    ),
                )
                .await?;
            decode_attachment(fetched.data.as_deref())?
        } else {
            decode_attachment(body.data.as_deref())?
        };
        Ok(Attachment {
            name: part.filename.clone(),
            bytes,
        })
    }

    async fn send(
        &self,
        account: &AccountContext<'_>,
        message: &Outgoing,
    ) -> Result<Sent, BackendError> {
        let response = self
            .submit(
                account,
                message,
                std::convert::identity,
                "POST",
                "messages/send",
            )
            .await?;
        let answer: SendAnswer = deserialize_write(&response)?;
        Ok(Sent {
            location: location(&answer.labels),
        })
    }

    async fn draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Outgoing, BackendError> {
        let answer: DraftAnswer = self
            .get(
                account,
                &format!("{BASE}/drafts/{}?format=raw", encode(draft)),
            )
            .await?;
        let message = answer
            .message
            .ok_or_else(|| BackendError::Failed("The draft carries no message.".to_string()))?;
        let raw = message
            .raw
            .ok_or_else(|| BackendError::Failed("The draft carries no message.".to_string()))?;
        let bytes = decode(&raw)?;
        let mut parsed = mime::parse(&bytes, Some(account.address)).ok_or_else(|| {
            BackendError::Failed(
                "The draft carries something this tool would not write back, so editing it here \
                 would drop what else it carries; edit it in the mail client that wrote it."
                    .to_string(),
            )
        })?;
        // The conversation is the provider's, not the message's, so it is read here.
        parsed.thread = (!message.thread.is_empty()).then_some(message.thread);
        Ok(parsed)
    }

    async fn save_draft(
        &self,
        account: &AccountContext<'_>,
        draft: Option<&str>,
        message: &Outgoing,
    ) -> Result<String, BackendError> {
        let (method, path) = match draft {
            Some(id) => ("PUT", format!("drafts/{}", encode(id))),
            None => ("POST", "drafts".to_string()),
        };
        let response = self
            .submit(
                account,
                message,
                |raw| serde_json::json!({ "message": raw }),
                method,
                &path,
            )
            .await?;
        let answer: DraftAnswer = deserialize_write(&response)?;
        Ok(answer.id)
    }

    async fn send_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<Sent, BackendError> {
        let body = serde_json::json!({ "id": draft }).to_string().into_bytes();
        let response = self
            .write(
                account,
                "POST",
                &format!("{BASE}/drafts/send"),
                Some(("application/json", body)),
                &[],
            )
            .await?;
        let answer: SendAnswer = deserialize_write(&response)?;
        Ok(Sent {
            location: location(&answer.labels),
        })
    }

    async fn discard_draft(
        &self,
        account: &AccountContext<'_>,
        draft: &str,
    ) -> Result<(), BackendError> {
        self.write(
            account,
            "DELETE",
            &format!("{BASE}/drafts/{}", encode(draft)),
            None,
            &[],
        )
        .await?;
        Ok(())
    }

    async fn file(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        folder: &str,
        direction: Direction,
    ) -> Result<(), BackendError> {
        let known = self.folders(account).await?;
        if !known.folders.iter().any(|listed| listed.id == folder) {
            return Err(BackendError::Failed(format!(
                "No folder has the identifier {folder}; `folders` lists them."
            )));
        }
        if folder == "SENT" || folder == "DRAFT" {
            // Gmail applies these two itself; every other standard label, TRASH and SPAM included,
            // can be added and removed.
            return Err(BackendError::Failed(format!(
                "Gmail files a message under {folder} itself, so it cannot be put there or taken out of it."
            )));
        }
        self.mutable(account, message).await?;
        self.modify(account, message, label_change(folder, direction))
            .await
    }

    async fn archive(
        &self,
        account: &AccountContext<'_>,
        message: &str,
    ) -> Result<(), BackendError> {
        self.mutable(account, message).await?;
        self.modify(account, message, label_change("INBOX", Direction::Remove))
            .await
    }

    async fn trash(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        direction: Direction,
    ) -> Result<(), BackendError> {
        let action = match direction {
            Direction::Add => "trash",
            Direction::Remove => "untrash",
        };
        self.mutable(account, message).await?;
        self.write(
            account,
            "POST",
            &format!("{BASE}/messages/{}/{action}", encode(message)),
            None,
            &[],
        )
        .await?;
        Ok(())
    }

    async fn mark(
        &self,
        account: &AccountContext<'_>,
        message: &str,
        mark: Mark,
    ) -> Result<(), BackendError> {
        let (label, direction) = match mark {
            Mark::Read => ("UNREAD", Direction::Remove),
            Mark::Unread => ("UNREAD", Direction::Add),
            Mark::Starred => ("STARRED", Direction::Add),
            Mark::Unstarred => ("STARRED", Direction::Remove),
        };
        self.mutable(account, message).await?;
        self.modify(account, message, label_change(label, direction))
            .await
    }

    fn message_limit(&self) -> Option<u64> {
        Some(MESSAGE_LIMIT)
    }
}

fn classify(account: &AccountContext<'_>, response: &HttpResponse) -> BackendError {
    let text = redact::clean(&response.text(), &[account.credential]);
    match response.status {
        401 => BackendError::Credential,
        403 if is_permission(&text) => BackendError::Permission,
        404 => BackendError::Gone,
        _ => BackendError::Failed(format!(
            "The provider answered HTTP {}: {text}",
            response.status
        )),
    }
}

/// Why a write was refused.
///
/// A refusal of a message too large states the limit the provider applies, or says the message was
/// refused for its size and repeats the provider's words. Nothing else carries the provider's words:
/// a provider that echoes the request would echo a private message into an answer.
fn classify_write(
    account: &AccountContext<'_>,
    response: &HttpResponse,
    request: &[u8],
    private: &[&[u8]],
) -> BackendError {
    let status = response.status;
    match status {
        401 => BackendError::Credential,
        404 => BackendError::Gone,
        // A server error leaves it unknown whether the provider applied the change before failing.
        status if status >= 500 => {
            BackendError::Unconfirmed(format!("The provider answered HTTP {status}."))
        }
        400 | 403 | 413 => {
            let words = provider_words(response);
            // A refusal that quotes the request or the message is not the provider's own
            // statement, so nothing in it is read as a size limit or a permission.
            if quotes(request, private, &words) {
                return status_only(status);
            }
            if status == 403 && is_permission(&words) {
                return BackendError::Permission;
            }
            // A 413 is the provider's own statement that the message is too large, whether or not
            // its body says so in words this tool can read.
            if status == 413 || is_size(&words) {
                return match (stated_limit(&words), words.is_empty()) {
                    (Some(limit), _) => BackendError::TooLarge(limit),
                    (None, true) => BackendError::Failed(
                        "The provider refused the message as too large.".to_string(),
                    ),
                    (None, false) => BackendError::Failed(format!(
                        "The provider refused the message as too large: {}",
                        redact::clean(&words, &[account.credential])
                    )),
                };
            }
            status_only(status)
        }
        status => status_only(status),
    }
}

fn status_only(status: u16) -> BackendError {
    BackendError::Failed(format!("The provider answered HTTP {status}."))
}

/// Whether the provider's words quote the request or one of the private texts it carried.
fn quotes(request: &[u8], private: &[&[u8]], words: &str) -> bool {
    carries(words, request)
        || private
            .iter()
            .any(|text| needles(text).iter().any(|run| carries(words, run)))
}

fn carries(words: &str, run: &[u8]) -> bool {
    !run.is_empty()
        && words
            .as_bytes()
            .windows(run.len())
            .any(|window| window == run)
}

/// The provider's own words in a refusal: the message and status of a JSON error body, or empty
/// when the body is not one. A body that is not the provider's error shape states nothing.
fn provider_words(response: &HttpResponse) -> String {
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&response.body) else {
        return String::new();
    };
    let error = body.get("error").unwrap_or(&body);
    [error.get("message"), error.get("status")]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The runs of a message a refusal must not be read as quoting: each header value and body line
/// long enough to be recognised as the caller's own text. A message longer than the run budget is
/// scanned only as far as a refusal could carry it.
fn needles(message: &[u8]) -> Vec<&[u8]> {
    let mut runs = Vec::new();
    let mut in_headers = true;
    for line in message.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if in_headers && line.is_empty() {
            in_headers = false;
            continue;
        }
        // Only a header line carries a name before its value; a body line is the caller's text
        // whole.
        let run = if in_headers {
            line.iter()
                .position(|byte| *byte == b':')
                .map_or(line, |at| line[at + 1..].trim_ascii())
        } else {
            line
        };
        if run.len() >= ECHO_RUN {
            runs.push(&run[..run.len().min(ECHO_RUN_MAX)]);
            if runs.len() == ECHO_RUNS {
                break;
            }
        }
    }
    runs
}

fn is_permission(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("insufficient") || lower.contains("permission_denied")
}

fn is_size(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["size", "exceeds", "too large"]
        .iter()
        .any(|word| lower.contains(word))
}

/// A size a refusal states: a number with its unit, grouped or not and with an optional fraction.
static STATED_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^0-9.,_])([0-9]{1,3}(?:[ .,_][0-9]{3})+|[0-9]+)(?:\.([0-9]+))?\s*(kib|kb|gib|gb|mib|mb|bytes|byte)\b",
    )
    .expect("a valid pattern")
});

/// The size limit a refusal states, in bytes, or `None` when it states none.
///
/// Only a refusal that names exactly one size states a limit: a refusal that echoes the message it
/// refused carries numbers of its own, and the pattern matches no number that continues a grouping
/// or a fraction of another.
fn stated_limit(text: &str) -> Option<u64> {
    let mut stated = None;
    for found in STATED_LIMIT.captures_iter(text) {
        if stated.is_some() {
            return None;
        }
        stated = Some(size_of(&found)?);
    }
    stated
}

/// One matched size in bytes.
fn size_of(found: &regex::Captures<'_>) -> Option<u64> {
    let fraction = found.get(2).map_or("", |fraction| fraction.as_str());
    let fraction = &fraction[..fraction.len().min(6)];
    let digits: String = found[1]
        .chars()
        .filter(char::is_ascii_digit)
        .chain(fraction.chars())
        .collect();
    let scale: u128 = match found[3].to_ascii_lowercase().as_str() {
        "kib" | "kb" => 1024,
        "gib" | "gb" => 1024 * 1024 * 1024,
        "mib" | "mb" => 1024 * 1024,
        _ => 1,
    };
    let divisor = 10u128.pow(u32::try_from(fraction.len()).ok()?);
    let number: u128 = digits.parse().ok()?;
    u64::try_from(number.saturating_mul(scale) / divisor).ok()
}

/// The answer to a write: one that cannot be read leaves it unknown whether the provider applied
/// the change, so it is not reported as a refusal.
fn deserialize_write<T: serde::de::DeserializeOwned>(
    response: &HttpResponse,
) -> Result<T, BackendError> {
    serde_json::from_slice(&response.body).map_err(|_| {
        BackendError::Unconfirmed("The provider answered something that is not JSON.".to_string())
    })
}

/// The message resource: `bytes` when the request carries the message inline, `None` when the
/// media part does. The conversation is omitted when the message starts one.
fn message_resource(bytes: Option<&[u8]>, thread: Option<&str>) -> serde_json::Value {
    let mut message = serde_json::json!({});
    if let Some(bytes) = bytes {
        message["raw"] = serde_json::Value::String(URL_SAFE_NO_PAD.encode(bytes));
    }
    if let Some(thread) = thread {
        message["threadId"] = serde_json::Value::String(thread.to_string());
    }
    message
}

/// The bytes the JSON envelope around the message's base64 takes: `{"raw":…,"threadId":…}`, or the
/// same wrapped as a draft's `{"message":…}`.
const JSON_ENVELOPE: usize = 256;

/// Whether a message of `bytes` fits the JSON request the resource is sent as, rather than the
/// upload: the resource carries the message in base64 inside a small envelope.
fn fits_json(bytes: &[u8]) -> bool {
    bytes.len().div_ceil(3) * 4 + JSON_ENVELOPE <= SIMPLE_REQUEST_LIMIT
}

/// The `multipart/related` body that sends one message too large for a JSON request: the resource's
/// metadata, then the message bytes unchanged.
fn upload_body(metadata: &str, bytes: &[u8], boundary: &str) -> Vec<u8> {
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: message/rfc822\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// A boundary that occurs nowhere in `bytes`, so the parts it separates stay distinct. The suffix is
/// random, so no message can be built to keep colliding with it, and the uploaded bytes are the
/// message itself, so a candidate the message already contains is replaced rather than trusted.
fn upload_boundary(bytes: &[u8]) -> String {
    loop {
        let boundary = format!("=_mahbot_{:032x}", rand::random::<u128>());
        if !bytes
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
        {
            return boundary;
        }
    }
}

/// The body that adds or removes one label on one message.
fn label_change(folder: &str, direction: Direction) -> Vec<u8> {
    let body = match direction {
        Direction::Add => serde_json::json!({ "addLabelIds": [folder] }),
        Direction::Remove => serde_json::json!({ "removeLabelIds": [folder] }),
    };
    body.to_string().into_bytes()
}

/// Where the provider filed a message it accepted, by the provider's own name: `SENT` when the
/// answer names it, otherwise the first label it names, and `None` when it names none.
fn location(labels: &[String]) -> Option<String> {
    if labels.iter().any(|label| label == "SENT") {
        return Some("SENT".to_string());
    }
    labels.first().cloned()
}

/// One message as a listing shows it, or `None` when a filter leaves it out. A filter that cannot
/// be applied because the metadata carries no part tree is not applied and is reported separately.
fn summarise(
    message: &MessageBody,
    query: &MailQuery,
    payload_known: bool,
) -> Option<MessageSummary> {
    let from = message
        .payload
        .as_ref()
        .map_or_else(String::new, |payload| header(payload, "From"));
    let subject = message
        .payload
        .as_ref()
        .map_or_else(String::new, |payload| header(payload, "Subject"));
    let date = internal(message);
    let unread = message.labels.iter().any(|label| label == "UNREAD");
    let attachments = message.payload.as_ref().is_some_and(has_attachments);
    if query.unread.is_some_and(|wanted| wanted != unread) {
        return None;
    }
    if query
        .sender
        .as_deref()
        .is_some_and(|sender| !contains(&from, sender))
    {
        return None;
    }
    if query
        .subject
        .as_deref()
        .is_some_and(|wanted| !contains(&subject, wanted))
    {
        return None;
    }
    if query.after.is_some_and(|after| date < after) {
        return None;
    }
    if query.before.is_some_and(|before| date >= before) {
        return None;
    }
    if payload_known
        && query
            .attachments
            .is_some_and(|wanted| wanted != attachments)
    {
        return None;
    }
    Some(MessageSummary {
        id: message.id.clone(),
        from,
        subject,
        date,
        unread,
        attachments,
    })
}

fn body_text(payload: &Payload) -> Result<String, BackendError> {
    if let Some(plain) = part_text(payload, "text/plain")? {
        return Ok(plain);
    }
    Ok(part_text(payload, "text/html")?.map_or_else(String::new, |html| text::html_to_text(&html)))
}

fn part_text(payload: &Payload, wanted: &str) -> Result<Option<String>, BackendError> {
    let is_attachment = !payload.filename.is_empty()
        || payload
            .body
            .as_ref()
            .is_some_and(|body| body.attachment.is_some());
    if !is_attachment
        && payload.mime.eq_ignore_ascii_case(wanted)
        && let Some(data) = payload
            .body
            .as_ref()
            .and_then(|body| body.data.as_deref())
            .filter(|data| !data.is_empty())
    {
        return Ok(Some(text::decode(
            &decode(data)?,
            charset(payload).as_deref(),
        )));
    }
    for part in &payload.parts {
        if let Some(text) = part_text(part, wanted)? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// The parts a full message carries as attachments: each has a name and a body that can be fetched.
fn collect_attachments(message: &MessageBody, payload: &Payload, out: &mut Vec<AttachmentInfo>) {
    let mut parts = Vec::new();
    walk(payload, &mut parts);
    for (index, part) in parts.iter().enumerate() {
        if part.filename.is_empty() {
            continue;
        }
        let Some(body) = part.body.as_ref() else {
            continue;
        };
        if body.attachment.is_none() && body.data.is_none() {
            continue;
        }
        out.push(AttachmentInfo {
            name: part.filename.clone(),
            handle: Handle::encode(&message.id, index),
            size: body.size,
            media_type: part.mime.clone(),
        });
    }
}

fn walk<'a>(payload: &'a Payload, out: &mut Vec<&'a Payload>) {
    out.push(payload);
    for part in &payload.parts {
        walk(part, out);
    }
}

fn decode_attachment(data: Option<&str>) -> Result<Vec<u8>, BackendError> {
    let data = data.ok_or_else(|| {
        BackendError::Failed("The provider returned no attachment data.".to_string())
    })?;
    URL_SAFE_NO_PAD
        .decode(data)
        .or_else(|_| URL_SAFE.decode(data))
        .map_err(|_| {
            BackendError::Failed("The provider's attachment data is not base64url.".to_string())
        })
}

/// Whether the message carries an attachment. A metadata response carries a part's name but not
/// its body, so the name alone is what a listing can see.
fn has_attachments(payload: &Payload) -> bool {
    !payload.filename.is_empty() || payload.parts.iter().any(has_attachments)
}

fn header(payload: &Payload, name: &str) -> String {
    payload
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| unfold(&header.value))
        .unwrap_or_default()
}

/// A header value on one line: a folded continuation keeps the whitespace after its break, and any
/// other break becomes a space.
fn unfold(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\r' && c != '\n' {
            out.push(c);
            continue;
        }
        while chars.peek().is_some_and(|c| *c == '\r' || *c == '\n') {
            chars.next();
        }
        if !chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
            out.push(' ');
        }
    }
    out
}

fn charset(payload: &Payload) -> Option<String> {
    let content_type = header(payload, "Content-Type").to_ascii_lowercase();
    let (_, rest) = content_type.split_once("charset=")?;
    let value = rest
        .trim_start_matches('"')
        .split(['"', ';'])
        .next()
        .unwrap_or_default()
        .trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn internal(message: &MessageBody) -> i64 {
    message
        .internal
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok())
        .map_or(0, |milliseconds| milliseconds / 1000)
}

fn decode(data: &str) -> Result<Vec<u8>, BackendError> {
    URL_SAFE_NO_PAD
        .decode(data)
        .or_else(|_| URL_SAFE.decode(data))
        .map_err(|_| {
            BackendError::Failed("The provider's message body is not base64url.".to_string())
        })
}

fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The provider's own query syntax never reaches the caller: a caller's word is quoted, so a
/// character that would carry operator meaning outside quotes is literal inside them. Only a quote,
/// a backslash or a control character is removed first, because those would break the quoting.
fn words_query(words: &str) -> String {
    words
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|c| !matches!(c, '"' | '\\') && !c.is_control())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Deserialize)]
struct Labels {
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    messages: Vec<Listed>,
    #[serde(default, rename = "nextPageToken")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Listed {
    id: String,
}

#[derive(Deserialize)]
struct MessageBody {
    id: String,
    #[serde(default, rename = "threadId")]
    thread: String,
    #[serde(default, rename = "labelIds")]
    labels: Vec<String>,
    #[serde(default, rename = "internalDate")]
    internal: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default, rename = "mimeType")]
    mime: String,
    #[serde(default)]
    headers: Vec<Header>,
    #[serde(default)]
    parts: Vec<Payload>,
    body: Option<Body>,
    #[serde(default)]
    filename: String,
}

#[derive(Deserialize)]
struct Header {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    data: Option<String>,
    #[serde(default, rename = "attachmentId")]
    attachment: Option<String>,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct ConversationBody {
    #[serde(default)]
    messages: Vec<MessageBody>,
}

#[derive(Deserialize)]
struct AttachmentBody {
    #[serde(default)]
    data: Option<String>,
}

/// What the provider answers a message it sent, by either send path.
#[derive(Deserialize)]
struct SendAnswer {
    #[serde(default, rename = "labelIds")]
    labels: Vec<String>,
}

/// What the provider answers a draft it stored or read.
#[derive(Deserialize)]
struct DraftAnswer {
    id: String,
    #[serde(default)]
    message: Option<DraftMessage>,
}

#[derive(Deserialize)]
struct DraftMessage {
    #[serde(default)]
    raw: Option<String>,
    #[serde(default, rename = "threadId")]
    thread: String,
}

#[derive(Deserialize)]
struct Handle {
    #[serde(rename = "m")]
    message: String,
    #[serde(rename = "i")]
    part: usize,
}

impl Handle {
    fn encode(message: &str, part: usize) -> String {
        let value = serde_json::json!({ "m": message, "i": part });
        URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
    }

    fn parse(handle: &str) -> Result<Self, BackendError> {
        let invalid = || {
            BackendError::Failed(
                "The handle is not one this tool issued; `read` names the handles of a message."
                    .to_string(),
            )
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(handle)
            .or_else(|_| URL_SAFE.decode(handle))
            .map_err(|_| invalid())?;
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AccountContext, Body, ECHO_RUNS, Handle, Header, Payload, body_text, charset,
        classify_write, has_attachments, location, message_resource, needles, stated_limit,
        upload_body, words_query,
    };
    use crate::services::contract::HttpResponse;
    use crate::services::mail::backend::BackendError;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn part(mime: &str, filename: &str, attachment: Option<&str>, data: &str) -> Payload {
        Payload {
            mime: mime.to_string(),
            headers: Vec::new(),
            parts: Vec::new(),
            body: Some(Body {
                data: Some(URL_SAFE_NO_PAD.encode(data)),
                attachment: attachment.map(str::to_string),
                size: 0,
            }),
            filename: filename.to_string(),
        }
    }

    #[test]
    fn a_text_attachment_is_not_read_as_the_body() {
        let message = Payload {
            mime: "multipart/mixed".to_string(),
            headers: Vec::new(),
            parts: vec![
                part("text/plain", "note.txt", Some("a1"), "attachment text"),
                part("text/plain", "", None, "the body"),
            ],
            body: None,
            filename: String::new(),
        };
        assert_eq!(body_text(&message).unwrap(), "the body");
    }

    #[test]
    fn a_named_part_is_an_attachment_even_when_metadata_carries_no_body() {
        let message = Payload {
            mime: "multipart/mixed".to_string(),
            headers: Vec::new(),
            parts: vec![
                Payload {
                    mime: "image/png".to_string(),
                    headers: Vec::new(),
                    parts: Vec::new(),
                    body: Some(Body {
                        data: None,
                        attachment: None,
                        size: 10,
                    }),
                    filename: "inline.png".to_string(),
                },
                part("text/plain", "", None, "the body"),
            ],
            body: None,
            filename: String::new(),
        };
        assert!(has_attachments(&message));
    }

    #[test]
    fn provider_operators_never_reach_the_provider() {
        assert_eq!(
            words_query("from:boss -in:trash OR \"quoted\""),
            "\"from:boss\" \"-in:trash\" \"OR\" \"quoted\""
        );
        assert_eq!(
            words_query("2026-03-10 from:boss Q&A: (urgent)"),
            "\"2026-03-10\" \"from:boss\" \"Q&A:\" \"(urgent)\""
        );
    }

    #[test]
    fn an_attachments_filter_without_a_part_tree_is_not_applied() {
        let message = super::MessageBody {
            id: "m1".to_string(),
            thread: "t1".to_string(),
            labels: Vec::new(),
            internal: None,
            payload: None,
        };
        let query = super::MailQuery {
            attachments: Some(true),
            ..super::MailQuery::default()
        };
        assert!(super::summarise(&message, &query, false).is_some());
    }

    #[test]
    fn a_declared_charset_is_read_from_the_content_type() {
        let payload = Payload {
            mime: String::new(),
            headers: vec![Header {
                name: "Content-Type".to_string(),
                value: "text/plain; charset=\"iso-8859-1\"".to_string(),
            }],
            parts: Vec::new(),
            body: None,
            filename: String::new(),
        };
        assert_eq!(charset(&payload).as_deref(), Some("iso-8859-1"));
    }

    #[test]
    fn an_attachment_handle_names_the_part_it_came_from() {
        let inline = super::Payload {
            mime: "text/plain".to_string(),
            headers: Vec::new(),
            parts: Vec::new(),
            body: Some(super::Body {
                data: Some("aW5saW5l".to_string()),
                attachment: None,
                size: 6,
            }),
            filename: "note.txt".to_string(),
        };
        let attached = super::Payload {
            mime: "application/pdf".to_string(),
            headers: Vec::new(),
            parts: Vec::new(),
            body: Some(super::Body {
                data: None,
                attachment: Some("a1".to_string()),
                size: 10,
            }),
            filename: "report.pdf".to_string(),
        };
        let root = super::Payload {
            mime: "multipart/mixed".to_string(),
            headers: Vec::new(),
            parts: vec![inline, attached],
            body: None,
            filename: String::new(),
        };
        let message = super::MessageBody {
            id: "m1".to_string(),
            thread: "t1".to_string(),
            labels: Vec::new(),
            internal: None,
            payload: Some(root),
        };
        let mut found = Vec::new();
        super::collect_attachments(
            &message,
            message.payload.as_ref().expect("a payload"),
            &mut found,
        );
        assert_eq!(
            found.len(),
            2,
            "both a part with a filename and an id, and one without"
        );
        assert_eq!(found[0].name, "note.txt");
        assert_eq!(found[1].name, "report.pdf");
        assert_eq!(Handle::parse(&found[0].handle).unwrap().part, 1);
        assert_eq!(Handle::parse(&found[1].handle).unwrap().part, 2);
    }

    #[test]
    fn an_attachment_handle_survives_a_round_trip() {
        let handle = Handle::encode("m1", 2);
        let parsed = Handle::parse(&handle).expect("the handle parses");
        assert_eq!(parsed.message, "m1");
        assert_eq!(parsed.part, 2);
        assert!(Handle::parse("not a handle").is_err());
    }

    #[test]
    fn a_stated_size_limit_is_read_in_bytes() {
        assert_eq!(
            stated_limit("Request payload size exceeds the limit: 5242880 bytes."),
            Some(5 * 1024 * 1024)
        );
        assert_eq!(
            stated_limit("Message size exceeds the maximum allowed size of 36700160 bytes."),
            Some(35 * 1024 * 1024)
        );
        assert_eq!(
            stated_limit("The message is too large: 1234567 bytes."),
            Some(1_234_567),
            "a limit that is not a whole number of MiB keeps its bytes"
        );
        assert_eq!(
            stated_limit("The message is too large; the limit is 25 MB."),
            Some(25 * 1024 * 1024),
            "a limit the provider states in megabytes is not read as a byte count"
        );
        assert_eq!(
            stated_limit("Message too large."),
            None,
            "a refusal that states no size names no limit"
        );
        assert_eq!(
            stated_limit("Invalid message: order 4711 for 2026-03-10."),
            None,
            "a number the refusal carries for another reason is not a limit"
        );
    }

    #[test]
    fn a_stated_limit_is_read_with_its_unit_and_its_fraction() {
        assert_eq!(
            stated_limit("The message is too large: the limit is 34.2 MB."),
            Some(35_861_299),
            "a fraction is part of the number"
        );
        assert_eq!(
            stated_limit("Message size exceeds 5 242 880 bytes."),
            Some(5_242_880),
            "grouped digits are one number"
        );
        assert_eq!(
            stated_limit("Message size exceeds 5.242.880 bytes."),
            Some(5_242_880),
            "a number grouped with dots is one number"
        );
        assert_eq!(
            stated_limit("The message exceeds the 512 KB limit."),
            Some(512 * 1024),
            "a limit stated in kilobytes"
        );
        assert_eq!(
            stated_limit("Your message is 41 MB; the limit is 25 MB."),
            None,
            "a refusal that names two sizes states no single limit"
        );
        assert_eq!(
            stated_limit("The message is 34,2 MB."),
            None,
            "a number written with a decimal comma states no limit this tool can read"
        );
        assert_eq!(
            stated_limit("The message is 5 b."),
            None,
            "a single letter is not a unit a provider states"
        );
    }

    #[test]
    fn a_needle_keeps_a_body_line_whole_and_strips_a_header_name() {
        let message = b"Subject: the report is ready\r\n\r\nNote: it exceeds 5 MB and more\r\n";
        let runs = needles(message);
        assert!(runs.iter().any(|run| *run == b"the report is ready"));
        assert!(
            runs.iter()
                .any(|run| *run == b"Note: it exceeds 5 MB and more"),
            "a body line is the caller's text whole"
        );
    }

    #[test]
    fn a_refusal_is_compared_against_a_bounded_number_of_runs() {
        let message = b"a long enough line of the message\r\n".repeat(1000);
        assert_eq!(needles(&message).len(), ECHO_RUNS);
    }

    #[test]
    fn a_refusal_that_quotes_only_the_subject_names_no_limit() {
        let account = AccountContext::new("me@gmail.com", "token");
        let message = concat!(
            "MIME-Version: 1.0\r\nTo: alice@example.com\r\n",
            "Subject: the size is 5 MB and it exceeds what you allow\r\n\r\nbody\r\n",
        )
        .as_bytes();
        let quoted = HttpResponse::new(
            400,
            br#"{"error":{"code":400,"message":"the size is 5 MB and it exceeds what you allow"}}"#
                .to_vec(),
        );
        assert!(matches!(
            classify_write(&account, &quoted, b"", &[message]),
            BackendError::Failed(_)
        ));
        let stated = HttpResponse::new(
            400,
            br#"{"error":{"code":400,"message":"Message size exceeds the maximum allowed size of 36700160 bytes."}}"#
                .to_vec(),
        );
        assert!(matches!(
            classify_write(&account, &stated, b"", &[message]),
            BackendError::TooLarge(limit) if limit == 35 * 1024 * 1024
        ));
    }

    #[test]
    fn a_size_refusal_that_states_no_limit_repeats_the_provider() {
        let account = AccountContext::new("me@gmail.com", "token");
        let response = HttpResponse::new(
            400,
            br#"{"error":{"code":400,"message":"The message is too large for this server."}}"#
                .to_vec(),
        );
        let BackendError::Failed(answer) = classify_write(&account, &response, b"", &[]) else {
            panic!("a size refusal was not read as one");
        };
        assert!(
            answer.contains("refused the message as too large"),
            "{answer}"
        );
        assert!(
            answer.contains("The message is too large for this server."),
            "{answer}"
        );
    }

    #[test]
    fn a_size_refusal_without_a_json_body_is_still_a_size_refusal() {
        let account = AccountContext::new("me@gmail.com", "token");
        let response = HttpResponse::new(413, b"<html>the request was too large</html>".to_vec());
        let BackendError::Failed(answer) = classify_write(&account, &response, b"", &[]) else {
            panic!("a 413 was not read as a size refusal");
        };
        assert_eq!(answer, "The provider refused the message as too large.");
    }

    #[test]
    fn a_refusal_that_quotes_the_body_names_no_limit() {
        let account = AccountContext::new("me@gmail.com", "token");
        let body = b"the attachment is 5 MB and it exceeds the limit\r\n";
        let response = HttpResponse::new(
            400,
            br#"{"error":{"code":400,"message":"the attachment is 5 MB and it exceeds the limit"}}"#
                .to_vec(),
        );
        let BackendError::Failed(answer) = classify_write(&account, &response, b"", &[body]) else {
            panic!("a refusal that quotes the message was read as the provider's words");
        };
        assert_eq!(answer, "The provider answered HTTP 400.", "{answer}");
    }

    #[test]
    fn an_upload_body_carries_the_message_unchanged_after_its_metadata() {
        let message = b"Subject: hi\r\n\r\nbody\r\n";
        let metadata = message_resource(None, Some("t1")).to_string();
        let body = String::from_utf8(upload_body(&metadata, message, "b1"))
            .expect("the upload body is text");
        assert_eq!(
            body,
            "--b1\r\nContent-Type: application/json\r\n\r\n{\"threadId\":\"t1\"}\r\n--b1\r\nContent-Type: message/rfc822\r\n\r\nSubject: hi\r\n\r\nbody\r\n\r\n--b1--\r\n"
        );
        assert_eq!(
            serde_json::json!({ "message": message_resource(None, Some("t1")) }).to_string(),
            r#"{"message":{"threadId":"t1"}}"#,
            "a draft's metadata keeps the resource that wraps its message"
        );
        assert_eq!(message_resource(None, None), serde_json::json!({}));
        assert_eq!(
            message_resource(Some(b"Subject: hi\r\n\r\nbody\r\n"), Some("t1"))["threadId"],
            serde_json::json!("t1")
        );
    }

    #[test]
    fn a_sent_message_lands_where_the_provider_filed_it() {
        assert_eq!(location(&["SENT".to_string()]).as_deref(), Some("SENT"));
        assert_eq!(
            location(&["INBOX".to_string(), "SENT".to_string()]).as_deref(),
            Some("SENT"),
            "SENT is preferred over any other label the answer names"
        );
        assert_eq!(location(&[]), None);
    }
}
