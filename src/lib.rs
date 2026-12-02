//! Channels and services for MahBot.
//!
//! What the package owns, what a host supplies, and the stages it is built in are stated once in
//! the repository README.

#![warn(clippy::pedantic)]
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::doc_markdown,
    // `assert!(x.is_empty())` is the clearer form; the lint's rewrite spells the
    // empty value out as `[] as [T; 0]`.
    clippy::assert_is_empty
)]

pub mod channels;
pub mod services;
