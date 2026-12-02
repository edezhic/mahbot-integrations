//! Writing a produced file into the directory the host named.
//!
//! A name is the package's own making, derived from the attachment's name where there is one and
//! made unique within the directory, so concurrent calls never collide and a name from a message
//! never becomes a path.

use crate::services::defuse::disguises;
use anyhow::Context as _;
use std::path::{Path, PathBuf};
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

/// The directory files are written into, refused when it is a symlink or not a directory. The
/// directory is absolute.
async fn checked_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    let metadata = tokio::fs::symlink_metadata(dir)
        .await
        .with_context(|| format!("the output directory {} is not readable", dir.display()))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!("the output directory {} is a symlink", dir.display());
    }
    if !metadata.is_dir() {
        anyhow::bail!("the output directory {} is not a directory", dir.display());
    }
    Ok(dir.to_path_buf())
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
    use super::{marker, safe_name, split_name, write_unique};
    use std::path::Path;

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
