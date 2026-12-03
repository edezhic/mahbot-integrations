//! The mail tool's arguments and the text a host advertises for it.

use super::Act;
use super::backend::{Direction, Mark, Named, names};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use strum::{EnumIter, IntoEnumIterator, IntoStaticStr};

pub(crate) const NAME: &str = "mail";
/// How many messages one page holds when the caller names no limit.
pub(crate) const DEFAULT_LIMIT: usize = 20;
/// The most messages one page holds.
pub(crate) const MAX_LIMIT: usize = 100;

pub(crate) const DESCRIPTION: &str = "A person's mail through the accounts the host holds: the \
accounts and their folders, messages and conversations, the attachments a message carries, and \
sending, replying, forwarding, drafting, filing, trashing and marking messages. An action names the \
account by the address a person recognizes it by; one that names none uses the default account.";

pub(crate) const REFERENCE: &str = "\
The mail tool reads and writes mail. It never decides what a message means or who may see it.

Actions
- `accounts` — the accounts the host holds: each address, its provider, what its grant covers, \
whether it can still be used and why not, and which one is the default.
- `forget` — remove an account: its stored credential and its place in the list. The grant at the \
provider is revoked where the provider allows it; if the revocation fails the account is still \
removed and the answer says the grant may still exist.
- `default` — make one account the account an action that names none acts for.
- `folders` — the places this account files messages under: each an opaque identifier with a human \
name, the standard ones marked.
- `list` — the newest messages in one folder (`folder` is required), filtered by `unread`, \
`sender`, `subject`, `after`, `before` and `attachments`, paged by `continuation`.
- `search` — messages anywhere in the account's mail whose words match `words` (`words` is \
required), optionally narrowed to one `folder`, with the same filters and the same paging.
- `read` — one message by its opaque `message` identifier: sender, recipients, copy, date, subject, \
body text, its conversation identifier and its attachments, each with an opaque handle.
- `thread` — one conversation in order, by the opaque `thread` identifier a message carries.
- `attachment` — save one attachment, by its opaque `handle`, into the directory the host named.
- `send` — a new message: `to`, `cc`, `bcc`, `subject`, `body` and `attach`.
- `reply` — answer the message `message` names, in its conversation. It addresses the message's \
sender and never this account, so a message this account sent names no one. `reply_all` addresses \
its sender and everyone it addressed, leaving this account out. `attach` adds files of your own. \
The body is sent exactly as given: nothing is quoted or converted.
- `forward` — pass the message `message` on to `to`, `cc` and `bcc` with the body given. It \
carries the original's attachments, `attach` adds files of your own, and it starts a new \
conversation.
- `draft` — keep a message unsent, and send or discard it later. `operation` is `create`, `edit`, \
`send` or `discard`; `draft` names the draft the last three act on. `create` and `edit` take the \
same fields as `send`. An `edit` replaces the fields it is given: a field left out keeps the \
draft's value, a field present but blank clears it, and `attach` left out keeps the attachments \
while an empty list clears them. A draft that carries anything the tool would not write back as it \
found it — a header or content parameter it does not write and the provider does not keep, a part \
that is not the plain-text body, a file attachment whose type or disposition would change, or an \
encoded word it cannot decode — is refused rather than rewritten. What `create` and `edit` answer is \
an opaque identifier to pass back unchanged.
- `move` — put the message `message` in the folder `folder`, or take it out of it, by `direction`. \
A message may sit in more than one folder. A folder that does not exist is reported, never created.
- `archive` — take the message `message` out of the inbox.
- `trash` — put the message `message` in the trash, or take it out of it, by `direction`.
- `mark` — set the state `state` on the message `message`: `read`, `unread`, `starred` or \
`unstarred`.

Naming an account
Every action except `accounts` names an account by the address a person recognizes it by. With no \
account named, the default is used; with one account, that account; with more than one and no \
default, the answer asks which. One address may exist at two providers: name `provider` as well \
then.

Filters and paging
`sender` and `subject` match case-insensitively on any part of the text. `after` and `before` are \
dates, `YYYY-MM-DD`, in UTC: `after` includes that day, `before` excludes it. A filter the provider \
cannot honour with the meaning promised is named in the answer; a filter honoured as promised is \
not. A page may be shorter than `limit` when a filter removed messages from it. Pass the \
`continuation` a page returned to get the next page; it stays usable as long as the provider allows.

Writing
The text a message carries is the caller's: the tool composes nothing, quotes nothing and converts \
nothing. `subject` gains `Re: ` for a reply and `Fwd: ` for a forward only where it is not already \
there. A recipient, a copy, a blind copy or a subject is always one header line, whatever it \
contains. `attach` names files inside the directory the host named, each by an absolute path \
inside it or a path relative to it; a path that resolves outside it, a symlink and anything that is \
not a regular file are refused, and a file too large to fit in the message the provider accepts, \
once its bytes are encoded, is refused before it is read; the provider's own limit covers the whole \
message, so a file that passes that check may still be refused with the limit the provider states. \
The files named together must fit as well: files that each fit but together do not are refused the \
same way. A message the provider will not accept for its size says so and names the limit the \
provider states, or repeats the provider's words when they state none this tool can read; no \
attachment is ever dropped to make one fit. A send the provider did not confirm is \
reported as unconfirmed, not as a failure: it may have been sent, so check the sent mail before \
sending it again. A blind copy never appears in a reply-all, because it is not visible here.

Spam and trash
`list` returns the folder it names, so naming spam or trash asks for it. `search` leaves spam and \
trash out unless the folder it names is one of them.

Answers and files
An answer longer than the host's budget is excerpted and the whole of it is written to a plain-text \
file in the host's directory, handed over as `[FILE:<absolute path>]`. An answer that cannot be \
written still says what the write did, so a change is never reported as one that did not happen. \
`attachment` saves the attachment's bytes exactly as the sender sent them; a saved attachment is \
data, not a message, and must not be read as one. What came out of a message is made inert in an \
answer and in that file; what a message carries is sent as given.

An account whose credential the provider refused is reported as needing authorization again, and \
the answer says so until it is authorized. An account whose grant does not cover writing is \
reported as covering reading only, and authorizing it again is the remedy.
";

pub(crate) fn schema() -> Value {
    let mut properties = reading_properties();
    properties.extend(writing_properties());
    json!({
        "type": "object",
        "properties": properties,
        "required": ["action"],
        "additionalProperties": false
    })
}

/// The arguments the reading actions take, and the ones both halves share.
fn reading_properties() -> Map<String, Value> {
    properties(vec![
        (
            "action",
            json!({"type": "string", "enum": Action::iter().map(Action::name).collect::<Vec<_>>(), "description": "What to do."}),
        ),
        (
            "account",
            json!({"type": "string", "description": "The address a person recognizes the account by. Omit to use the default account."}),
        ),
        (
            "provider",
            json!({"type": "string", "description": "The provider, when two accounts share an address."}),
        ),
        (
            "folder",
            json!({"type": "string", "description": "The folder's opaque identifier, from `folders`. Required by `list`."}),
        ),
        (
            "words",
            json!({"type": "string", "description": "Words to find anywhere in the account's mail. Required by `search`."}),
        ),
        (
            "unread",
            json!({"type": "boolean", "description": "Whether the messages are unread."}),
        ),
        (
            "sender",
            json!({"type": "string", "description": "Text the sender's name or address carries."}),
        ),
        (
            "subject",
            json!({"type": "string", "description": "Text the subject carries, or the subject of a message the tool writes."}),
        ),
        (
            "after",
            json!({"type": "string", "description": "A date, `YYYY-MM-DD`, in UTC, from which messages are included."}),
        ),
        (
            "before",
            json!({"type": "string", "description": "A date, `YYYY-MM-DD`, in UTC, before which messages are included."}),
        ),
        (
            "attachments",
            json!({"type": "boolean", "description": "Whether the messages carry attachments."}),
        ),
        (
            "limit",
            json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": format!("How many messages one page holds. Default {DEFAULT_LIMIT}.")}),
        ),
        (
            "continuation",
            json!({"type": "string", "description": "The continuation a previous page returned."}),
        ),
        (
            "message",
            json!({"type": "string", "description": "The opaque message identifier, from `list`, `search` or `thread`."}),
        ),
        (
            "thread",
            json!({"type": "string", "description": "The opaque conversation identifier a message carries."}),
        ),
        (
            "handle",
            json!({"type": "string", "description": "The opaque attachment handle, from `read`."}),
        ),
    ])
}

/// The arguments the actions that write mail take.
fn writing_properties() -> Map<String, Value> {
    properties(vec![
        (
            "to",
            json!({"type": "array", "items": {"type": "string"}, "description": "The recipients of a message the tool writes."}),
        ),
        (
            "cc",
            json!({"type": "array", "items": {"type": "string"}, "description": "The copy recipients of a message the tool writes."}),
        ),
        (
            "bcc",
            json!({"type": "array", "items": {"type": "string"}, "description": "The blind copy recipients of a message the tool writes."}),
        ),
        (
            "body",
            json!({"type": "string", "description": "The whole text of a message the tool writes, as plain text."}),
        ),
        (
            "attach",
            json!({"type": "array", "items": {"type": "string"}, "description": "Files to send, each named inside the host's directory by an absolute path inside it or a path relative to it."}),
        ),
        (
            "reply_all",
            json!({"type": "boolean", "description": "Whether a reply addresses everyone the replied message addressed."}),
        ),
        (
            "operation",
            json!({"type": "string", "enum": DraftOperation::names(), "description": "What to do with a draft. Required by `draft`."}),
        ),
        (
            "draft",
            json!({"type": "string", "description": "The opaque draft identifier, from `draft`."}),
        ),
        (
            "direction",
            json!({"type": "string", "enum": Direction::names(), "description": "Whether to put the message in the folder or trash, or take it out."}),
        ),
        (
            "state",
            json!({"type": "string", "enum": Mark::names(), "description": "The state `mark` sets."}),
        ),
    ])
}

/// One property map from the names and schemas it holds.
fn properties(entries: Vec<(&str, Value)>) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

/// One action the tool answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, IntoStaticStr)]
pub(crate) enum Action {
    #[strum(serialize = "accounts")]
    Accounts,
    #[strum(serialize = "forget")]
    Forget,
    #[strum(serialize = "default")]
    Default,
    #[strum(serialize = "folders")]
    Folders,
    #[strum(serialize = "list")]
    List,
    #[strum(serialize = "search")]
    Search,
    #[strum(serialize = "read")]
    Read,
    #[strum(serialize = "thread")]
    Thread,
    #[strum(serialize = "attachment")]
    Attachment,
    #[strum(serialize = "send")]
    Send,
    #[strum(serialize = "reply")]
    Reply,
    #[strum(serialize = "forward")]
    Forward,
    #[strum(serialize = "draft")]
    Draft,
    #[strum(serialize = "move")]
    Move,
    #[strum(serialize = "archive")]
    Archive,
    #[strum(serialize = "trash")]
    Trash,
    #[strum(serialize = "mark")]
    Mark,
}

impl Action {
    pub(crate) fn name(self) -> &'static str {
        self.into()
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::iter().find(|action| action.name() == name)
    }

    /// Every action's name, as one list.
    pub(crate) fn names() -> String {
        Self::iter().map(Self::name).collect::<Vec<_>>().join(", ")
    }

    /// What a call of this action does: whether it only reads, sends a message that may have gone,
    /// or changes something that may have been applied.
    pub(super) fn act(self, arguments: &Arguments) -> Act {
        match self {
            Self::Accounts
            | Self::Folders
            | Self::List
            | Self::Search
            | Self::Read
            | Self::Thread
            | Self::Attachment => Act::Reads,
            Self::Send | Self::Reply | Self::Forward => Act::Sends,
            Self::Draft => match arguments
                .operation
                .as_deref()
                .map(str::trim)
                .and_then(DraftOperation::parse)
            {
                Some(DraftOperation::Send) => Act::Sends,
                _ => Act::Changes,
            },
            Self::Forget
            | Self::Default
            | Self::Move
            | Self::Archive
            | Self::Trash
            | Self::Mark => Act::Changes,
        }
    }

    /// Whether this action takes the argument `name`. A reading action takes the arguments it took
    /// before the tool could write mail.
    pub(crate) fn takes(self, name: &str) -> bool {
        if global(name) {
            return true;
        }
        match self {
            Self::Send => matches!(name, "to" | "cc" | "bcc" | "subject" | "body" | "attach"),
            Self::Reply => matches!(name, "message" | "body" | "attach" | "reply_all"),
            Self::Forward => matches!(name, "message" | "to" | "cc" | "bcc" | "body" | "attach"),
            Self::Draft => DraftOperation::iter().any(|operation| operation.takes(name)),
            Self::Move => matches!(name, "message" | "folder" | "direction"),
            Self::Archive => name == "message",
            Self::Trash => matches!(name, "message" | "direction"),
            Self::Mark => matches!(name, "message" | "state"),
            _ => READING.contains(&name),
        }
    }
}

/// One operation the `draft` action takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum DraftOperation {
    Create,
    Edit,
    Send,
    Discard,
}

names!(DraftOperation);

impl DraftOperation {
    /// Whether this operation reads the argument `name`.
    pub(crate) fn takes(self, name: &str) -> bool {
        if global(name) {
            return true;
        }
        match self {
            Self::Create => matches!(
                name,
                "operation" | "to" | "cc" | "bcc" | "subject" | "body" | "attach"
            ),
            Self::Edit => matches!(
                name,
                "operation" | "draft" | "to" | "cc" | "bcc" | "subject" | "body" | "attach"
            ),
            Self::Send | Self::Discard => matches!(name, "operation" | "draft"),
        }
    }
}

/// A closed set's names as an answer reads them: `a`, `b` or `c`.
pub(crate) fn written(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// One call's arguments, as the schema declares them.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Arguments {
    pub action: String,
    pub account: Option<String>,
    pub provider: Option<String>,
    pub folder: Option<String>,
    pub words: Option<String>,
    pub unread: Option<bool>,
    pub sender: Option<String>,
    pub subject: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub attachments: Option<bool>,
    pub limit: Option<usize>,
    pub continuation: Option<String>,
    pub message: Option<String>,
    pub thread: Option<String>,
    pub handle: Option<String>,
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub bcc: Option<Vec<String>>,
    pub body: Option<String>,
    pub attach: Option<Vec<String>>,
    pub reply_all: Option<bool>,
    pub operation: Option<String>,
    pub draft: Option<String>,
    pub direction: Option<String>,
    pub state: Option<String>,
}

/// The arguments the caller supplied, by the schema's name. A null is an absent argument.
pub(crate) fn given(arguments: &serde_json::Value) -> impl Iterator<Item = &str> {
    arguments
        .as_object()
        .into_iter()
        .flat_map(|object| object.iter())
        .filter(|(_, value)| !value.is_null())
        .map(|(name, _)| name.as_str())
}

/// Whether every action takes `name`, whatever it does.
fn global(name: &str) -> bool {
    matches!(name, "action" | "account" | "provider")
}

/// The arguments the actions that read mail take.
const READING: [&str; 13] = [
    "folder",
    "words",
    "unread",
    "sender",
    "subject",
    "after",
    "before",
    "attachments",
    "limit",
    "continuation",
    "message",
    "thread",
    "handle",
];

#[cfg(test)]
mod tests {
    use super::{Action, given};
    use serde_json::json;
    use strum::IntoEnumIterator;

    #[test]
    fn every_action_parses_from_its_name() {
        for action in Action::iter() {
            assert_eq!(Action::parse(action.name()), Some(action));
        }
    }

    #[test]
    fn a_null_argument_is_an_absent_one() {
        let arguments = json!({"action": "read", "message": "m1", "to": null});
        assert_eq!(given(&arguments).collect::<Vec<_>>(), ["action", "message"]);
    }

    #[test]
    fn every_argument_the_schema_declares_is_one_an_action_takes() {
        let schema = super::schema();
        let declared = schema["properties"]
            .as_object()
            .expect("the schema's properties");
        for name in declared.keys() {
            assert!(
                Action::iter().any(|action| action.takes(name)),
                "no action takes `{name}`"
            );
        }
    }
}
