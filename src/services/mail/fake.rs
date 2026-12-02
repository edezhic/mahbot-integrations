//! A fake Google: the token, revocation and Gmail endpoints the mail service calls, answered in
//! memory.
//!
//! It is a substitute for the host's HTTP port and answers only the URLs this package builds. The
//! code exchange is proved the way Google proves it — the client, the redirect the code was issued
//! for and the PKCE verifier — so a service that loses any of them cannot pass. A test drives the
//! person's consent, seeds the mailbox the fake holds, and reads back what the service asked for.

use crate::services::contract::{HttpPort, HttpRequest, HttpResponse};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

const GMAIL: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const GOOGLE_OAUTH: &str = "https://oauth2.googleapis.com";
const GOOGLE_SCOPES: &str = "openid email https://www.googleapis.com/auth/gmail.readonly";
const OTHER_SCOPES: &str = "mail";
const CODE: &str = "code-1";

/// The labels a Gmail account has: the five standard ones, one system label outside them, and one
/// the person made.
const LABELS: [(&str, &str, &str); 7] = [
    ("INBOX", "INBOX", "system"),
    ("SENT", "SENT", "system"),
    ("DRAFT", "DRAFT", "system"),
    ("SPAM", "SPAM", "system"),
    ("TRASH", "TRASH", "system"),
    ("CATEGORY_SOCIAL", "CATEGORY_SOCIAL", "system"),
    ("Label_1", "Work", "user"),
];

/// What a test drives on the fake: how the provider behaves, rather than what it holds.
#[derive(Default)]
#[expect(clippy::struct_excessive_bools)] // independent switches, not states of one thing
pub(crate) struct Controls {
    /// The address the identity token names.
    pub email: String,
    /// How long an issued access token lives, when the provider says.
    pub expires_in: Option<i64>,
    /// Whether a token response states the lifetime as a string.
    pub string_lifetime: bool,
    /// Whether a refresh issues a new refresh token and retires the one it was given.
    pub rotate: bool,
    /// Whether the code exchange fails.
    pub fail_exchange: bool,
    /// Whether a code exchange omits the refresh token, as a re-consent can.
    pub omit_refresh: bool,
    /// Whether a token response states no scope, as a provider that leaves the grant implicit.
    pub omit_scope: bool,
    /// Whether a refresh is refused, as a grant the person withdrew.
    pub refuse_refresh: bool,
    /// Whether a refresh fails, as a provider that is temporarily unavailable.
    pub fail_refresh: bool,
    /// Whether a revocation fails, echoing the token it was asked to revoke.
    pub fail_revoke: bool,
    /// Whether every Gmail call is refused as an unacceptable credential.
    pub refuse_access: bool,
    /// Whether every Gmail call is refused as a permission the grant does not carry.
    pub refuse_permission: bool,
    /// Whether a metadata response carries no part tree at all.
    pub omit_payload: bool,
    /// A message the listing shows but a later request cannot read, as one deleted in between.
    pub vanish: Option<String>,
    /// Whether every per-message request is refused as the provider being unavailable.
    pub fail_messages: bool,
    /// A message whose body arrives as bytes that are not base64, as a corrupted transfer does.
    pub corrupt: Option<String>,
    /// How long a token request waits before it is answered.
    pub delay_token: Option<std::time::Duration>,
    /// Whether a token request is never answered at all.
    pub stall_token: bool,
}

#[derive(Default)]
struct State {
    controls: Controls,
    client_id: String,
    client_secret: String,
    challenge: String,
    redirect: String,
    /// The state the authorization URL carried, which the redirect must echo.
    expected: String,
    code: String,
    issued: usize,
    refreshes: usize,
    /// Every refresh request the fake was handed, including the ones it refused.
    refresh_requests: usize,
    /// The barrier the next two token requests meet, so a test can contend a refresh.
    gate: Option<Arc<tokio::sync::Barrier>>,
    /// How many more token requests may join the barrier.
    gate_left: usize,
    /// Whether a token request yields once before it is answered.
    pause_token: bool,
    access: BTreeSet<String>,
    refresh: BTreeSet<String>,
    known: BTreeSet<String>,
    requests: Vec<HttpRequest>,
    queries: Vec<String>,
    revoked: Vec<String>,
    messages: Vec<Seeded>,
}

/// The credential a test's pre-authorized account carries, as the fake knows it. Distinctive so a
/// test asserting that no answer carries a token cannot trip over an ordinary word.
pub(crate) const SEED_ACCESS: &str = "seed-access";
pub(crate) const SEED_REFRESH: &str = "seed-refresh";

/// A provider the package's mail service can be pointed at, holding one mailbox and one OAuth
/// client.
pub(crate) struct FakeGoogle {
    state: Mutex<State>,
}

impl FakeGoogle {
    /// A fake whose client is the one this package's tests register, holding a grant made before
    /// the test started.
    pub(crate) fn new() -> Arc<Self> {
        let mut state = State {
            client_id: "client-id".to_string(),
            client_secret: "client-secret".to_string(),
            ..State::default()
        };
        for token in [SEED_ACCESS, SEED_REFRESH] {
            state.access.insert(token.to_string());
            state.refresh.insert(token.to_string());
            state.known.insert(token.to_string());
        }
        Arc::new(Self {
            state: Mutex::new(state),
        })
    }

    /// Change how the provider behaves.
    pub(crate) fn set(&self, change: impl FnOnce(&mut Controls)) {
        change(&mut self.lock().controls);
    }

    /// Put one message in the mailbox.
    pub(crate) fn seed(&self, message: Seeded) {
        self.lock().messages.push(message);
    }

    /// The person consents: the provider answers the authorization URL with a redirect carrying a
    /// code and the state it was given.
    pub(crate) fn authorize(&self, authorization_url: &str) -> String {
        let url = url::Url::parse(authorization_url).expect("an authorization URL");
        let params: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let mut state = self.lock();
        state.challenge = value(&params, "code_challenge")
            .expect("the authorization URL carries a challenge")
            .to_string();
        assert_eq!(
            value(&params, "code_challenge_method"),
            Some("S256"),
            "the authorization URL names no PKCE method"
        );
        state.redirect = value(&params, "redirect_uri")
            .expect("the authorization URL carries a redirect")
            .to_string();
        state.expected = value(&params, "state")
            .expect("the authorization URL carries a state")
            .to_string();
        state.code = CODE.to_string();
        format!("{}?code={CODE}&state={}", state.redirect, state.expected)
    }

    /// Every request the fake was handed, in the order it was handed them.
    pub(crate) fn requests(&self) -> Vec<HttpRequest> {
        self.lock().requests.clone()
    }

    /// How many refresh tokens the fake exchanged.
    pub(crate) fn refreshes(&self) -> usize {
        self.lock().refreshes
    }

    /// How many refresh requests the fake was handed, including the ones it refused.
    pub(crate) fn refresh_requests(&self) -> usize {
        self.lock().refresh_requests
    }

    /// Make the next two token requests wait for each other, so a test can contend one refresh.
    pub(crate) fn contend(&self) {
        let mut state = self.lock();
        state.gate = Some(Arc::new(tokio::sync::Barrier::new(2)));
        state.gate_left = 2;
    }

    /// Yield once before answering a token request, so two calls can meet a per-account lock.
    pub(crate) fn pause_token_requests(&self) {
        self.lock().pause_token = true;
    }

    /// Every search expression the fake was asked to search for.
    pub(crate) fn queries(&self) -> Vec<String> {
        self.lock().queries.clone()
    }

    /// Every token a revocation was asked to revoke.
    pub(crate) fn revoked(&self) -> Vec<String> {
        self.lock().revoked.clone()
    }

    /// Every token the fake has ever issued or accepted: what an answer must never carry.
    pub(crate) fn tokens(&self) -> Vec<String> {
        self.lock().known.iter().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl HttpPort for FakeGoogle {
    async fn execute(&self, request: HttpRequest) -> anyhow::Result<HttpResponse> {
        let token_request = request.url.ends_with("/token");
        let (gate, pause) = if token_request {
            let mut state = self.lock();
            let gate = if state.gate_left > 0 {
                state.gate_left -= 1;
                let gate = state.gate.clone();
                if state.gate_left == 0 {
                    state.gate = None;
                }
                gate
            } else {
                None
            };
            (gate, state.pause_token)
        } else {
            (None, false)
        };
        if pause {
            tokio::task::yield_now().await;
        }
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let delay = if token_request {
            self.lock().controls.delay_token
        } else {
            None
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if token_request && self.lock().controls.stall_token {
            self.lock().requests.push(request.clone());
            std::future::pending::<()>().await;
        }
        let mut state = self.lock();
        state.requests.push(request.clone());
        let response = if request.url.contains("/revoke") {
            revoke(&mut state, &request)
        } else if request.url.ends_with("/token") {
            token(&mut state, &request)
        } else if request.url.starts_with(GMAIL) {
            gmail(&mut state, &request)
        } else {
            respond(404, &json!({ "error": "not found" }))
        };
        Ok(response)
    }
}

/// One message the fake's mailbox holds, as the test writes it.
#[must_use]
pub(crate) struct Seeded {
    id: String,
    thread: String,
    labels: Vec<String>,
    /// Seconds since the Unix epoch.
    date: i64,
    headers: Vec<(String, String)>,
    parts: Vec<Part>,
}

struct Part {
    mime: String,
    filename: String,
    attachment: Option<String>,
    charset: String,
    bytes: Vec<u8>,
}

impl Seeded {
    pub(crate) fn new(id: &str, thread: &str, from: &str, subject: &str, date: i64) -> Self {
        Self {
            id: id.to_string(),
            thread: thread.to_string(),
            labels: Vec::new(),
            date,
            headers: vec![
                ("From".to_string(), from.to_string()),
                ("Subject".to_string(), subject.to_string()),
            ],
            parts: Vec::new(),
        }
    }

    pub(crate) fn to(mut self, addresses: &str) -> Self {
        self.headers.push(("To".to_string(), addresses.to_string()));
        self
    }

    pub(crate) fn cc(mut self, addresses: &str) -> Self {
        self.headers.push(("Cc".to_string(), addresses.to_string()));
        self
    }

    pub(crate) fn labels(mut self, labels: &[&str]) -> Self {
        self.labels = labels.iter().map(|label| (*label).to_string()).collect();
        self
    }

    pub(crate) fn text(self, body: &str) -> Self {
        self.part("text/plain", "utf-8", body.as_bytes())
    }

    pub(crate) fn html(self, body: &str) -> Self {
        self.part("text/html", "utf-8", body.as_bytes())
    }

    /// One body part, in the charset the sender declared it in.
    pub(crate) fn part(mut self, mime: &str, charset: &str, bytes: &[u8]) -> Self {
        self.parts.push(Part {
            mime: mime.to_string(),
            filename: String::new(),
            attachment: None,
            charset: charset.to_string(),
            bytes: bytes.to_vec(),
        });
        self
    }

    pub(crate) fn attachment(mut self, name: &str, id: &str, bytes: &[u8]) -> Self {
        self.parts.push(Part {
            mime: "application/octet-stream".to_string(),
            filename: name.to_string(),
            attachment: Some(id.to_string()),
            charset: String::new(),
            bytes: bytes.to_vec(),
        });
        self
    }

    /// The message as Gmail answers it, with the headers `metadata` asks for and no body data when
    /// it is the metadata format.
    fn render(&self, metadata: Option<&[String]>) -> Value {
        let mut headers: Vec<Value> = self
            .headers
            .iter()
            .filter(|(name, _)| {
                metadata.is_none_or(|wanted| {
                    wanted
                        .iter()
                        .any(|header| header.eq_ignore_ascii_case(name))
                })
            })
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        let inline = self.parts.len() == 1 && self.parts[0].attachment.is_none();
        let mime = if inline {
            self.parts[0].mime.clone()
        } else {
            "multipart/mixed".to_string()
        };
        if inline {
            headers.extend(self.parts[0].content_type());
        }
        let mut payload = json!({ "mimeType": mime, "headers": headers });
        if inline {
            payload["body"] = self.parts[0].body(metadata.is_some());
        } else {
            payload["parts"] = Value::Array(
                self.parts
                    .iter()
                    .map(|part| part.render(metadata.is_some()))
                    .collect(),
            );
        }
        json!({
            "id": self.id,
            "threadId": self.thread,
            "labelIds": self.labels,
            "internalDate": (self.date * 1000).to_string(),
            "payload": payload,
        })
    }

    /// The message as a metadata response with no part tree at all.
    fn without_payload(&self) -> Value {
        json!({
            "id": self.id,
            "threadId": self.thread,
            "labelIds": self.labels,
            "internalDate": (self.date * 1000).to_string(),
        })
    }

    /// The text the provider's own search matches against.
    fn searchable(&self) -> String {
        let mut text = String::new();
        for (_, value) in &self.headers {
            text.push_str(value);
            text.push(' ');
        }
        for part in &self.parts {
            text.push_str(&String::from_utf8_lossy(&part.bytes));
            text.push(' ');
        }
        text
    }
}

impl Part {
    /// The header a body part declares its charset in.
    fn content_type(&self) -> Option<Value> {
        (!self.charset.is_empty()).then(|| {
            json!({
                "name": "Content-Type",
                "value": format!("{}; charset={}", self.mime, self.charset),
            })
        })
    }

    fn body(&self, metadata: bool) -> Value {
        if let Some(id) = &self.attachment {
            return json!({ "attachmentId": id, "size": self.bytes.len() });
        }
        if metadata {
            return json!({ "size": self.bytes.len() });
        }
        json!({ "data": URL_SAFE_NO_PAD.encode(&self.bytes), "size": self.bytes.len() })
    }

    fn render(&self, metadata: bool) -> Value {
        json!({
            "partId": "0",
            "mimeType": self.mime,
            "filename": self.filename,
            "headers": self.content_type().into_iter().collect::<Vec<_>>(),
            "body": self.body(metadata),
        })
    }
}

fn token(state: &mut State, request: &HttpRequest) -> HttpResponse {
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    if value(&form, "client_id") != Some(state.client_id.as_str())
        || value(&form, "client_secret") != Some(state.client_secret.as_str())
    {
        return respond(401, &json!({ "error": "invalid_client" }));
    }
    match value(&form, "grant_type") {
        Some("authorization_code") => exchange(state, &form, &request.url),
        Some("refresh_token") => refresh(state, &form, &request.url),
        _ => respond(400, &json!({ "error": "unsupported_grant_type" })),
    }
}

fn exchange(state: &mut State, form: &[(String, String)], url: &str) -> HttpResponse {
    if state.controls.fail_exchange {
        return respond(500, &json!({ "error": "server_error" }));
    }
    let verifier = value(form, "code_verifier").unwrap_or_default();
    if value(form, "code") != Some(state.code.as_str())
        || value(form, "redirect_uri") != Some(state.redirect.as_str())
        || challenge(verifier) != state.challenge
    {
        return respond(400, &json!({ "error": "invalid_grant" }));
    }
    let (access, refresh) = issue(state);
    state.access.insert(access.clone());
    state.refresh.insert(refresh.clone());
    let email = state.controls.email.clone();
    let mut body = json!({
        "access_token": access,
        "expires_in": lifetime(&state.controls),
        "token_type": "Bearer",
        "id_token": identity(&email),
    });
    if !state.controls.omit_scope {
        body["scope"] = json!(scopes(url));
    }
    if !state.controls.omit_refresh {
        body["refresh_token"] = json!(refresh);
    }
    respond(200, &body)
}

fn refresh(state: &mut State, form: &[(String, String)], url: &str) -> HttpResponse {
    state.refresh_requests += 1;
    if state.controls.fail_refresh {
        return respond(503, &json!({ "error": "temporarily_unavailable" }));
    }
    let presented = value(form, "refresh_token").unwrap_or_default().to_string();
    if state.controls.refuse_refresh || !state.refresh.contains(&presented) {
        return respond(400, &json!({ "error": "invalid_grant" }));
    }
    state.refreshes += 1;
    let (access, issued) = issue(state);
    state.access.insert(access.clone());
    let refresh = if state.controls.rotate {
        state.refresh.remove(&presented);
        state.refresh.insert(issued.clone());
        issued
    } else {
        presented
    };
    let mut body = json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_in": lifetime(&state.controls),
    });
    if !state.controls.omit_scope {
        body["scope"] = json!(scopes(url));
    }
    respond(200, &body)
}

/// The lifetime as the controls state it: a number, or a string where the provider is told to.
fn lifetime(controls: &Controls) -> serde_json::Value {
    controls
        .expires_in
        .map_or(serde_json::Value::Null, |seconds| {
            if controls.string_lifetime {
                json!(seconds.to_string())
            } else {
                json!(seconds)
            }
        })
}

/// One pair of tokens the provider issues, recorded as what no answer may carry.
fn issue(state: &mut State) -> (String, String) {
    state.issued += 1;
    let access = format!("access-{}", state.issued);
    let refresh = format!("refresh-{}", state.issued);
    state.known.insert(access.clone());
    state.known.insert(refresh.clone());
    (access, refresh)
}

fn revoke(state: &mut State, request: &HttpRequest) -> HttpResponse {
    let token = url::Url::parse(&request.url)
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .find(|(name, _)| name == "token")
                .map(|(_, value)| value.into_owned())
        })
        .unwrap_or_default();
    state.revoked.push(token.clone());
    if state.controls.fail_revoke {
        return respond(
            500,
            &json!({ "error": format!("could not revoke {token}") }),
        );
    }
    respond(200, &json!({}))
}

fn gmail(state: &mut State, request: &HttpRequest) -> HttpResponse {
    let Ok(url) = url::Url::parse(&request.url) else {
        return respond(400, &json!({ "error": "not a url" }));
    };
    let bearer = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    if state.controls.refuse_access || !state.access.contains(bearer) {
        return respond(
            401,
            &json!({ "error": { "code": 401, "message": "Invalid Credentials" } }),
        );
    }
    if state.controls.refuse_permission {
        return respond(
            403,
            &json!({
                "error": {
                    "code": 403,
                    "message": "Insufficient Permission",
                    "status": "PERMISSION_DENIED",
                }
            }),
        );
    }
    let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let Some(path) = url.path().strip_prefix("/gmail/v1/users/me/") else {
        return not_found();
    };
    let segments: Vec<&str> = path.split('/').collect();
    match segments.as_slice() {
        ["labels"] => respond(
            200,
            &json!({
                "labels": LABELS
                    .iter()
                    .map(|(id, name, kind)| json!({ "id": id, "name": name, "type": kind }))
                    .collect::<Vec<_>>(),
            }),
        ),
        ["messages"] => match listing(state, &query) {
            Ok(body) => respond(200, &body),
            Err(response) => response,
        },
        ["messages", id] => message(state, id, &query),
        ["messages", id, "attachments", part] => attachment(state, id, part),
        ["threads", id] => conversation(state, id),
        _ => not_found(),
    }
}

fn listing(state: &mut State, query: &[(String, String)]) -> Result<Value, HttpResponse> {
    let words = value(query, "q").unwrap_or_default().to_string();
    if !words.is_empty() {
        state.queries.push(words.clone());
    }
    let label = value(query, "labelIds");
    let limit = value(query, "maxResults")
        .and_then(|limit| limit.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 100);
    let start = match value(query, "pageToken") {
        Some(token) => token.parse::<usize>().map_err(|_| {
            respond(
                400,
                &json!({ "error": { "code": 400, "message": "Invalid page token" } }),
            )
        })?,
        None => 0,
    };
    let include_spam_trash = value(query, "includeSpamTrash") == Some("true");
    let mut matched: Vec<&Seeded> = state
        .messages
        .iter()
        .filter(|message| label.is_none_or(|label| message.labels.iter().any(|held| held == label)))
        .filter(|message| {
            include_spam_trash
                || !message
                    .labels
                    .iter()
                    .any(|held| held == "SPAM" || held == "TRASH")
        })
        .filter(|message| matches(&words, message))
        .collect();
    matched.sort_by_key(|message| std::cmp::Reverse(message.date));
    let page: Vec<Value> = matched
        .iter()
        .skip(start)
        .take(limit)
        .map(|message| json!({ "id": message.id, "threadId": message.thread }))
        .collect();
    let next = start + page.len();
    let mut body = json!({ "messages": page, "resultSizeEstimate": matched.len() });
    if next < matched.len() {
        body["nextPageToken"] = json!(next.to_string());
    }
    Ok(body)
}

fn message(state: &State, id: &str, query: &[(String, String)]) -> HttpResponse {
    if state.controls.fail_messages {
        return respond(
            503,
            &json!({ "error": { "code": 503, "message": "Backend unavailable" } }),
        );
    }
    if state.controls.vanish.as_deref() == Some(id) {
        return not_found();
    }
    let Some(message) = state.messages.iter().find(|message| message.id == id) else {
        return not_found();
    };
    if value(query, "format") != Some("metadata") {
        return respond(200, &message.render(None));
    }
    if state.controls.omit_payload {
        return respond(200, &message.without_payload());
    }
    let headers: Vec<String> = query
        .iter()
        .filter(|(name, _)| name == "metadataHeaders")
        .map(|(_, header)| header.clone())
        .collect();
    respond(200, &message.render(Some(&headers)))
}

fn attachment(state: &State, id: &str, attachment: &str) -> HttpResponse {
    let part = state
        .messages
        .iter()
        .find(|message| message.id == id)
        .and_then(|message| {
            message
                .parts
                .iter()
                .find(|part| part.attachment.as_deref() == Some(attachment))
        });
    let Some(part) = part else {
        return not_found();
    };
    respond(
        200,
        &json!({ "data": URL_SAFE_NO_PAD.encode(&part.bytes), "size": part.bytes.len() }),
    )
}

fn conversation(state: &State, id: &str) -> HttpResponse {
    let messages: Vec<Value> = state
        .messages
        .iter()
        .filter(|message| message.thread == id)
        .map(|message| {
            let mut rendered = message.render(None);
            if state.controls.corrupt.as_deref() == Some(message.id.as_str()) {
                rendered["payload"] = json!({
                    "mimeType": "text/plain",
                    "headers": rendered["payload"]["headers"].clone(),
                    "body": { "data": "not base64 at all", "size": 16 },
                });
            }
            rendered
        })
        .collect();
    if messages.is_empty() {
        return not_found();
    }
    respond(200, &json!({ "id": id, "messages": messages }))
}

/// Whether one message answers the provider's own search expression. A quoted word is literal; the
/// only operator the fake understands is a label the message must not carry.
fn matches(words: &str, message: &Seeded) -> bool {
    let searchable = message.searchable();
    for word in words.split_whitespace() {
        if let Some(label) = word.strip_prefix("-in:") {
            if message
                .labels
                .iter()
                .any(|held| held.eq_ignore_ascii_case(label))
            {
                return false;
            }
            continue;
        }
        let word = word.trim_matches('"');
        if !word.is_empty() && !contains(&searchable, word) {
            return false;
        }
    }
    true
}

fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn value<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The permissions the grant carries: the provider whose token endpoint was called issues its own.
fn scopes(url: &str) -> &'static str {
    if url.starts_with(GOOGLE_OAUTH) {
        GOOGLE_SCOPES
    } else {
        OTHER_SCOPES
    }
}

fn challenge(verifier: &str) -> String {
    use sha2::{Digest as _, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn identity(email: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
    let payload = URL_SAFE_NO_PAD.encode(json!({ "email": email }).to_string().as_bytes());
    format!("{header}.{payload}.signature")
}

fn respond(status: u16, body: &Value) -> HttpResponse {
    HttpResponse::new(status, body.to_string().into_bytes())
}

fn not_found() -> HttpResponse {
    respond(
        404,
        &json!({ "error": { "code": 404, "message": "Requested entity was not found." } }),
    )
}
