# mahbot-integrations

Channels and services for MahBot, as a package the product depends on by an exact pinned version.

MahBot's product repository (`mahbot`) keeps orchestration, storage, the board, the UI and the
agent pipeline. This repository holds what talks to the outside world:

- **The channel interface** — the copyable module the product hands to every channel: the intake
  ledger, the local relay, staging, outbound HTTP, channel settings and the marker grammar. It
  arrives here copied as-is from the product's stage-1 work and becomes this package's own
  contract.
- **Channels** — starting with Telegram, copied here whole together with its tests.
- **Services** — one interface per external service, and the services themselves: mail and
  calendars first, one tool per service granted as a whole, credentials per account. A check on a
  schedule is not this package's: scheduling stays the product's, which fires a tool when a check
  is due rather than running a script outside itself.

## Boundary

This package owns keys, addresses, wire formats, tokens, queues and bytes. It does not own
people, accounts, authorship, the board, tickets, the UI or policy: the product implements the
storage and state interfaces this package declares and hands them to a channel or service when it
is created. Nothing here decides what a message means or who may see it.

## Services

A **service** is one external service this package speaks to — mail today — that a host grants as a
whole and wraps as one tool. It is not the product's background unit, not a channel's sender and
not a model provider: it does no work on its own, nothing polls, and nothing wakes on a timer. It
acts when its tool is called, and the only thing that can make it wait is an authorization the host
started and finished.

An **account** is a mail account: an address a person recognizes, the provider it belongs to, and
the credential that lets the service act for it. It is not a person, not a product user and not a
channel sender. Accounts belong to the host, which holds them in the storage it hands over and is
the custodian of the tokens; nothing here decides who may see what.

A provider registration is the application a person created, never the provider's endpoints or
permissions: those belong to this package's profile for that provider.

## Wire format

The host acts on a fixed set of forms in the text it is handed. They are wire format, not shared
code, and this is the one list both halves keep to:

- `[IMAGE:…]`, `[AUDIO:…]`, `[VIDEO:…]`, `[FILE:…]` — a produced file, in any casing.
- `![alt](url)` — a markdown picture.
- `mahbot-file:<target>` — a file the desktop reveals.
- `[Saved image: …]`, `[Saved video: …]`, `[Saved audio: …]`, and
  `[Audio transcription of …]:` / `[Video transcription of …]:` — persisted legacy forms.
- `[Output saved to …]` and `[view with: read …]` — the shell's hand-over lines.

A service makes text that came out of a message inert before it reaches an answer or the spill file
it writes: the brackets become parentheses, the file URI loses its prefix, any character that
reorders or disguises text — a bidi override or mark, a line or paragraph separator — becomes `_`,
and so does any other control character except the line breaks a body keeps. So nothing in a
subject, a body, a sender's name or an attachment name arrives as something the host would act on or
reads as other text. Only a marker the package itself emits is a marker.

## Files

Files a service produces — a saved attachment, or the whole of an answer too long for the budget —
land in the directory the host names, which is absolute and inside the workspace the work is being
done for, as other produced files already do. The service names them and hands them over; it
deletes nothing it has handed over, and retention is the host's. A relative directory and a
directory that is a symlink are both refused.

That directory is also where a file a service sends comes from: the caller names it inside the
directory, by an absolute path inside it or by a path relative to it, and nothing outside it is
read. A path that resolves outside, a symlink in any part of it, and anything that is not a regular
file are refused, and a file too large to fit in the message the provider accepts, once its bytes
are encoded, is refused before it is read; the provider's own limit covers the whole message, so a
file that passes that check may still be refused with the limit the provider states. The files named
together must fit as well: files that each fit but together do not are refused the same way.

A saved attachment is the sender's bytes exactly, because a faithful copy is the point. It is data,
not a message: the host must not read it as one. The service defuses what it renders, never what it
saves or sends.

## Writing

The mail tool writes as well as reads, under one grant covering both: `send`, `reply`, `forward` and
`draft`, and `move`, `archive`, `trash` and `mark`. The body is the caller's own text; nothing is
quoted, converted or composed for it. A reply joins the conversation it answers and gains `Re:`, a
forward starts its own and gains `Fwd:`, and neither prefix is added twice. A reply never addresses
the account itself, so a message the account sent names no one to answer; a reply-all addresses the
message's sender and recipients and leaves the account out, and a blind copy never reappears. A
forward carries the original's attachments.

A draft is kept, edited, and sent or discarded later. An edit replaces the fields it is given, keeps
the rest, keeps its attachments unless `attach` is given, and refuses rather than rewrites a draft
that carries anything the tool would not write back as it found it — a header or content parameter
it does not write and the provider does not keep, a part that is not the plain-text body, a file
attachment whose type or disposition would change, or an encoded word it cannot decode. `move` is
folder membership in or out, `archive` takes a message out of the inbox, `trash` names its direction,
and `mark` sets read, unread, starred or unstarred.

A write the provider accepted but did not confirm is reported as unconfirmed, never as a failure,
and is not retried. An answer that cannot be written still says what happened, within the host's
budget, so a change is never reported as one that did not happen.

## A Google client

A self-hosting person supplies their own OAuth client; this package ships no client secret of its
own. The client must accept a redirect on a random loopback port, which is where the authorization
listener binds, and its consent screen must carry the Gmail scope for reading and writing,
`https://www.googleapis.com/auth/gmail.modify`, or the authorization fails at the consent screen.
One consent covers the whole mail tool: an account authorized before that scope was added holds a
reading-only grant, and authorizing it again once widens it. While the client is unpublished,
Google expires refresh tokens within days, and the account is then reported as needing
authorization again.

## Stages

- **Stage 1** (product, done): the interfaces were separated inside the product.
- **Stage 2** (here): this package holds both interfaces, the Telegram channel moves in, and the
  first services appear.
- **Stage 3**: a published version of this package, which the product pins exactly.

## Provenance

The channel interface is a snapshot of the product's `src/channels/contract.rs` and its `contract/`
submodules at product commit `a57d1175ff6ea912ce594a4352973f2023ed201c` (version 0.11.3). Until
stage 3 the product's copy is the authoritative one and this package's copy is a snapshot of it: a
change made here that the product does not have is one to carry back into the product, not a
divergence to keep.
The snapshot differs from the product's copy in exactly two ways: `ChannelServices::builder` and
`ChannelServicesBuilder` are added so the service bundle can be built from outside the crate, and
the documentation describes this package, with links to private items replaced by the values or
descriptions they stood for.

The Telegram channel is a fork of the product's `src/channels/telegram/` at the same commit, not a
byte-for-byte snapshot: it deliberately differs where the package boundary requires it. `serve` is
absent — booting and preparing the local Bot API server, and registering and retiring a listener,
are the host's — the host-facing entry points are public, and the tests run against doubles this
package owns.

The behaviour this fork deliberately changes, one line per behaviour:

- `build` names which of the two conditions stopped a listener (no stored token, or a local relay
  with no endpoint), where the product's copy names one.
- The warning an update leaves when nothing readable was found names the channel, where the
  product's copy names the product.
- The shutdown lines report what happened to the channel, where the product's copy reports a
  global shutdown or a token hot-reload.
- The polling-conflict warning names no particular process, where the product's copy names
  `mahbot`.
- Every transport error a host is handed has its token-bearing URL stripped, where the product's
  copy strips it only on the token check.
- Every retry pause in the listener ends when it is stopped, where the product's copy sleeps it
  out.
- `log_out` reports the HTTP status alongside the reason it could not classify, where the
  product's copy reports the reason alone.

Until stage 3 the product's copy stays authoritative for behaviour and the product keeps its own
copy. A behaviour change made here that the product does not have is a divergence to reconcile
before stage 3; a behaviour change made in the product after the snapshot is one to re-sync here.

The services half is not a snapshot: it is new work in this package and has no counterpart in the
product.

## Host surface

A host reaches the Telegram channel at `channels::telegram`; the module documents the entry points
it may call, and nothing else is exported. It reaches the mail service at `services::mail`, and the
ports it supplies and the values it reads back are in `services::contract`.

## Ground rules

- Rust, edition 2024, `rust-version` 1.99.1: the minimum compiler version this package requires.
- No new public symbol exists only to make a test possible; a test asserts no more than it shows.
- A comment says what a thing does and what its caller must know. It does not narrate internal
  transitions, who calls whom, or why a type is shaped as it is.
- The product's exact pin is the only compatibility promise: no deprecation shims.
