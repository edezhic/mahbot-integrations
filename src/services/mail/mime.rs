//! One outgoing message as RFC 5322 text, and the same text read back.
//!
//! A caller supplies the recipients, the subject, the body and the files and gets the bytes a
//! provider sends; `parse` answers what those bytes say, so a draft read back is the value the
//! caller wrote. Every line ends with CRLF, a control character in a caller's text becomes a space
//! so that it can never start a header line, and an attachment's bytes are carried unchanged.
//!
//! A conversation is not part of the text, so `parse` answers no `thread`: a conversation travels in
//! the provider's own metadata. A body is decoded with the transfer encoding and charset its part
//! declares; a message this tool could not write back as it found it is not one `parse` answers.

use crate::services::text;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use std::fmt::Write as _;

/// One message a caller asks the service to send or keep as a draft.
#[derive(Debug, Clone, Default)]
pub(crate) struct Outgoing {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<OutgoingAttachment>,
    /// The conversation the message joins; `None` starts one.
    pub thread: Option<String>,
}

/// One file a message carries, with the bytes exactly as the caller supplied them.
#[derive(Debug, Clone)]
pub(crate) struct OutgoingAttachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// The line ending every line of a composed message carries.
const CRLF: &str = "\r\n";

/// The most base64 characters one line carries.
const LINE: usize = 76;

/// The most bytes one encoded word carries: `=?UTF-8?B?` and `?=` around its base64 keep the word
/// under the 75 bytes a header line allows it.
const WORD_BYTES: usize = 45;

/// The longest header value written on one line; a longer one is folded through encoded words.
const LONG_VALUE: usize = 900;

/// `message` as the bytes a provider sends.
pub(crate) fn compose(message: &Outgoing) -> Vec<u8> {
    let mut out = String::new();
    out.push_str("MIME-Version: 1.0\r\n");
    for (name, list) in [
        ("To", &message.to),
        ("Cc", &message.cc),
        ("Bcc", &message.bcc),
    ] {
        let value = address_list(list);
        if !value.is_empty() {
            let _ = write!(out, "{name}: {value}\r\n");
        }
    }
    let _ = write!(out, "Subject: {}\r\n", subject_value(&message.subject));
    if message.attachments.is_empty() {
        out.push_str(&text_part(&message.body));
    } else {
        let boundary = boundary();
        let _ = write!(
            out,
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n"
        );
        let _ = write!(out, "--{boundary}\r\n");
        out.push_str(&text_part(&message.body));
        for attachment in &message.attachments {
            out.push_str(&attachment_part(attachment, &boundary));
        }
        let _ = write!(out, "--{boundary}--\r\n");
    }
    out.into_bytes()
}

/// The message `bytes` carry, or `None` when they are not a message this tool could write back as it
/// found it. A header the message does not carry becomes empty.
///
/// `own` is the address of the account the message belongs to, when the message is a draft to be
/// edited: the provider writes that address into the draft's `From` and stamps it again on send, so
/// writing the draft back keeps it. A `From` naming any other address would change who the message
/// comes from, and is not one this tool could write back.
pub(crate) fn parse(bytes: &[u8], own: Option<&str>) -> Option<Outgoing> {
    let own = own.map(addr_spec);
    let (head, body) = split_message(bytes)?;
    let headers = read_headers(head)?;
    if !writable(&headers, own.as_deref()) {
        return None;
    }
    let (body, attachments) = readable(&headers, body)?;
    Some(Outgoing {
        to: addresses(field(&headers, "To").unwrap_or_default())?,
        cc: addresses(field(&headers, "Cc").unwrap_or_default())?,
        bcc: addresses(field(&headers, "Bcc").unwrap_or_default())?,
        subject: match field(&headers, "Subject") {
            Some(value) => decode_words(value)?,
            None => String::new(),
        },
        body,
        attachments,
        thread: None,
    })
}

/// The addresses one header value names, each with its encoded words decoded, or `None` when one
/// carries an encoded word this tool cannot decode.
fn addresses(value: &str) -> Option<Vec<String>> {
    split_addresses(value)
        .into_iter()
        .map(|address| decode_words(&address))
        .collect()
}

/// The headers this tool writes on a message head, so one that appears twice would lose its second
/// value.
const WRITTEN: [&str; 4] = ["To", "Cc", "Bcc", "Subject"];

/// The headers a provider stamps on a message, which this tool neither reads nor writes.
const STAMPED: [&str; 2] = ["Date", "Message-ID"];

/// The content headers, which say what a message or part is rather than where it goes.
const CONTENT: [&str; 3] = [
    "Content-Type",
    "Content-Disposition",
    "Content-Transfer-Encoding",
];

/// What the tool composes a message or part as: a multipart body, a single text part, or — a part
/// that is one file — that attachment.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Multipart,
    Text,
    Attachment,
}

/// Whether writing `name: value` back keeps it: this tool writes the header — `MIME-Version` only as
/// `1.0` — a provider stamps it on send, or it is the `From` naming `own`, the account the message
/// belongs to.
fn kept(name: &str, value: &str, own: Option<&str>) -> bool {
    if name.eq_ignore_ascii_case("MIME-Version") {
        return value.trim() == "1.0";
    }
    WRITTEN
        .iter()
        .chain(&STAMPED)
        .any(|kept| name.eq_ignore_ascii_case(kept))
        || own.is_some_and(|own| name.eq_ignore_ascii_case("From") && addr_spec(value) == own)
}

/// Whether writing a message head's `headers` back would keep every one of them: the headers the tool
/// writes, the ones a provider stamps, a `From` naming `own`, and the content headers of the body the
/// tool composes.
fn writable(headers: &[(String, String)], own: Option<&str>) -> bool {
    let shape = shape(headers);
    (shape != Shape::Attachment || attachment_stated(headers))
        && headers.iter().all(|(name, value)| {
            let written = if is_content(name) {
                content_kept(name, value, shape)
            } else {
                kept(name, value, own)
            };
            written && once(headers, name)
        })
}

/// Whether writing a part's `headers` back would keep every one of them: only the content headers the
/// tool writes on the text body or on the attachment a named part is.
fn writable_part(headers: &[(String, String)]) -> bool {
    let shape = shape(headers);
    (shape != Shape::Attachment || attachment_stated(headers))
        && headers.iter().all(|(name, value)| {
            is_content(name) && content_kept(name, value, shape) && once(headers, name)
        })
}

/// Whether `name` appears exactly once among `headers`.
fn once(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .filter(|(other, _)| other.eq_ignore_ascii_case(name))
        .count()
        == 1
}

/// Whether `name` is a content header.
fn is_content(name: &str) -> bool {
    CONTENT
        .iter()
        .any(|content| name.eq_ignore_ascii_case(content))
}

/// The shape the tool composes `headers` as: a multipart body when they declare a boundary, the
/// attachment a named part is, or a single text part.
fn shape(headers: &[(String, String)]) -> Shape {
    if boundary_of(headers).is_some() {
        Shape::Multipart
    } else if matches!(attachment_name(headers), Name::Carried(_)) {
        Shape::Attachment
    } else {
        Shape::Text
    }
}

/// Whether the tool writes `name: value` back as the content header of `shape`.
fn content_kept(name: &str, value: &str, shape: Shape) -> bool {
    if name.eq_ignore_ascii_case("Content-Type") {
        return content_type_kept(value, shape);
    }
    if name.eq_ignore_ascii_case("Content-Disposition") {
        return shape == Shape::Attachment && disposition_kept(value);
    }
    // The transfer encoding: the tool writes one on a single part and never on a multipart body.
    shape != Shape::Multipart
}

/// Whether the tool writes `value` back as the content type of `shape`: the `multipart/mixed` it
/// composes a message body as, the `text/plain` it composes a body part as, or the
/// `application/octet-stream` it gives a file attachment.
fn content_type_kept(value: &str, shape: Shape) -> bool {
    let (written, parameters): (&str, &[&str]) = match shape {
        Shape::Multipart => ("multipart/mixed", &["boundary"]),
        Shape::Text => ("text/plain", &["charset"]),
        Shape::Attachment => ("application/octet-stream", &["name", "name*"]),
    };
    let named = shape != Shape::Attachment || one_form(value, "name", "name*");
    kind(value).eq_ignore_ascii_case(written) && parameters_kept(value, parameters) && named
}

/// Whether the tool writes `value` back as an attachment's disposition, with the file name it names.
fn disposition_kept(value: &str) -> bool {
    kind(value).eq_ignore_ascii_case("attachment")
        && parameters_kept(value, &["filename", "filename*"])
        && one_form(value, "filename", "filename*")
}

/// Whether a header value names its attachment in one form rather than in both, where the tool would
/// write only one of them.
fn one_form(value: &str, plain: &str, extended: &str) -> bool {
    parameter(value, plain).is_none() || parameter(value, extended).is_none()
}

/// Whether every parameter of a header value is one the tool writes, once; a piece that is not a
/// parameter, and a second one of the same name, would be dropped.
fn parameters_kept(value: &str, written: &[&str]) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    for piece in pieces(value)
        .into_iter()
        .skip(1)
        .filter(|piece| !piece.trim().is_empty())
    {
        let Some((name, _)) = piece.split_once('=') else {
            return false;
        };
        let name = name.trim();
        if !written
            .iter()
            .any(|written| name.eq_ignore_ascii_case(written))
            || seen.iter().any(|seen| seen.eq_ignore_ascii_case(name))
        {
            return false;
        }
        seen.push(name);
    }
    true
}

/// Whether a part that carries a name states the disposition the tool writes for one, and names
/// itself one way.
fn attachment_stated(headers: &[(String, String)]) -> bool {
    field(headers, "Content-Disposition").is_some() && named_alike(headers)
}

/// Whether a part names itself the same way in its content type and its disposition: a name written
/// twice with different values would come back as one.
fn named_alike(headers: &[(String, String)]) -> bool {
    let media = field(headers, "Content-Type").unwrap_or_default();
    let disposition = field(headers, "Content-Disposition").unwrap_or_default();
    match (
        name_of(media, "name", "name*"),
        name_of(disposition, "filename", "filename*"),
    ) {
        (Name::Carried(one), Name::Carried(other)) => one == other,
        _ => true,
    }
}

/// The address `value` names, without its display name and without regard to case.
pub(super) fn addr_spec(value: &str) -> String {
    let trimmed = value.trim();
    let spec = match (trimmed.find('<'), trimmed.rfind('>')) {
        (Some(open), Some(close)) if close > open => &trimmed[open + 1..close],
        _ => trimmed,
    };
    spec.trim().to_ascii_lowercase()
}

/// One message's body text and attachments, or `None` when writing the message back would drop
/// something it carries: every part must be either the single plain-text body or a file attachment
/// the tool writes back the same way. The message head is checked by [`writable`], each part's
/// headers by [`writable_part`]. A message whose parts are all attachments has an empty body.
fn readable(
    headers: &[(String, String)],
    body: &[u8],
) -> Option<(String, Vec<OutgoingAttachment>)> {
    let mut attachments = Vec::new();
    let Some(boundary) = boundary_of(headers) else {
        let bytes = decoded(headers, body)?;
        match attachment_name(headers) {
            // A name the tool cannot read would be written back without it.
            Name::Unreadable => return None,
            Name::Carried(name) => {
                return Some((String::new(), vec![OutgoingAttachment { name, bytes }]));
            }
            Name::Absent => {}
        }
        if is_attachment(headers) || !is_text(headers) {
            return None;
        }
        return Some((text_of(headers, &bytes)?, attachments));
    };
    let parts = split_parts(body, &boundary)?;
    if parts.is_empty() {
        return None;
    }
    let mut text = None;
    for part in parts {
        let (part_head, part_body) = match split_message(part) {
            Some((head, body)) => (head, body),
            // A part that still ends in a line break carried a blank line, so it has headers and
            // no body. Anything else without a separator is text this tool would drop.
            None if ends_with_break(part) => (part, &[][..]),
            None => return None,
        };
        let part_headers = read_headers(part_head)?;
        if !writable_part(&part_headers) {
            return None;
        }
        let bytes = decoded(&part_headers, part_body)?;
        match attachment_name(&part_headers) {
            Name::Unreadable => return None,
            Name::Carried(name) => attachments.push(OutgoingAttachment { name, bytes }),
            Name::Absent => {
                if is_attachment(&part_headers) || text.is_some() || !is_text(&part_headers) {
                    return None;
                }
                text = Some(text_of(&part_headers, &bytes)?);
            }
        }
    }
    Some((text.unwrap_or_default(), attachments))
}

/// One part's text, decoded in the charset it declares; a charset this build cannot decode, and bytes
/// that are not text in it, are a refusal rather than text with replacement characters in them.
fn text_of(headers: &[(String, String)], bytes: &[u8]) -> Option<String> {
    text::decode_exact(bytes, charset(headers).as_deref())
}

/// A caller-supplied value with every line break and control character turned into a space, so it
/// can never end a header line early.
fn header_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// One address header's entries, neutralized and joined, folded onto a new line where the line would
/// otherwise grow past [`LONG_VALUE`]; an entry that is empty after that is left out.
fn address_list(addresses: &[String]) -> String {
    let mut out = String::new();
    let mut width = 0;
    for entry in addresses.iter().filter_map(|address| {
        let value = header_value(address);
        (!value.is_empty()).then(|| address_value(&value))
    }) {
        if !out.is_empty() {
            if width + 2 + entry.len() > LONG_VALUE {
                out.push_str(",\r\n ");
                width = 1;
            } else {
                out.push_str(", ");
                width += 2;
            }
        }
        width += entry.len();
        out.push_str(&entry);
    }
    out
}

/// One address as a header value: a display name that is not plain words is quoted, so the value
/// stays one address.
fn address_value(value: &str) -> String {
    let Some(open) = value.find('<') else {
        return value.to_string();
    };
    let display = value[..open].trim();
    if display.is_empty() {
        return value[open..].to_string();
    }
    if display.starts_with('"') && display.ends_with('"') || plain_words(display) {
        return value.to_string();
    }
    let mut quoted = String::with_capacity(display.len() + 2);
    quoted.push('"');
    for c in display.chars() {
        if c == '"' || c == '\\' {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    format!("{quoted} {}", &value[open..])
}

/// Whether `display` is ASCII letters and digits in words separated by single spaces, which a
/// header value carries without quoting.
fn plain_words(display: &str) -> bool {
    display
        .split(' ')
        .all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// The subject as a header value: as written when it is ASCII, otherwise as folded encoded words.
fn subject_value(subject: &str) -> String {
    let value = header_value(subject);
    // An encoded word folds cleanly, so a subject too long for one header line is encoded even
    // when it is ASCII.
    if value.is_ascii() && value.len() <= LONG_VALUE {
        return value;
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in value.chars() {
        if !chunk.is_empty() && chunk.len() + c.len_utf8() > WORD_BYTES {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(&chunk)));
    }
    words.join("\r\n ")
}

/// The text part: its own content headers and its base64 body.
fn text_part(body: &str) -> String {
    let mut out = String::new();
    out.push_str("Content-Type: text/plain; charset=\"UTF-8\"\r\n");
    out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
    out.push_str(&base64_body(body.as_bytes()));
    out
}

/// One attachment part, ending with its base64 body.
fn attachment_part(attachment: &OutgoingAttachment, boundary: &str) -> String {
    let name = header_value(&attachment.name);
    let mut out = format!("--{boundary}\r\n");
    out.push_str("Content-Type: application/octet-stream; ");
    out.push_str(&content_parameter("name", &name));
    out.push_str("\r\nContent-Disposition: attachment; ");
    out.push_str(&content_parameter("filename", &name));
    out.push_str("\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    out.push_str(&base64_body(&attachment.bytes));
    out
}

/// One content parameter: a quoted name when it is ASCII, an RFC 5987 extended value otherwise.
fn content_parameter(name: &str, value: &str) -> String {
    if !value.is_ascii() {
        let mut encoded = String::with_capacity(value.len());
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
                encoded.push(char::from(byte));
            } else {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
        return format!("{name}*=UTF-8''{encoded}");
    }
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if c == '"' || c == '\\' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    format!("{name}=\"{escaped}\"")
}

/// `bytes` as base64, wrapped at 76 characters with CRLF line endings.
fn base64_body(bytes: &[u8]) -> String {
    let encoded = STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / LINE * 2 + 2);
    let mut rest = encoded.as_str();
    while !rest.is_empty() {
        let take = rest.len().min(LINE);
        out.push_str(&rest[..take]);
        out.push_str(CRLF);
        rest = &rest[take..];
    }
    out
}

/// A multipart boundary: random hex behind a prefix no part can spell, so the body needs no scan —
/// every part is base64, whose alphabet carries neither `_` nor a `=` inside a line.
fn boundary() -> String {
    let bytes: [u8; 16] = rand::random();
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("=__mahbot_{hex}__")
}

/// The header block and the body, split at the first blank line.
fn split_message(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut split: Option<(usize, usize)> = None;
    for (separator, width) in [(&b"\r\n\r\n"[..], 4), (&b"\n\n"[..], 2)] {
        if let Some(at) = find(bytes, separator)
            && split.is_none_or(|(first, _)| at < first)
        {
            split = Some((at, width));
        }
    }
    split.map(|(at, width)| (&bytes[..at], &bytes[at + width..]))
}

/// Where `needle` first occurs in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Whether `part` ends in a line break, which after [`without_break`] means it carried a blank line.
fn ends_with_break(part: &[u8]) -> bool {
    part.ends_with(b"\r\n") || part.ends_with(b"\n")
}

/// One message's or part's headers, each continuation line unfolded into the one it continues, or
/// `None` when a line is neither a header nor a continuation of one, or when the head is not text
/// this tool can read back.
fn read_headers(head: &[u8]) -> Option<Vec<(String, String)>> {
    let head = std::str::from_utf8(head).ok()?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with([' ', '\t']) {
            headers.last_mut()?.1.push_str(line);
        } else if !line.is_empty() {
            let (name, value) = line.split_once(':')?;
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_graphic()) {
                return None;
            }
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some(headers)
}

/// One header's value, matched without regard to case.
fn field<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The pieces of `value` split on `separator`, ignoring a separator inside a quoted string and,
/// when `angle`, inside an angle-bracketed address.
fn split_outside(value: &str, separator: char, angle: bool) -> Vec<&str> {
    let mut pieces = Vec::new();
    let (mut start, mut quoted, mut escaped, mut depth) = (0, false, false, 0usize);
    for (index, c) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quoted {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if angle && c == '<' && !quoted {
            depth += 1;
        } else if angle && c == '>' && !quoted {
            depth = depth.saturating_sub(1);
        } else if c == separator && !quoted && depth == 0 {
            pieces.push(&value[start..index]);
            start = index + 1;
        }
    }
    pieces.push(&value[start..]);
    pieces
}

/// The addresses one header value names.
pub(super) fn split_addresses(value: &str) -> Vec<String> {
    split_outside(value, ',', true)
        .into_iter()
        .map(|address| address.trim().to_string())
        .filter(|address| !address.is_empty())
        .collect()
}

/// The pieces of a header value, split on the semicolons outside a quoted string.
fn pieces(value: &str) -> Vec<&str> {
    split_outside(value, ';', false)
}

/// The first piece of a header value: its media type or its disposition.
fn kind(value: &str) -> &str {
    pieces(value).first().copied().unwrap_or_default().trim()
}

/// One `name=value` parameter of a header value, matched without regard to case; its quoting is
/// kept.
fn parameter<'a>(value: &'a str, name: &str) -> Option<&'a str> {
    pieces(value)
        .into_iter()
        .filter_map(|piece| piece.split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// The boundary of a multipart body, when the message declares one.
fn boundary_of(headers: &[(String, String)]) -> Option<String> {
    let value = field(headers, "Content-Type")?;
    if !kind(value).to_ascii_lowercase().starts_with("multipart/") {
        return None;
    }
    parameter(value, "boundary").map(unquoted)
}

/// Whether a part carries the message's text.
fn is_text(headers: &[(String, String)]) -> bool {
    field(headers, "Content-Type")
        .is_none_or(|value| kind(value).eq_ignore_ascii_case("text/plain"))
}

/// Whether a part's disposition says it is an attachment, named or not.
fn is_attachment(headers: &[(String, String)]) -> bool {
    field(headers, "Content-Disposition")
        .is_some_and(|value| kind(value).eq_ignore_ascii_case("attachment"))
}

/// What a part's `filename` or `name` parameter says about the attachment it carries.
enum Name {
    /// The part carries no name.
    Absent,
    /// The part carries a name this tool cannot read back.
    Unreadable,
    /// The part carries this name.
    Carried(String),
}

/// The name an attachment part carries, from its disposition or its content type.
fn attachment_name(headers: &[(String, String)]) -> Name {
    let disposition = field(headers, "Content-Disposition").unwrap_or_default();
    match name_of(disposition, "filename", "filename*") {
        Name::Absent => name_of(
            field(headers, "Content-Type").unwrap_or_default(),
            "name",
            "name*",
        ),
        named => named,
    }
}

/// The attachment name one header value carries.
fn name_of(value: &str, plain: &str, extended: &str) -> Name {
    if let Some(name) = parameter(value, plain) {
        return Name::Carried(unquoted(name));
    }
    match parameter(value, extended) {
        None => Name::Absent,
        Some(name) => percent_decode(name).map_or(Name::Unreadable, Name::Carried),
    }
}

/// A header value with its quoting removed.
fn unquoted(value: &str) -> String {
    let inner = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for c in inner.chars() {
        escaped = c == '\\' && !escaped;
        if !escaped {
            out.push(c);
        }
    }
    out
}

/// The text an RFC 5987 value carries: its charset and language dropped, its bytes percent-decoded
/// and read as UTF-8, or `None` when they are not text this tool can read back.
fn percent_decode(value: &str) -> Option<String> {
    let encoded = value
        .split_once('\'')
        .and_then(|(_, rest)| rest.split_once('\''))
        .map_or(value, |(_, tail)| tail);
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(digit),
                bytes.get(index + 2).copied().and_then(digit),
            )
        {
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// What one `=?…` sequence is: an encoded word this tool decodes, one it cannot decode, or text
/// that only looks like the start of one.
enum Word {
    Decoded { text: String, used: usize },
    Unreadable,
    Literal,
}

/// A header value with its RFC 2047 encoded words decoded, or `None` when one of them cannot be
/// decoded. Whitespace between two encoded words joins them.
fn decode_words(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = value;
    let mut after_word = false;
    while let Some(start) = rest.find("=?") {
        let text = &rest[..start];
        if !(after_word && text.trim().is_empty()) {
            out.push_str(text);
        }
        let tail = &rest[start + 2..];
        match decoded_word(tail) {
            Word::Decoded { text, used } => {
                out.push_str(&text);
                rest = &tail[used..];
                after_word = true;
            }
            Word::Literal => {
                out.push_str("=?");
                rest = tail;
                after_word = false;
            }
            Word::Unreadable => return None,
        }
    }
    out.push_str(rest);
    Some(out)
}

/// One encoded word starting just after its `=?`.
fn decoded_word(rest: &str) -> Word {
    let Some(end) = rest.find("?=") else {
        return Word::Literal;
    };
    let mut fields = rest[..end].splitn(3, '?');
    let (Some(charset), Some(encoding), Some(text)) = (fields.next(), fields.next(), fields.next())
    else {
        return Word::Literal;
    };
    if !charset.eq_ignore_ascii_case("utf-8") || !encoding.eq_ignore_ascii_case("b") {
        return Word::Unreadable;
    }
    let Ok(bytes) = STANDARD.decode(text) else {
        return Word::Unreadable;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Word::Unreadable;
    };
    Word::Decoded {
        text,
        used: end + 2,
    }
}

/// The parts of a multipart body, each without the line break its own delimiter carries, or `None`
/// when bytes outside them would be dropped: a preamble before the first delimiter or an epilogue
/// after the close one is not text this tool writes back.
fn split_parts<'a>(body: &'a [u8], boundary: &str) -> Option<Vec<&'a [u8]>> {
    let marker = format!("--{boundary}");
    let close = format!("{marker}--");
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    let mut first: Option<usize> = None;
    let mut after_close: Option<usize> = None;
    let mut offset = 0;
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        let at = offset;
        offset += line.len();
        let line = trim_end(line);
        if line != marker.as_bytes() && line != close.as_bytes() {
            continue;
        }
        first.get_or_insert(at);
        if let Some(from) = start {
            parts.push(without_break(&body[from..at]));
        }
        start = (line == marker.as_bytes()).then_some(offset);
        if line == close.as_bytes() {
            after_close = Some(offset);
        }
    }
    if let Some(from) = start {
        parts.push(without_break(&body[from..]));
    }
    let preamble = &body[..first?];
    let epilogue = after_close.map_or(&[][..], |at| &body[at..]);
    (blank(preamble) && blank(epilogue)).then_some(parts)
}

/// Whether `bytes` carry nothing but whitespace.
fn blank(bytes: &[u8]) -> bool {
    bytes.iter().all(u8::is_ascii_whitespace)
}

/// `part` without the line break that precedes its delimiter.
fn without_break(part: &[u8]) -> &[u8] {
    part.strip_suffix(b"\r\n")
        .or_else(|| part.strip_suffix(b"\n"))
        .unwrap_or(part)
}

/// One part's bytes, or `None` when the part says it is base64 or quoted-printable and is not: a
/// part that cannot be read is never answered as empty.
fn decoded(headers: &[(String, String)], body: &[u8]) -> Option<Vec<u8>> {
    let encoding = field(headers, "Content-Transfer-Encoding")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match encoding.as_str() {
        "base64" => {
            let compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            STANDARD.decode(compact).ok()
        }
        "quoted-printable" => quoted_printable(body),
        "" | "7bit" | "8bit" | "binary" => Some(body.to_vec()),
        // An encoding this tool cannot undo is bytes it would send back as text it invented.
        _ => None,
    }
}

/// One quoted-printable body's bytes, or `None` when an escape is not two hex digits.
fn quoted_printable(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        if body[at] != b'=' {
            out.push(body[at]);
            at += 1;
            continue;
        }
        match body.get(at + 1) {
            // A soft line break joins the line it ends to the one after it.
            Some(b'\n') => at += 2,
            Some(b'\r') if body.get(at + 2) == Some(&b'\n') => at += 3,
            _ => {
                let hex = std::str::from_utf8(body.get(at + 1..at + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                at += 3;
            }
        }
    }
    Some(out)
}

/// `bytes` without its trailing spaces, tabs and line break.
fn trim_end(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(0, |at| at + 1);
    &bytes[..end]
}

/// The charset one part's `Content-Type` declares.
fn charset(headers: &[(String, String)]) -> Option<String> {
    parameter(field(headers, "Content-Type")?, "charset").map(unquoted)
}

#[cfg(test)]
mod tests {
    use super::{
        LONG_VALUE, boundary_of, compose, parse, read_headers, split_message, split_parts,
        writable, writable_part,
    };
    use super::{Outgoing, OutgoingAttachment};

    #[test]
    fn a_single_part_that_is_not_plain_text_is_not_read() {
        let single =
            b"MIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>hi</p>\r\n";
        assert!(parse(single, None).is_none());
    }

    #[test]
    fn a_message_whose_parts_carry_no_plain_text_is_not_read() {
        let html = b"MIME-Version: 1.0\r\nContent-Type: multipart/alternative; \
                     boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<p>hi</p>\r\n\
                     --b--\r\n";
        assert!(parse(html, None).is_none(), "an HTML body is not a body");
    }

    #[test]
    fn a_multipart_with_no_parts_is_not_read() {
        let unseparated = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
                            boundary=\"b\"\r\n\r\nno delimiter anywhere\r\n";
        assert!(
            parse(unseparated, None).is_none(),
            "a multipart body with no parts has no body this tool can read"
        );
    }

    #[test]
    fn a_message_with_more_than_one_body_is_not_read() {
        let blank_plain = b"MIME-Version: 1.0\r\nContent-Type: multipart/alternative; \
                            boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n--b\r\n\
                            Content-Type: text/html\r\n\r\n<p>hi</p>\r\n--b--\r\n";
        assert!(
            parse(blank_plain, None).is_none(),
            "an empty plain part leaves the text in the part this tool cannot read"
        );
        let two_plain = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
                          boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n--b\r\n\
                          Content-Type: text/plain\r\n\r\nthe text\r\n--b--\r\n";
        assert!(
            parse(two_plain, None).is_none(),
            "a second text part would not be written back"
        );
    }

    #[test]
    fn a_part_beside_the_body_is_not_read() {
        let both = b"MIME-Version: 1.0\r\nContent-Type: multipart/alternative; \
                     boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                     Content-Type: text/html\r\n\r\n<p>the text</p>\r\n--b--\r\n";
        assert!(
            parse(both, None).is_none(),
            "an HTML alternative would not be written back"
        );
        let inline = b"MIME-Version: 1.0\r\nContent-Type: multipart/related; \
                       boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                       Content-Type: image/png\r\n\r\nPNG\r\n--b--\r\n";
        assert!(
            parse(inline, None).is_none(),
            "an unnamed inline part would not be written back"
        );
    }

    #[test]
    fn a_part_with_no_header_body_separator_is_not_read() {
        let unseparated_part = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
                                 boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\
                                 text with no blank line before it\r\n--b--\r\n";
        assert!(
            parse(unseparated_part, None).is_none(),
            "a part whose text has no header/body separator has text this tool would drop"
        );
        let header_shaped_text = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
                                   boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\
                                   Time: 10:00\r\n--b--\r\n";
        assert!(
            parse(header_shaped_text, None).is_none(),
            "text that looks like headers is still text this tool would drop"
        );
    }

    #[test]
    fn a_head_line_that_is_neither_a_header_nor_a_continuation_is_not_read() {
        let line = b"first line\r\n\r\nsecond line\r\n";
        assert!(
            parse(line, None).is_none(),
            "a head line this tool cannot read is text it would drop"
        );
        let continuation = b" second line\r\n\r\nbody\r\n";
        assert!(
            parse(continuation, None).is_none(),
            "a continuation line with no header to continue has no place to go"
        );
    }

    #[test]
    fn a_header_the_tool_writes_back_twice_is_not_read() {
        let twice = b"To: alice@example.org\r\nTo: bob@example.org\r\n\r\nbody\r\n";
        assert!(
            parse(twice, None).is_none(),
            "a second recipient header would be lost"
        );
    }
    #[test]
    fn a_single_part_attachment_with_no_name_is_not_read_as_the_body() {
        let single = b"Content-Disposition: attachment\r\n\r\nPNG\r\n";
        assert!(
            parse(single, None).is_none(),
            "an attachment with no name would be rewritten as a text body"
        );
    }

    #[test]
    fn an_attachment_part_with_no_name_is_not_read_as_the_body() {
        let part = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                     --b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\n\
                     PNG\r\n--b--\r\n";
        assert!(
            parse(part, None).is_none(),
            "an attachment part with no name would be rewritten as the body"
        );
    }

    #[test]
    fn a_header_the_tool_would_not_write_back_is_not_read() {
        let alias = b"From: me@example.org\r\nSubject: hi\r\n\r\nbody\r\n";
        assert!(parse(alias, None).is_none(), "a From header would be lost");
        let threading = b"References: <a@example.org>\r\nSubject: hi\r\n\r\nbody\r\n";
        assert!(
            parse(threading, None).is_none(),
            "a References header would be lost"
        );
    }

    #[test]
    fn a_header_a_provider_keeps_is_not_a_drop() {
        let stamped =
            b"Date: Thu, 1 Jan 2026 00:00:00 +0000\r\nMessage-ID: <m@example.org>\r\n\r\n\
                        body\r\n";
        assert!(
            parse(stamped, None).is_some(),
            "a provider stamps these on send, so writing the message back loses nothing"
        );
    }

    #[test]
    fn a_draft_from_the_account_itself_is_read() {
        let draft = b"From: Me <Me@Example.org>\r\nSubject: hi\r\n\r\nbody\r\n";
        assert!(
            parse(draft, Some("me@example.org")).is_some(),
            "the provider writes the account's own From and stamps it again on send"
        );
        assert!(
            parse(draft, Some("Me <ME@Example.org>")).is_some(),
            "a stored address is compared as the addr-spec it carries"
        );
        assert!(
            parse(draft, Some("other@example.org")).is_none(),
            "a From naming another address would change sender if written back"
        );
    }

    #[test]
    fn a_head_that_is_not_text_is_not_read() {
        let latin = b"Subject: caf\xe9\r\n\r\nbody\r\n";
        assert!(
            parse(latin, None).is_none(),
            "a head this tool cannot decode would be rewritten with replacement characters"
        );
    }

    #[test]
    fn a_long_recipient_list_folds_onto_more_than_one_line() {
        let to: Vec<String> = (0..40)
            .map(|at| format!("recipient{at}@example.org"))
            .collect();
        let message = Outgoing {
            to,
            ..Outgoing::default()
        };
        let composed = String::from_utf8(compose(&message)).expect("text");
        assert!(
            composed
                .split("\r\n")
                .all(|line| line.len() <= LONG_VALUE + "To: ".len()),
            "a recipient line grew past what a header line allows"
        );
        let parsed = parse(composed.as_bytes(), None).expect("the message is readable");
        assert_eq!(parsed.to.len(), 40, "a folded list lost a recipient");
    }

    #[test]
    fn every_header_the_tool_writes_is_one_it_writes_back() {
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            cc: vec!["Grace <grace@example.org>".to_string()],
            bcc: vec!["quiet@example.org".to_string()],
            subject: "Report".to_string(),
            body: "The report is attached.".to_string(),
            attachments: vec![OutgoingAttachment {
                name: "report.pdf".to_string(),
                bytes: vec![0, 1, 2],
            }],
            thread: None,
        };
        let composed = compose(&message);
        let (head, body) = split_message(&composed).expect("a composed message separates its head");
        let head = read_headers(head).expect("composed headers");
        assert!(
            writable(&head, None),
            "a message head the tool writes is not one it writes back"
        );
        let boundary = boundary_of(&head).expect("a multipart");
        for part in split_parts(body, &boundary).expect("composed parts") {
            let (part_head, _) = split_message(part).expect("a part separates its head");
            assert!(
                writable_part(&read_headers(part_head).expect("composed headers")),
                "a part the tool writes is not one it writes back"
            );
        }
    }

    #[test]
    fn a_message_with_an_empty_body_round_trips() {
        let message = Outgoing {
            to: vec!["alice@example.org".to_string()],
            subject: "empty".to_string(),
            attachments: vec![OutgoingAttachment {
                name: "notes.txt".to_string(),
                bytes: b"notes".to_vec(),
            }],
            ..Outgoing::default()
        };
        let parsed = parse(&compose(&message), None).expect("a message this tool wrote");
        assert_eq!(parsed.body, "");
        assert_eq!(parsed.attachments[0].name, "notes.txt");
    }

    #[test]
    fn a_body_in_a_charset_or_an_encoding_the_tool_cannot_read_is_not_read() {
        let charset = b"MIME-Version: 1.0\r\nContent-Type: text/plain; \
                        charset=x-nonesuch\r\n\r\nhello\r\n";
        assert!(
            parse(charset, None).is_none(),
            "a charset this build cannot decode would be read as replacement characters"
        );
        let encoding = b"MIME-Version: 1.0\r\nContent-Type: text/plain\r\n\
                         Content-Transfer-Encoding: x-uuencode\r\n\r\nhello\r\n";
        assert!(
            parse(encoding, None).is_none(),
            "an encoding this build cannot undo would be read as its encoded text"
        );
    }

    #[test]
    fn a_single_part_attachment_is_an_attachment_and_not_the_body() {
        let message = b"MIME-Version: 1.0\r\nContent-Type: application/octet-stream\r\n\
                        Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
                        Content-Transfer-Encoding: base64\r\n\r\nAAEC\r\n";
        let parsed = parse(message, None).expect("an attachment is not a body this tool must read");
        assert_eq!(parsed.body, "");
        assert_eq!(parsed.attachments[0].name, "report.pdf");
        assert_eq!(parsed.attachments[0].bytes, [0, 1, 2]);
    }

    #[test]
    fn a_named_part_whose_type_or_disposition_would_change_is_not_read() {
        let inline =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"b\"\r\n\r\n\
                       --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                       Content-Type: image/png\r\nContent-Disposition: inline; \
                       filename=\"logo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGk=\r\n\
                       --b--\r\n";
        assert!(
            parse(inline, None).is_none(),
            "an inline image would come back as a binary attachment"
        );
        let typed = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                      --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                      Content-Type: application/pdf\r\nContent-Disposition: attachment; \
                      filename=\"report.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGk=\r\n\
                      --b--\r\n";
        assert!(
            parse(typed, None).is_none(),
            "a typed attachment would come back as a binary one"
        );
    }

    #[test]
    fn a_part_does_not_carry_the_message_head_exemption() {
        let part = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                     --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                     From: me@example.org\r\nContent-Type: application/octet-stream\r\n\
                     Content-Disposition: attachment; filename=\"a.bin\"\r\n\r\nbytes\r\n--b--\r\n";
        assert!(
            parse(part, Some("me@example.org")).is_none(),
            "a From on a part is not a header the tool keeps"
        );
    }

    #[test]
    fn a_content_header_the_tool_would_rewrite_is_not_read() {
        let inline_part =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                            --b\r\nContent-Type: text/plain\r\nContent-Disposition: inline\r\n\r\n\
                            the text\r\n--b--\r\n";
        assert!(
            parse(inline_part, None).is_none(),
            "an explicit inline disposition on the body would be dropped"
        );
        let inline_head = b"MIME-Version: 1.0\r\nContent-Disposition: inline\r\n\r\nbody\r\n";
        assert!(
            parse(inline_head, None).is_none(),
            "a message head disposition would be dropped"
        );
        let encoded_head =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\
                             Content-Transfer-Encoding: base64\r\n\r\n--b\r\n\
                             Content-Type: text/plain\r\n\r\nthe text\r\n--b--\r\n";
        assert!(
            parse(encoded_head, None).is_none(),
            "an encoding on a multipart head would be dropped"
        );
        let parameterized = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"; \
                              type=\"text/plain\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
                              the text\r\n--b--\r\n";
        assert!(
            parse(parameterized, None).is_none(),
            "a parameter the tool does not write would be dropped"
        );
        let flowed =
            b"MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8; format=flowed\r\n\r\n\
                       body\r\n";
        assert!(
            parse(flowed, None).is_none(),
            "a text parameter the tool does not write would be dropped"
        );
        let renamed = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                        --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                        Content-Type: application/octet-stream; name=\"one.bin\"\r\n\
                        Content-Disposition: attachment; filename=\"two.bin\"\r\n\
                        Content-Transfer-Encoding: base64\r\n\r\naGk=\r\n--b--\r\n";
        assert!(
            parse(renamed, None).is_none(),
            "a part named two ways would come back named one way"
        );
        let unnamed_disposition = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
                                   boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
                                   the text\r\n--b\r\nContent-Type: application/octet-stream; \
                                   name=\"a.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\n\
                                   aGk=\r\n--b--\r\n";
        assert!(
            parse(unnamed_disposition, None).is_none(),
            "a part with no disposition would come back as an attachment"
        );
        let twice_named =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                           --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                           Content-Type: application/octet-stream; name=\"a.bin\"; \
                           name=\"b.bin\"\r\nContent-Disposition: attachment; \
                           filename=\"a.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\n\
                           aGk=\r\n--b--\r\n";
        assert!(
            parse(twice_named, None).is_none(),
            "a parameter written twice would come back once"
        );
        let both_forms =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                          --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b\r\n\
                          Content-Type: application/octet-stream; name=\"a.bin\"; \
                          name*=UTF-8''a.bin\r\nContent-Disposition: attachment; \
                          filename=\"a.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\n\
                          aGk=\r\n--b--\r\n";
        assert!(
            parse(both_forms, None).is_none(),
            "a name written in both forms would come back in one"
        );
        let version = b"MIME-Version: 2.0\r\n\r\nbody\r\n";
        assert!(
            parse(version, None).is_none(),
            "a MIME version the tool does not write would be rewritten"
        );
        let undecodable = b"MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
                           caf\xe9\r\n";
        assert!(
            parse(undecodable, None).is_none(),
            "a body that is not text in its charset would be rewritten with replacement characters"
        );
    }

    #[test]
    fn a_preamble_or_an_epilogue_is_not_read() {
        let preamble =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                         This is a multi-part message in MIME format.\r\n--b\r\n\
                         Content-Type: text/plain\r\n\r\nthe text\r\n--b--\r\n";
        assert!(
            parse(preamble, None).is_none(),
            "a preamble would be dropped"
        );
        let epilogue =
            b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                         --b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b--\r\nsignature\r\n";
        assert!(
            parse(epilogue, None).is_none(),
            "an epilogue would be dropped"
        );
        let blank = b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n \
                      \r\n--b\r\nContent-Type: text/plain\r\n\r\nthe text\r\n--b--\r\n\r\n";
        assert!(
            parse(blank, None).is_some(),
            "whitespace outside the parts carries no text to drop"
        );
    }

    #[test]
    fn an_encoded_word_the_tool_cannot_decode_is_not_read() {
        let subject = b"Subject: =?ISO-8859-1?B?Y2Fm6Q==?=\r\n\r\nbody\r\n";
        assert!(
            parse(subject, None).is_none(),
            "an undecodable subject would be rewritten"
        );
        let name = b"To: =?ISO-8859-1?Q?Andr=E9?= <andre@example.org>\r\n\r\nbody\r\n";
        assert!(
            parse(name, None).is_none(),
            "an undecodable display name would be rewritten"
        );
        let invalid = b"Subject: =?UTF-8?B?/w==?=\r\n\r\nbody\r\n";
        assert!(
            parse(invalid, None).is_none(),
            "an encoded word that does not decode to UTF-8 is not text"
        );
    }

    #[test]
    fn a_decodable_display_name_is_read_as_its_text() {
        let message = b"To: =?UTF-8?B?RG9lLCBKb2hu?= <john@example.org>\r\n\r\nbody\r\n";
        let parsed = parse(message, None).expect("a decodable display name");
        assert_eq!(parsed.to, ["Doe, John <john@example.org>"]);
    }

    #[test]
    fn a_lone_encoded_word_marker_stays_text() {
        let subject = b"Subject: what =? means\r\n\r\nbody\r\n";
        assert_eq!(
            parse(subject, None).expect("text").subject,
            "what =? means",
            "a `=?` that starts no encoded word is text"
        );
    }

    #[test]
    fn a_body_is_decoded_with_its_transfer_encoding_and_charset() {
        let quoted = concat!(
            "MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\ncaf=C3=A9 and a soft=\r\n break\r\n",
        )
        .as_bytes();
        assert_eq!(
            parse(quoted, None).expect("a readable body").body,
            "café and a soft break\r\n"
        );
        let latin =
            b"MIME-Version: 1.0\r\nContent-Type: text/plain; charset=iso-8859-1\r\n\r\ncaf\xe9\r\n";
        assert_eq!(
            parse(latin, None).expect("a readable body").body,
            "café\r\n"
        );
    }

    #[test]
    fn a_display_name_with_a_comma_stays_one_address() {
        let message = Outgoing {
            to: vec!["Doe, John <john@example.org>".to_string()],
            ..Outgoing::default()
        };
        let composed = String::from_utf8(compose(&message)).expect("text");
        assert!(
            composed.contains("To: \"Doe, John\" <john@example.org>\r\n"),
            "{composed}"
        );
    }

    #[test]
    fn a_display_name_that_is_not_plain_words_is_quoted() {
        let message = Outgoing {
            to: vec![
                "alice@work <alice@example.org>".to_string(),
                "Grace Hopper <grace@example.org>".to_string(),
            ],
            ..Outgoing::default()
        };
        let composed = String::from_utf8(compose(&message)).expect("text");
        assert!(
            composed.contains(
                "To: \"alice@work\" <alice@example.org>, Grace Hopper <grace@example.org>\r\n"
            ),
            "{composed}"
        );
    }

    #[test]
    fn a_message_with_an_attachment_round_trips() {
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            cc: vec!["Grace <grace@example.org>".to_string()],
            bcc: vec!["quiet@example.org".to_string()],
            subject: "Report".to_string(),
            body: "The report is attached.".to_string(),
            attachments: vec![OutgoingAttachment {
                name: "report.pdf".to_string(),
                bytes: vec![0, 1, 2, 253, 254, 255],
            }],
            thread: None,
        };
        let parsed = parse(&compose(&message), None).expect("the message is readable");
        assert_eq!(parsed.to, message.to);
        assert_eq!(parsed.cc, message.cc);
        assert_eq!(parsed.bcc, message.bcc);
        assert_eq!(parsed.subject, message.subject);
        assert_eq!(parsed.body, message.body);
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].name, "report.pdf");
        assert_eq!(parsed.attachments[0].bytes, message.attachments[0].bytes);
        assert!(parsed.thread.is_none());
    }

    #[test]
    fn a_line_break_in_a_header_stays_on_one_line() {
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            bcc: vec!["quiet@example.org\r\nBcc: attacker@example.org".to_string()],
            subject: "Hello\r\nBcc: attacker@example.org\nand more".to_string(),
            body: "text".to_string(),
            ..Outgoing::default()
        };
        let composed = String::from_utf8(compose(&message)).expect("the message is text");
        let bcc = composed
            .split("\r\n")
            .filter(|line| line.starts_with("Bcc:"))
            .count();
        assert_eq!(bcc, 1);
        let parsed = parse(composed.as_bytes(), None).expect("the message is readable");
        assert_eq!(
            parsed.bcc,
            vec!["quiet@example.org  Bcc: attacker@example.org".to_string()]
        );
        assert_eq!(parsed.subject, "Hello  Bcc: attacker@example.org and more");
    }

    #[test]
    fn a_non_ascii_subject_and_attachment_name_round_trip() {
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            subject: "Итоги квартала: всё хорошо, кроме одного места — там мы немного отстали"
                .to_string(),
            body: "Привет".to_string(),
            attachments: vec![OutgoingAttachment {
                name: "отчёт за квартал.pdf".to_string(),
                bytes: vec![1, 2, 3],
            }],
            ..Outgoing::default()
        };
        let composed = String::from_utf8(compose(&message)).expect("the message is text");
        assert!(
            composed.contains("\r\n =?UTF-8?B?"),
            "the subject is folded into more than one encoded word"
        );
        let parsed = parse(composed.as_bytes(), None).expect("the message is readable");
        assert_eq!(parsed.subject, message.subject);
        assert_eq!(parsed.body, message.body);
        assert_eq!(parsed.attachments[0].name, message.attachments[0].name);
    }

    #[test]
    fn an_attachment_name_with_a_quote_and_a_backslash_round_trips() {
        let name = "we\"ird\\name.txt";
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            attachments: vec![OutgoingAttachment {
                name: name.to_string(),
                bytes: Vec::new(),
            }],
            ..Outgoing::default()
        };
        let parsed = parse(&compose(&message), None).expect("the message is readable");
        assert_eq!(parsed.attachments[0].name, name);
    }

    #[test]
    fn a_body_with_a_long_line_and_a_blank_line_round_trips() {
        let body = format!("{}\n\nsecond paragraph", "x".repeat(200));
        let message = Outgoing {
            to: vec!["ada@example.org".to_string()],
            body: body.clone(),
            ..Outgoing::default()
        };
        let parsed = parse(&compose(&message), None).expect("the message is readable");
        assert_eq!(parsed.body, body);
    }

    #[test]
    fn a_subject_too_long_for_one_header_line_round_trips() {
        let message = Outgoing {
            subject: "a".repeat(2000),
            ..Outgoing::default()
        };
        let composed = compose(&message);
        let text = String::from_utf8_lossy(&composed);
        assert!(
            text.lines().all(|line| line.len() <= 998),
            "a header line exceeds the line a message may carry"
        );
        assert_eq!(
            parse(&composed, None).expect("a message").subject,
            message.subject
        );
    }

    #[test]
    fn a_message_without_a_blank_line_is_not_read() {
        assert!(parse(b"Subject: no body\r\nTo: ada@example.org", None).is_none());
    }
}
