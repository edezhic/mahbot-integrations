//! Turning a mail body into text: decoding the charset the sender declared and flattening HTML.
//!
//! A message that only carries an HTML body is read as text, not as markup, and a message in an
//! unusual encoding is read rather than returned as garbage.

use encoding_rs::Encoding;

/// Decode `bytes` in `charset`, or as UTF-8 when no charset was declared or it names nothing this
/// build knows.
pub(crate) fn decode(bytes: &[u8], charset: Option<&str>) -> String {
    let Some(label) = charset.and_then(|label| Encoding::for_label(label.trim().as_bytes())) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    let (text, _, _) = label.decode(bytes);
    text.into_owned()
}

/// Decode `bytes` in `charset` exactly, or answer `None` when they are not text in it: a body this
/// tool cannot decode is a refusal rather than text with replacement characters in it. A charset
/// that names nothing this build knows is one it cannot decode.
pub(crate) fn decode_exact(bytes: &[u8], charset: Option<&str>) -> Option<String> {
    let Some(label) = charset else {
        return std::str::from_utf8(bytes).ok().map(str::to_string);
    };
    let encoding = Encoding::for_label(label.trim().as_bytes())?;
    let (text, _, had_errors) = encoding.decode(bytes);
    (!had_errors).then(|| text.into_owned())
}

/// The text an HTML body carries: tags dropped, block boundaries as line breaks, entities decoded,
/// blank runs collapsed.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    // A name whose closer is absent from what is left stays absent for every later opener, so it is
    // looked up once rather than rescanned on each one.
    let mut unclosed = [false; 2];
    loop {
        let Some(start) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            break;
        };
        let tag = &rest[start + 1..start + end];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        rest = &rest[start + end + 1..];
        if name == "script" || name == "style" {
            let slot = usize::from(name == "style");
            if !unclosed[slot] {
                match after_closing(rest, &name) {
                    Some(after) => {
                        rest = after;
                        continue;
                    }
                    None => unclosed[slot] = true,
                }
            }
        }
        if BLOCK_TAGS.contains(&name.as_str()) && (closing || name == "br" || name == "hr") {
            out.push('\n');
        }
    }
    tidy(&decode_entities(&out))
}

/// The longest prefix of `text` that fits in `max_bytes`, on a character boundary.
pub(crate) fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        text
    } else {
        &text[..text.floor_char_boundary(max_bytes)]
    }
}

/// The most bytes an entity name can take, so a distant `;` is never mistaken for its end.
const MAX_ENTITY_BYTES: usize = 32;

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "tr",
    "ul",
];

/// The text after the first closing tag for `name`, or `None` when there is none.
fn after_closing<'a>(rest: &'a str, name: &str) -> Option<&'a str> {
    let close = format!("</{name}");
    let start = find_ignore_ascii_case(rest, &close)?;
    let end = rest[start..].find('>')?;
    Some(&rest[start + end + 1..])
}

/// The first byte offset of `needle` in `haystack`, ignoring ASCII case, without allocating.
fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        // An entity name is short; a `;` further away is not the end of one, so a body full of
        // ampersands cannot make the scan quadratic.
        let window = &tail[..tail.floor_char_boundary(MAX_ENTITY_BYTES + 1)];
        let Some(end) = window.find(';') else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        if let Some(ch) = entity(&tail[1..end]) {
            out.push(ch);
            rest = &tail[end + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match name {
        "amp" => '&',
        "apos" => '\'',
        "bull" => '•',
        "cent" => '¢',
        "copy" => '©',
        "deg" => '°',
        "euro" => '€',
        "gt" => '>',
        "hellip" => '…',
        "ldquo" => '\u{201c}',
        "lsquo" => '\u{2018}',
        "lt" => '<',
        "mdash" => '—',
        "middot" => '·',
        "nbsp" => ' ',
        "ndash" => '–',
        "pound" => '£',
        "quot" => '"',
        "rdquo" => '\u{201d}',
        "reg" => '®',
        "rsquo" => '\u{2019}',
        "trade" => '™',
        "yen" => '¥',
        _ => return None,
    })
}

fn tidy(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() && lines.last().is_none_or(|last| last.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::{decode, html_to_text};

    #[test]
    fn a_declared_charset_is_honoured() {
        let latin1 = [0x48, 0x69, 0x20, 0xe9]; // "Hi é" in ISO-8859-1
        assert_eq!(decode(&latin1, Some("iso-8859-1")), "Hi é");
    }

    #[test]
    fn an_unknown_charset_falls_back_to_utf8() {
        assert_eq!(decode("hé".as_bytes(), Some("x-unknown")), "hé");
        assert_eq!(decode("hé".as_bytes(), None), "hé");
    }

    #[test]
    fn html_becomes_text() {
        assert_eq!(
            html_to_text("<p>Hello <b>there</b></p><p>Second &amp; last</p>"),
            "Hello there\nSecond & last"
        );
    }

    #[test]
    fn script_and_style_bodies_are_dropped() {
        assert_eq!(
            html_to_text("<style>p{}</style><p>kept</p><script>alert(1)</script>"),
            "kept"
        );
    }

    #[test]
    fn an_unclosed_script_does_not_swallow_the_rest_of_the_body() {
        assert_eq!(
            html_to_text("<p>before</p><script>alert(1)"),
            "before\nalert(1)"
        );
    }

    #[test]
    fn repeated_unclosed_scripts_are_read_once_each() {
        assert_eq!(html_to_text("<script><script>text"), "text");
    }

    #[test]
    fn an_entity_that_names_nothing_stays_as_written() {
        assert_eq!(
            html_to_text("<p>a &notanentity; b</p>"),
            "a &notanentity; b"
        );
    }

    #[test]
    fn a_run_of_ampersands_stays_as_written() {
        let text = "&".repeat(64);
        assert_eq!(html_to_text(&text), text);
    }
}
