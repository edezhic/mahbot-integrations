//! The services interface: what one external service is handed, and the services built on it.
//!
//! The vocabulary a host supplies and reads is [`contract`]; [`mail`] is the first service.
//!
//! This half depends on nothing from [`crate::channels`]: the marker form a produced file is
//! handed over in is a wire format the two halves each spell themselves.

pub mod contract;
pub mod mail;

mod authorize;
mod budget;
mod defuse;
mod files;
mod provider;
mod redact;
mod text;
mod token;
