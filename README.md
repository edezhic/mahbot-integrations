# mahbot-integrations

Channels and services for MahBot, as a package the product depends on by an exact pinned version.

MahBot's product repository (`mahbot`) keeps orchestration, storage, the board, the UI and the
agent pipeline. This repository holds what talks to the outside world:

- **The channel interface** — the copyable module the product hands to every channel: the intake
  ledger, the local relay, staging, outbound HTTP, channel settings and the marker grammar. It
  arrives here copied as-is from the product's stage-1 work and becomes this package's own
  contract.
- **Channels** — starting with Telegram, copied here whole together with its tests.
- **Service interfaces** — one interface per external service, and the services themselves:
  mail and calendars first, one tool per service, credentials per account, checks on a schedule
  by a service of the product rather than a script outside it.

## Boundary

This package owns keys, addresses, wire formats, tokens, queues and bytes. It does not own
people, accounts, authorship, the board, tickets, the UI or policy: the product implements the
storage and state interfaces this package declares and hands them to a channel or service when it
is created. Nothing here decides what a message means or who may see it.

## Stages

- **Stage 1** (product, done): the interfaces were separated inside the product.
- **Stage 2** (here): this package holds both interfaces, the Telegram channel moves in, and the
  first services appear.
- **Stage 3**: a published version of this package, which the product pins exactly.

## Provenance

The channel interface is a snapshot of the product's `src/channels/contract.rs` and its `contract/`
submodules at product commit `a57d1175ff6ea912ce594a4352973f2023ed201c` (version 0.11.3). Until
stage 3 the product's copy is the authoritative one and this package's copy is a snapshot of it: a
change made here that the product does not have is a change to re-sync, not a divergence to keep.
The snapshot differs from the product's copy in exactly two ways: `ChannelServices::builder` and
`ChannelServicesBuilder` are added so the service bundle can be built from outside the crate, and
the documentation describes this package, with links to private items replaced by the values or
descriptions they stood for.

## Ground rules

- Rust, edition 2024, `rust-version` no higher than the toolchain the product's MSRV allows.
- No new public symbol exists only to make a test possible; a test asserts no more than it shows.
- A comment says what a thing does and what its caller must know. It does not narrate internal
  transitions, who calls whom, or why a type is shaped as it is.
- The product's exact pin is the only compatibility promise: no deprecation shims.
