//! The mail tool's arguments and the text a host advertises for it.

use crate::services::provider::Permission;
use serde::Deserialize;
use strum::{EnumIter, IntoEnumIterator, IntoStaticStr};

pub(crate) const NAME: &str = "mail";
/// How many messages one page holds when the caller names no limit.
pub(crate) const DEFAULT_LIMIT: usize = 20;
/// The most messages one page holds.
pub(crate) const MAX_LIMIT: usize = 100;

pub(crate) const DESCRIPTION: &str = "Read a person's mail through the accounts the host holds: \
the accounts and their folders, messages and conversations, and the attachments a message carries. \
An action names the account by the address a person recognizes it by; one that names none uses the \
default account.";

pub(crate) const REFERENCE: &str = "\
The mail tool reads mail. It never sends, replies, forwards, moves, archives, trashes or marks \
anything, and it never creates or edits drafts.

Actions
- `accounts` — the accounts the host holds: each address, its provider, whether it can still be \
used and why not, and which one is the default.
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

Spam and trash
`list` returns the folder it names, so naming spam or trash asks for it. `search` leaves spam and \
trash out unless the folder it names is one of them.

Answers and files
An answer longer than the host's budget is excerpted and the whole of it is written to a plain-text \
file in the host's directory, handed over as `[FILE:<absolute path>]`. `attachment` saves the \
attachment's bytes exactly as the sender sent them; a saved attachment is data, not a message, and \
must not be read as one.

An account whose credential the provider refused is reported as needing authorization again, and \
the answer says so until it is authorized.
";

pub(crate) fn schema() -> serde_json::Value {
    let actions: Vec<&str> = Action::iter().map(Action::name).collect();
    serde_json::json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": actions,
                "description": "What to do."
            },
            "account": {
                "type": "string",
                "description": "The address a person recognizes the account by. Omit to use the default account."
            },
            "provider": {
                "type": "string",
                "description": "The provider, when two accounts share an address."
            },
            "folder": {
                "type": "string",
                "description": "The folder's opaque identifier, from `folders`. Required by `list`."
            },
            "words": {
                "type": "string",
                "description": "Words to find anywhere in the account's mail. Required by `search`."
            },
            "unread": {
                "type": "boolean",
                "description": "Whether the messages are unread."
            },
            "sender": {
                "type": "string",
                "description": "Text the sender's name or address carries."
            },
            "subject": {
                "type": "string",
                "description": "Text the subject carries."
            },
            "after": {
                "type": "string",
                "description": "A date, `YYYY-MM-DD`, in UTC, from which messages are included."
            },
            "before": {
                "type": "string",
                "description": "A date, `YYYY-MM-DD`, in UTC, before which messages are included."
            },
            "attachments": {
                "type": "boolean",
                "description": "Whether the messages carry attachments."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LIMIT,
                "description": format!("How many messages one page holds. Default {DEFAULT_LIMIT}.")
            },
            "continuation": {
                "type": "string",
                "description": "The continuation a previous page returned."
            },
            "message": {
                "type": "string",
                "description": "The opaque message identifier, from `list`, `search` or `thread`."
            },
            "thread": {
                "type": "string",
                "description": "The opaque conversation identifier a message carries."
            },
            "handle": {
                "type": "string",
                "description": "The opaque attachment handle, from `read`."
            }
        },
        "required": ["action"],
        "additionalProperties": false
    })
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

    /// The permission the account must have granted for this action, when it needs one.
    pub(crate) fn permission(self) -> Option<Permission> {
        match self {
            Self::Accounts | Self::Forget | Self::Default => None,
            Self::Folders
            | Self::List
            | Self::Search
            | Self::Read
            | Self::Thread
            | Self::Attachment => Some(Permission::MailRead),
        }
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
}

#[cfg(test)]
mod tests {
    use super::Action;
    use strum::IntoEnumIterator;

    #[test]
    fn every_action_parses_from_its_name() {
        for action in Action::iter() {
            assert_eq!(Action::parse(action.name()), Some(action));
        }
    }
}
