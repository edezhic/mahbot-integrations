//! Helpers for reading a mail answer back and for answering an authorization redirect.

use crate::services::contract::{AuthorizationOutcome, AuthorizationRequest};
use crate::services::mail::MailService;
use serde_json::Value;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The answer one call produces.
pub(crate) async fn ask(service: &MailService, arguments: Value) -> String {
    service.call(&arguments).await.expect("the call answers")
}

/// The identifiers one listing shows, in the order it shows them.
pub(crate) fn ids(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.rsplit_once(" — id: "))
        .map(|(_, id)| id.to_string())
        .collect()
}

/// The continuation one page returned.
pub(crate) fn continuation(page: &str) -> Option<String> {
    page.lines()
        .find_map(|line| line.strip_prefix("More: "))
        .map(ToString::to_string)
}

/// The attachment handle one read shows.
pub(crate) fn handle_of(read: &str) -> String {
    read.split("— handle: ")
        .nth(1)
        .expect("an attachment handle")
        .lines()
        .next()
        .expect("a handle")
        .trim()
        .to_string()
}

/// The file one answer offers.
pub(crate) fn saved_file(answer: &str) -> PathBuf {
    let (_, rest) = answer.rsplit_once("[FILE:").expect("a file reference");
    PathBuf::from(rest.trim_end_matches(']'))
}

/// The instant one date names, in seconds since the Unix epoch.
pub(crate) fn at(date: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(date)
        .expect("a date")
        .timestamp()
}

/// One query parameter of an authorization URL.
pub(crate) fn parameter(url: &str, name: &str) -> String {
    url::Url::parse(url)
        .expect("a url")
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

/// The person's browser answering the redirect the provider sent it.
pub(crate) async fn browser(redirect: &str) -> String {
    let rest = redirect.strip_prefix("http://").expect("a loopback url");
    let (authority, path) = rest.split_once('/').expect("a path");
    let mut stream = tokio::net::TcpStream::connect(authority)
        .await
        .expect("the listener answers");
    let request = format!("GET /{path} HTTP/1.1\r\nhost: {authority}\r\nconnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("the request is written");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("the response is read");
    response
}

/// One authorization from the URL the service built to the ending it reached. `consent` plays the
/// person's browser answering the redirect.
pub(crate) async fn drive_authorization(
    service: &MailService,
    request: AuthorizationRequest,
    consent: impl FnOnce(&str) -> String,
) -> AuthorizationOutcome {
    let authorization = service
        .begin_authorization(request)
        .await
        .expect("the operation starts");
    let redirect = consent(authorization.url());
    let (answered, outcome) = tokio::join!(browser(&redirect), authorization.finish());
    assert!(answered.contains("200 OK"), "{answered}");
    outcome
}
