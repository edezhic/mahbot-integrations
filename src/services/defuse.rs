//! Making text that came out of a message inert.
//!
//! The marker forms the host acts on are listed once in the README.

const URI_PREFIX: &str = "mahbot-file:";
const URI_REPLACEMENT: &str = "mahbot_file:";

/// Whether `ch` reorders or disguises text: the bidi embeddings, overrides, isolates and marks, the
/// line and paragraph separators, and the characters that render as nothing — a zero-width space, a
/// word joiner and a byte-order mark. Zero-width joiners and soft hyphens are typography and stay.
/// The set is closed: no other character is neutralized.
pub(crate) fn disguises(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{FEFF}'
    )
}

/// Make text from a message inert: no bracketed form survives as a marker, the host's file URI no
/// longer names one, no character that reorders or disguises text survives, and a control character
/// other than a line break becomes `_`.
pub(crate) fn defuse(text: &str) -> String {
    inert(text, true)
}

/// [`defuse`] for a value that must occupy one line: its line breaks become `_`.
pub(crate) fn defuse_line(text: &str) -> String {
    inert(text, false)
}

fn inert(text: &str, keep_lines: bool) -> String {
    let normalized;
    let text = if text.contains('\r') {
        normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        normalized.as_str()
    } else {
        text
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        if rest.len() >= URI_PREFIX.len()
            && rest.as_bytes()[..URI_PREFIX.len()].eq_ignore_ascii_case(URI_PREFIX.as_bytes())
        {
            out.push_str(URI_REPLACEMENT);
            rest = &rest[URI_PREFIX.len()..];
            continue;
        }
        match ch {
            '[' => out.push('('),
            ']' => out.push(')'),
            '\n' if keep_lines => out.push('\n'),
            _ if ch.is_control() || disguises(ch) => out.push('_'),
            _ => out.push(ch),
        }
        rest = &rest[ch.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{defuse, defuse_line};

    #[test]
    fn bracketed_markers_lose_their_brackets() {
        assert_eq!(
            defuse("[IMAGE:a.png] [FILE:/tmp/x] [Saved image: y]"),
            "(IMAGE:a.png) (FILE:/tmp/x) (Saved image: y)"
        );
    }

    #[test]
    fn a_markdown_picture_is_no_longer_a_picture() {
        assert_eq!(defuse("![alt](https://x/y.png)"), "!(alt)(https://x/y.png)");
        assert_eq!(defuse("![](https://x/y.png)"), "!()(https://x/y.png)");
    }

    #[test]
    fn the_file_uri_no_longer_names_a_file() {
        assert_eq!(
            defuse("open mahbot-file:/tmp/x now"),
            "open mahbot_file:/tmp/x now"
        );
        assert_eq!(defuse("MAHBOT-FILE:/tmp/x"), "mahbot_file:/tmp/x");
    }

    #[test]
    fn ordinary_text_is_unchanged() {
        assert_eq!(defuse("hello, world"), "hello, world");
        assert_eq!(defuse("two\nlines"), "two\nlines");
        assert_eq!(defuse("two\r\nlines"), "two\nlines");
        assert_eq!(defuse("two\rlines"), "two\nlines");
    }

    #[test]
    fn a_character_that_reorders_text_does_not_survive() {
        assert_eq!(defuse("photo\u{202E}gpj.exe"), "photo_gpj.exe");
        assert_eq!(defuse("\u{2066}left\u{2069}"), "_left_");
        assert_eq!(defuse_line("one\u{2028}two"), "one_two");
    }

    #[test]
    fn a_character_that_renders_as_nothing_does_not_survive() {
        assert_eq!(defuse("re\u{200B}port"), "re_port");
        assert_eq!(defuse("word\u{2060}joiner"), "word_joiner");
        assert_eq!(defuse("\u{FEFF}bom"), "_bom");
    }

    #[test]
    fn typography_is_not_disguise() {
        assert_eq!(defuse("می\u{200C}خواهم"), "می\u{200C}خواهم");
        assert_eq!(defuse("👩\u{200D}💻"), "👩\u{200D}💻");
        assert_eq!(defuse("soft\u{AD}hyphen"), "soft\u{AD}hyphen");
    }

    #[test]
    fn a_control_character_cannot_add_a_line() {
        assert_eq!(defuse_line("evil\nFrom: x"), "evil_From: x");
        assert_eq!(defuse_line("evil\r\nFrom: x"), "evil_From: x");
        assert_eq!(defuse("tab\there"), "tab_here");
        assert_eq!(defuse("bell\u{7}here"), "bell_here");
    }
}
