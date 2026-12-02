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
    AccountContext, Attachment, AttachmentInfo, BackendError, Conversation, Filter, Folder,
    FolderList, MailBackend, MailQuery, Message, MessagePage, MessageSummary, NoteKind, QueryNote,
    contains,
};
use crate::services::contract::{HttpPort, HttpRequest, HttpResponse};
use crate::services::redact;
use crate::services::text;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde::Deserialize;
use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::Arc;

const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const STANDARD: [&str; 5] = ["INBOX", "SENT", "DRAFT", "SPAM", "TRASH"];
const STALE_HANDLE: &str = "The handle no longer names an attachment of this message; `read` the message again for current handles.";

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
        to: split_addresses(&payload.map_or_else(String::new, |payload| header(payload, "To"))),
        cc: split_addresses(&payload.map_or_else(String::new, |payload| header(payload, "Cc"))),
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
}

fn classify(account: &AccountContext<'_>, response: &HttpResponse) -> BackendError {
    let text = redact::clean(&response.text(), &[account.credential]);
    let lower = text.to_ascii_lowercase();
    match response.status {
        401 => BackendError::Credential,
        403 if lower.contains("insufficient") || lower.contains("permission_denied") => {
            BackendError::Permission
        }
        404 => BackendError::Gone,
        _ => BackendError::Failed(format!(
            "The provider answered HTTP {}: {text}",
            response.status
        )),
    }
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

/// The addresses one header names, split on the commas that separate them and not on a comma inside
/// a quoted display name or an angle-bracketed address.
fn split_addresses(value: &str) -> Vec<String> {
    let mut addresses = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut angle = 0usize;
    for c in value.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => {
                current.push(c);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            '<' if !quoted => {
                angle += 1;
                current.push(c);
            }
            '>' if !quoted => {
                angle = angle.saturating_sub(1);
                current.push(c);
            }
            ',' if !quoted && angle == 0 => {
                let address = current.trim();
                if !address.is_empty() {
                    addresses.push(address.to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    let address = current.trim();
    if !address.is_empty() {
        addresses.push(address.to_string());
    }
    addresses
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
    use super::{Body, Handle, Header, Payload, body_text, charset, has_attachments, words_query};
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
}
