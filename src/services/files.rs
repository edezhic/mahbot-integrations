//! Writing a produced file into the directory the host named, and reading a file the caller named
//! inside it.
//!
//! A name is the package's own making, derived from the attachment's name where there is one and
//! made unique within the directory, so concurrent calls never collide and a name from a message
//! never becomes a path.
//!
//! A file the caller sends is named inside that directory: by an absolute path inside it, or by a
//! path relative to it. Nothing outside it is read, a symlink in any part of the path is refused,
//! and so is anything that is not a regular file.

use crate::services::defuse::disguises;
use anyhow::Context as _;
use std::path::{Component, Path, PathBuf};
use tokio::io::AsyncWriteExt as _;

const MAX_STEM_BYTES: usize = 80;
const MAX_ATTEMPTS: u32 = 1000;

/// Write `bytes` under `dir` with a name derived from `name`, unique within the directory, and
/// return the absolute path written.
pub(crate) async fn write_unique(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    let dir = checked_dir(dir).await?;
    let (stem, extension) = split_name(&safe_name(name));
    for attempt in 1..=MAX_ATTEMPTS {
        let file_name = if attempt == 1 {
            format!("{stem}{extension}")
        } else {
            format!("{stem}-{attempt}{extension}")
        };
        let path = dir.join(file_name);
        let opened = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await;
        match opened {
            Ok(mut file) => {
                let written = async {
                    file.write_all(bytes).await.with_context(|| {
                        format!("the file {} cannot be written", path.display())
                    })?;
                    file.flush().await?;
                    Ok(())
                };
                if let Err(error) = written.await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("the file {} cannot be created", path.display()));
            }
        }
    }
    anyhow::bail!("the output directory has no free name for {stem}{extension}")
}

/// The `[FILE:…]` form a produced file is handed over in.
///
/// A path the marker cannot carry — one with a closing bracket, a line break or bytes that are not
/// UTF-8 — is refused rather than handed over as something the host cannot parse.
pub(crate) fn marker(path: &Path) -> anyhow::Result<String> {
    let shown = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("the file path is not valid UTF-8"))?;
    if shown.contains([']', '\r', '\n']) {
        anyhow::bail!(
            "the file path {shown:?} cannot be handed over: it contains a closing bracket or a line break"
        );
    }
    Ok(format!("[FILE:{shown}]"))
}

/// The directory files are written into and read from, refused when it is a symlink or not a
/// directory. The directory is absolute.
async fn checked_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    let metadata = tokio::fs::symlink_metadata(dir)
        .await
        .with_context(|| format!("The host's directory {} is not readable", dir.display()))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!("The host's directory {} is a symlink", dir.display());
    }
    if !metadata.is_dir() {
        anyhow::bail!("The host's directory {} is not a directory", dir.display());
    }
    Ok(dir.to_path_buf())
}

/// A byte count as a person reads it: megabytes to one decimal place, or bytes below one megabyte.
pub(crate) fn bytes_label(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes < MIB {
        return format!("{bytes} bytes");
    }
    let mut whole = bytes / MIB;
    let mut tenths = (bytes % MIB * 10 + MIB / 2) / MIB;
    if tenths == 10 {
        whole += 1;
        tenths = 0;
    }
    if tenths == 0 {
        format!("{whole} MB")
    } else {
        format!("{whole}.{tenths} MB")
    }
}

/// The bytes of the file `name` names inside `dir`, with the file's own name, or the answer that
/// refuses it.
///
/// `name` is an absolute path inside `dir` or a path relative to it. A path that resolves outside,
/// a symlink in any part of it, and anything that is not a regular file are refused. `limit` is the
/// largest message the provider accepts and `used` the bytes of it the files already read take; a
/// file whose bytes cannot fit in what is left of that message, once base64 encoded, is refused
/// before it is read. The provider's limit covers the whole message, so a file that passes this
/// check may still be refused with the limit the provider states. The checks and the read are
/// separate steps, so a file replaced between them is read as it is then.
pub(crate) async fn read_inside(
    dir: &Path,
    name: &str,
    limit: Option<u64>,
    used: u64,
) -> anyhow::Result<(String, Vec<u8>)> {
    let dir = normalize(&checked_dir(dir).await?);
    let named = Path::new(name);
    let candidate = normalize(&if named.is_absolute() {
        named.to_path_buf()
    } else {
        dir.join(named)
    });
    let Ok(inside) = candidate.strip_prefix(&dir) else {
        anyhow::bail!(
            "The file {} is not inside the host's directory.",
            shown(name)
        );
    };
    let parts: Vec<&std::ffi::OsStr> = inside.iter().collect();
    let Some((file_name, parents)) = parts.split_last() else {
        anyhow::bail!("The file {} is not a regular file.", shown(name));
    };
    let mut path = dir.clone();
    for parent in parents {
        path.push(parent);
        match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                anyhow::bail!(
                    "The file {} is not inside a directory of the host's directory.",
                    shown(name)
                );
            }
            Err(_) => return Err(unreadable(name)),
        }
    }
    path.push(file_name);
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| unreadable(name))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "The file {} is a symlink; a file to send is a regular file inside the host's directory.",
            shown(name)
        );
    }
    if !metadata.is_file() {
        anyhow::bail!("The file {} is not a regular file.", shown(name));
    }
    // Base64 grows a file by a third, so a file this size cannot fit in what is left of a message
    // of `limit` bytes.
    if let Some(limit) = limit
        && !fits(used.saturating_add(metadata.len()), limit)
    {
        anyhow::bail!(
            "The file {} cannot fit in the {} message the provider accepts.",
            shown(name),
            bytes_label(limit)
        );
    }
    let bytes = tokio::fs::read(&path).await.map_err(|_| unreadable(name))?;
    let file_name = file_name.to_string_lossy().into_owned();
    Ok((file_name, bytes))
}

/// Whether `bytes` fit in a message of `limit` bytes once base64 has grown them by a third.
fn fits(bytes: u64, limit: u64) -> bool {
    bytes.saturating_mul(4) / 3 <= limit
}

fn unreadable(name: &str) -> anyhow::Error {
    anyhow::anyhow!("The file {} cannot be read.", shown(name))
}

/// The name as the answer shows it, with a line break or a marker bracket made inert.
fn shown(name: &str) -> String {
    super::defuse::defuse_line(name)
}

/// `path` with its `.` and `..` components resolved without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control()
                || disguises(c)
                || matches!(
                    c,
                    '/' | '\\' | '[' | ']' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .trim();
    if trimmed.is_empty() {
        return "attachment".to_string();
    }
    let stem = trimmed
        .rsplit_once('.')
        .map_or(trimmed, |(stem, _)| stem)
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn split_name(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty()
                && !extension.is_empty()
                && extension.len() <= 8
                && extension.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            (
                super::text::truncate_bytes(stem, MAX_STEM_BYTES).to_string(),
                format!(".{extension}"),
            )
        }
        _ => (
            super::text::truncate_bytes(name, MAX_STEM_BYTES).to_string(),
            String::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{bytes_label, marker, safe_name, split_name, write_unique};
    use std::path::Path;

    #[test]
    fn a_byte_count_reads_as_a_person_says_it() {
        assert_eq!(bytes_label(512), "512 bytes");
        assert_eq!(bytes_label(35 * 1024 * 1024), "35 MB");
        assert_eq!(bytes_label(35_840_000), "34.2 MB");
    }

    #[test]
    fn a_path_the_marker_cannot_carry_is_refused() {
        assert_eq!(
            marker(Path::new("/tmp/out/report.pdf")).expect("a plain path"),
            "[FILE:/tmp/out/report.pdf]"
        );
        assert_eq!(
            marker(Path::new("/tmp/out[1/report.pdf")).expect("an opening bracket is allowed"),
            "[FILE:/tmp/out[1/report.pdf]"
        );
        assert!(marker(Path::new("/tmp/out]/report.pdf")).is_err());
        assert!(marker(Path::new("/tmp/out\n/report.pdf")).is_err());
    }

    #[test]
    fn a_name_from_a_message_never_becomes_a_path() {
        assert_eq!(safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_name("..[FILE:/x]"), "_FILE__x_");
        assert_eq!(safe_name("   "), "attachment");
    }

    #[test]
    fn a_name_cannot_read_as_a_different_name() {
        assert_eq!(safe_name("photo\u{202E}gpj.exe"), "photo_gpj.exe");
        assert_eq!(safe_name("re\u{200B}port.pdf"), "re_port.pdf");
    }

    #[test]
    fn an_extension_survives_and_a_bare_stem_does_not() {
        assert_eq!(
            split_name("report.pdf"),
            ("report".to_string(), ".pdf".to_string())
        );
        assert_eq!(
            split_name("archive.tar.gz"),
            ("archive.tar".to_string(), ".gz".to_string())
        );
    }

    #[tokio::test]
    async fn a_second_write_of_the_same_name_gets_its_own_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let first = write_unique(dir.path(), "note.txt", b"one")
            .await
            .expect("the first file");
        let second = write_unique(dir.path(), "note.txt", b"two")
            .await
            .expect("the second file");
        assert_eq!(first.file_name().unwrap(), "note.txt");
        assert_eq!(second.file_name().unwrap(), "note-2.txt");
        assert_eq!(tokio::fs::read(&second).await.unwrap(), b"two");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_directory_is_refused() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let refused = write_unique(&link, "note.txt", b"x").await;
        assert!(refused.is_err());
    }
}
