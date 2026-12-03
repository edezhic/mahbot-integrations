//! The actions that write mail: sending, answering, forwarding, drafts, filing and marking.
//!
//! The text of a message is the caller's: the tool sets the recipients a reply answers, the subject
//! a reply or a forward carries, and the conversation a reply joins. Everything a caller must hold
//! on to — a message identifier, a folder identifier, a draft identifier — is passed back
//! unchanged.

use super::actions::{Arguments, DraftOperation, given, written};
use super::backend::{
    AccountContext, BackendError, MailBackend, Message, Named, Outgoing, OutgoingAttachment,
};
use super::{Act, MailService, defuse_line, issued, mime, named, render};
use crate::services::files;
use std::collections::HashSet;
use std::path::Path;

impl MailService {
    pub(super) async fn send(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let answer = self
            .dispatch(arguments, act, |backend, address, access| async move {
                let context = AccountContext::new(&address, &access);
                let mut message = described(arguments, None)?;
                require_to(&message)?;
                message.attachments =
                    attached(arguments, &self.output, backend.as_ref(), None).await?;
                let names = names(&message);
                let sent = backend.send(&context, &message).await?;
                Ok((sent, names))
            })
            .await?;
        Ok(answer.rendered(|(sent, names)| render::sent("The message was sent", &sent, &names)))
    }

    pub(super) async fn reply(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(original) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to reply to.".to_string());
        };
        let all = arguments.reply_all.unwrap_or(false);
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let original = original.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    let source = backend.read(&context, &original).await?;
                    let mut message = described(arguments, None)?;
                    message.thread = (!source.thread.is_empty()).then(|| source.thread.clone());
                    if all {
                        (message.to, message.cc) = reply_recipients(&source, &address);
                    } else {
                        let mine = mime::addr_spec(&address);
                        message.to = vec![source.from.clone()];
                        message.to.retain(|from| {
                            !from.trim().is_empty() && mime::addr_spec(from) != mine
                        });
                        if let Some(problem) =
                            message.to.first().and_then(|from| address_problem(from))
                        {
                            return Err(BackendError::Failed(problem));
                        }
                    }
                    if message.to.is_empty() && message.cc.is_empty() {
                        return Err(BackendError::Failed(
                            "The message names no one to reply to.".to_string(),
                        ));
                    }
                    message.subject = prefixed(&source.subject, "Re:");
                    message.attachments =
                        attached(arguments, &self.output, backend.as_ref(), None).await?;
                    let names = names(&message);
                    let sent = backend.send(&context, &message).await?;
                    Ok((sent, names))
                }
            })
            .await?;
        Ok(answer.rendered(|(sent, names)| render::sent("The message was sent", &sent, &names)))
    }

    pub(super) async fn forward(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(original) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to forward.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let original = original.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    let source = backend.read(&context, &original).await?;
                    let mut message = described(arguments, None)?;
                    require_to(&message)?;
                    message.attachments =
                        attached(arguments, &self.output, backend.as_ref(), None).await?;
                    for attachment in &source.attachments {
                        let fetched = backend.attachment(&context, &attachment.handle).await?;
                        message.attachments.push(OutgoingAttachment {
                            name: fetched.name,
                            bytes: fetched.bytes,
                        });
                    }
                    message.subject = prefixed(&source.subject, "Fwd:");
                    let names = names(&message);
                    let sent = backend.send(&context, &message).await?;
                    Ok((sent, names))
                }
            })
            .await?;
        Ok(answer.rendered(|(sent, names)| render::sent("The message was sent", &sent, &names)))
    }

    pub(super) async fn draft(
        &self,
        arguments: &Arguments,
        supplied: &serde_json::Value,
        act: Act,
    ) -> anyhow::Result<String> {
        let operation =
            match chosen::<DraftOperation>(arguments.operation.as_ref(), "draft operation") {
                Ok(operation) => operation,
                Err(answer) => return Ok(answer),
            };
        if let Some(stray) = given(supplied).find(|name| !operation.takes(name)) {
            return Ok(format!(
                "The `draft` operation `{}` does not take `{stray}`.",
                operation.name()
            ));
        }
        match operation {
            DraftOperation::Create => self.draft_create(arguments, act).await,
            DraftOperation::Edit => self.draft_edit(arguments, act).await,
            DraftOperation::Send => self.draft_send(arguments, act).await,
            DraftOperation::Discard => self.draft_discard(arguments, act).await,
        }
    }

    pub(super) async fn draft_create(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<String> {
        let answer = self
            .dispatch(arguments, act, |backend, address, access| async move {
                let context = AccountContext::new(&address, &access);
                let mut message = described(arguments, None)?;
                message.attachments =
                    attached(arguments, &self.output, backend.as_ref(), None).await?;
                let names = names(&message);
                let draft = backend.save_draft(&context, None, &message).await?;
                Ok((draft, names))
            })
            .await?;
        Ok(answer.rendered(|(draft, names)| render::draft_saved(&draft, &names)))
    }

    pub(super) async fn draft_edit(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<String> {
        let Some(draft) = issued(arguments.draft.as_ref()) else {
            return Ok("Name the draft to edit.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let draft = draft.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    let held = backend.draft(&context, &draft).await?;
                    let mut message = described(arguments, Some(&held))?;
                    message.attachments =
                        attached(arguments, &self.output, backend.as_ref(), Some(&held)).await?;
                    let names = names(&message);
                    let saved = backend.save_draft(&context, Some(&draft), &message).await?;
                    Ok((saved, names))
                }
            })
            .await?;
        Ok(answer.rendered(|(draft, names)| render::draft_updated(&draft, &names)))
    }

    pub(super) async fn draft_send(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<String> {
        let Some(draft) = issued(arguments.draft.as_ref()) else {
            return Ok("Name the draft to send.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let draft = draft.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    let sent = backend.send_draft(&context, &draft).await?;
                    Ok((sent, Vec::new()))
                }
            })
            .await?;
        Ok(answer.rendered(|(sent, names)| render::sent("The draft was sent", &sent, &names)))
    }

    pub(super) async fn draft_discard(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<String> {
        let Some(draft) = issued(arguments.draft.as_ref()) else {
            return Ok("Name the draft to discard.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let draft = draft.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.discard_draft(&context, &draft).await?;
                    Ok(draft)
                }
            })
            .await?;
        Ok(answer.rendered(|draft| render::draft_discarded(&draft)))
    }

    pub(super) async fn move_message(
        &self,
        arguments: &Arguments,
        act: Act,
    ) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to move.".to_string());
        };
        let Some(folder) = issued(arguments.folder.as_ref()) else {
            return Ok(
                "Name the folder to move the message into or out of; `folders` lists them."
                    .to_string(),
            );
        };
        let direction = match chosen(arguments.direction.as_ref(), "direction") {
            Ok(direction) => direction,
            Err(answer) => return Ok(answer),
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let message = message.clone();
                let folder = folder.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.file(&context, &message, &folder, direction).await
                }
            })
            .await?;
        Ok(answer.rendered(|()| render::filed(&folder, direction)))
    }

    pub(super) async fn archive(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to archive.".to_string());
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let message = message.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.archive(&context, &message).await
                }
            })
            .await?;
        Ok(answer.rendered(|()| render::archived()))
    }

    pub(super) async fn trash(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to trash.".to_string());
        };
        let direction = match chosen(arguments.direction.as_ref(), "direction") {
            Ok(direction) => direction,
            Err(answer) => return Ok(answer),
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let message = message.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.trash(&context, &message, direction).await
                }
            })
            .await?;
        Ok(answer.rendered(|()| render::trashed(direction)))
    }

    pub(super) async fn mark(&self, arguments: &Arguments, act: Act) -> anyhow::Result<String> {
        let Some(message) = issued(arguments.message.as_ref()) else {
            return Ok("Name the message to mark.".to_string());
        };
        let state = match chosen(arguments.state.as_ref(), "state") {
            Ok(state) => state,
            Err(answer) => return Ok(answer),
        };
        let answer = self
            .dispatch(arguments, act, |backend, address, access| {
                let message = message.clone();
                async move {
                    let context = AccountContext::new(&address, &access);
                    backend.mark(&context, &message, state).await
                }
            })
            .await?;
        Ok(answer.rendered(|()| render::marked(state)))
    }
}

/// The message the arguments describe, without its files, or the failure that answers the call.
///
/// With `base`, a field the arguments leave out keeps the draft's value and one they set replaces
/// it; the conversation a draft joined is kept.
fn described(arguments: &Arguments, base: Option<&Outgoing>) -> Result<Outgoing, BackendError> {
    let empty: &[String] = &[];
    let to = recipients(arguments.to.as_deref(), base.map_or(empty, |base| &base.to))?;
    let cc = recipients(arguments.cc.as_deref(), base.map_or(empty, |base| &base.cc))?;
    let bcc = recipients(
        arguments.bcc.as_deref(),
        base.map_or(empty, |base| &base.bcc),
    )?;
    let subject = match &arguments.subject {
        None => base.map_or_else(String::new, |base| base.subject.clone()),
        Some(subject) => named(Some(subject)).unwrap_or_default(),
    };
    let body = match &arguments.body {
        None => base.map_or_else(String::new, |base| base.body.clone()),
        Some(body) if body.trim().is_empty() => String::new(),
        Some(body) => body.clone(),
    };
    Ok(Outgoing {
        to,
        cc,
        bcc,
        subject,
        body,
        attachments: Vec::new(),
        thread: base.and_then(|base| base.thread.clone()),
    })
}

/// The files the message carries: the ones the arguments name, or the draft's when they leave
/// `attach` out.
async fn attached(
    arguments: &Arguments,
    output: &Path,
    backend: &dyn MailBackend,
    base: Option<&Outgoing>,
) -> Result<Vec<OutgoingAttachment>, BackendError> {
    match &arguments.attach {
        None => Ok(base.map_or_else(Vec::new, |base| base.attachments.clone())),
        Some(_) => read_attachments(arguments, output, backend.message_limit()).await,
    }
}

/// Refuses a message that names no recipient.
fn require_to(message: &Outgoing) -> Result<(), BackendError> {
    if message.to.is_empty() {
        return Err(BackendError::Failed(
            "Name at least one recipient in `to`.".to_string(),
        ));
    }
    Ok(())
}

/// The files the caller named, each read from the host's directory.
async fn read_attachments(
    arguments: &Arguments,
    output: &Path,
    limit: Option<u64>,
) -> Result<Vec<OutgoingAttachment>, BackendError> {
    let mut attachments = Vec::new();
    let mut total = 0u64;
    for name in arguments.attach.as_deref().unwrap_or_default() {
        if name.trim().is_empty() {
            return Err(BackendError::Failed(
                "An `attach` entry names no file.".to_string(),
            ));
        }
        let (name, bytes) = files::read_inside(output, name, limit, total)
            .await
            .map_err(|error| BackendError::Failed(format!("{error:#}")))?;
        total = total.saturating_add(bytes.len() as u64);
        attachments.push(OutgoingAttachment { name, bytes });
    }
    Ok(attachments)
}

/// One recipient list: what the arguments name, or the draft's, with every entry checked as an
/// address.
fn recipients(value: Option<&[String]>, base: &[String]) -> Result<Vec<String>, BackendError> {
    let list: Vec<String> = match value {
        None => base.to_vec(),
        Some(values) => values
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .collect(),
    };
    if value.is_some() {
        for entry in &list {
            if let Some(answer) = address_problem(entry) {
                return Err(BackendError::Failed(answer));
            }
        }
    }
    Ok(list)
}

/// Why `value` cannot be a recipient, or `None` when it names an address. A value that carries a
/// line break still names an address; the line break never reaches the header as one. A comma in
/// the address itself would split it into two recipients.
fn address_problem(value: &str) -> Option<String> {
    let address = mime::addr_spec(value);
    if address.contains(',') {
        return Some(format!(
            "The recipient {} names more than one address.",
            defuse_line(value)
        ));
    }
    match address.split_once('@') {
        Some((local, domain)) if !local.trim().is_empty() && !domain.trim().is_empty() => None,
        _ => Some(format!(
            "The recipient {} is not an address.",
            defuse_line(value)
        )),
    }
}

/// A reply's recipients: the sender and everyone the message addressed, without this account and
/// without a duplicate. The sender and the message's own recipients are addressed; its copy is
/// copied. An entry that is not an address is left out.
fn reply_recipients(source: &Message, account: &str) -> (Vec<String>, Vec<String>) {
    let mine = mime::addr_spec(account);
    let keeps =
        |address: &String| mime::addr_spec(address) != mine && address_problem(address).is_none();
    let mut seen = HashSet::new();
    let to = std::iter::once(&source.from)
        .chain(source.to.iter())
        .filter(|address| keeps(address) && seen.insert(mime::addr_spec(address)))
        .cloned()
        .collect();
    let cc = source
        .cc
        .iter()
        .filter(|address| keeps(address) && seen.insert(mime::addr_spec(address)))
        .cloned()
        .collect();
    (to, cc)
}

/// `subject` with `prefix` in front, unless it already starts with it.
fn prefixed(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim_start();
    if trimmed
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        subject.to_string()
    } else {
        format!("{prefix} {subject}")
    }
}

/// The files one message carries, as its answer names them.
fn names(message: &Outgoing) -> Vec<String> {
    message
        .attachments
        .iter()
        .map(|attachment| attachment.name.clone())
        .collect()
}

/// The one value of a closed set the argument names, or the answer that refuses it.
fn chosen<T: Named>(value: Option<&String>, noun: &str) -> Result<T, String> {
    let Some(name) = named(value) else {
        return Err(format!("Name the {noun}: {}.", written(&T::names())));
    };
    T::parse(&name).ok_or_else(|| {
        format!(
            "The {noun} {} is not one the tool has: {}.",
            defuse_line(&name),
            written(&T::names())
        )
    })
}
