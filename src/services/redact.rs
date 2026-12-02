//! Keeping tokens and their URLs out of everything that leaves the package.
//!
//! A revocation endpoint carries the token as a query parameter, so a transport error that quotes
//! the URL quotes the token, and a provider that echoes a request echoes the secret. Every string
//! that becomes an answer, an error or a log line passes through [`clean`] with the secrets the
//! caller knows.

const REDACTED: &str = "[redacted]";
const URL_SCHEMES: [&str; 2] = ["https://", "http://"];

/// `text` with every known secret replaced and every URL removed.
pub(crate) fn clean(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        out = out.replace(secret, REDACTED);
    }
    strip_urls(&out)
}

fn strip_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, scheme)) = earliest_scheme(rest) {
        out.push_str(&rest[..start]);
        out.push_str(REDACTED);
        let after = &rest[start + scheme.len()..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}')
            })
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn earliest_scheme(text: &str) -> Option<(usize, &'static str)> {
    URL_SCHEMES
        .iter()
        .filter_map(|scheme| text.find(scheme).map(|at| (at, *scheme)))
        .min_by_key(|(at, _)| *at)
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn a_token_in_a_url_never_survives() {
        let cleaned = clean(
            "the request to https://oauth2.googleapis.com/revoke?token=s3cret failed",
            &["s3cret"],
        );
        assert!(!cleaned.contains("s3cret"));
        assert!(!cleaned.contains("https://"));
    }

    #[test]
    fn a_token_outside_a_url_never_survives() {
        assert_eq!(clean("token s3cret", &["s3cret"]), "token [redacted]");
    }
}
