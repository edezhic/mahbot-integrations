//! The channel interface: the vocabulary a transport and its host share.
//!
//! [`contract`] holds it, and its types are re-exported here at the paths the host's code names
//! them by.

pub mod contract;

pub use contract::{
    Accounts, BurstRecord, Button, Capabilities, Channel, ChannelCredential, ChannelMessage,
    ChannelServices, ChannelServicesBuilder, CredentialOwner, GenerationKind, IntakeJournal,
    IntakeLedger, Keyboard, LocalRelay, MEDIA_MARKER_RE, MediaMarkerKind, MenuCommand,
    MessageOrigin, Operations, Outbound, OutboundHttp, RefusedMarker, RelayMode, ReplyReference,
    SendFailure, SendMessage, SendOutcome, SenderIdentity, Staging, WindDown, has_media_marker,
    parse_media_marker,
};
