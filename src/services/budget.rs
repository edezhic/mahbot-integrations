//! Keeping one answer inside the host's byte budget.
//!
//! An answer that would exceed the budget is excerpted and the whole of it is written to a
//! plain-text file in the output directory, handed over as `[FILE:<path>]`. When the budget cannot
//! hold the notice and the reference, the answer carries the reference alone; when it cannot hold
//! even that, the whole answer cannot be delivered.

use std::path::Path;

const NOTICE: &str = "\n\nThe full answer is attached.\n";

/// The answer to one call, no longer than `budget` bytes.
pub(crate) async fn within_budget(
    output: &Path,
    name: &str,
    body: &str,
    budget: usize,
) -> anyhow::Result<String> {
    if body.len() <= budget {
        return Ok(body.to_string());
    }
    let path = super::files::write_unique(output, name, body.as_bytes()).await?;
    let reference = match super::files::marker(&path) {
        Ok(reference) => reference,
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };
    if reference.len() > budget {
        let _ = tokio::fs::remove_file(&path).await;
        anyhow::bail!("the answer budget of {budget} bytes cannot hold a file reference");
    }
    let room = budget.saturating_sub(reference.len() + NOTICE.len());
    if room == 0 {
        return Ok(reference);
    }
    let excerpt = super::text::truncate_bytes(body.trim_end(), room).trim_end();
    Ok(format!("{excerpt}{NOTICE}{reference}"))
}

#[cfg(test)]
mod tests {
    use super::within_budget;

    #[tokio::test]
    async fn a_short_answer_is_returned_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let answer = within_budget(dir.path(), "answer.txt", "short", 100)
            .await
            .unwrap();
        assert_eq!(answer, "short");
    }

    #[tokio::test]
    async fn a_long_answer_is_excerpted_and_offered_as_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(1000);
        let answer = within_budget(dir.path(), "answer.txt", &body, 200)
            .await
            .unwrap();
        assert!(answer.len() <= 200);
        assert!(answer.contains("[FILE:"));
        let reference = answer
            .rsplit_once("[FILE:")
            .map(|(_, rest)| rest.trim_end_matches(']'))
            .unwrap();
        let saved = tokio::fs::read_to_string(reference).await.unwrap();
        assert_eq!(saved, body);
    }

    #[tokio::test]
    async fn a_budget_that_holds_only_the_reference_carries_only_the_reference() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(1000);
        let roomy = within_budget(dir.path(), "answer.txt", &body, 200)
            .await
            .unwrap();
        let reference_len = roomy.len() - roomy.rfind("[FILE:").unwrap();
        let answer = within_budget(dir.path(), "answer.txt", &body, reference_len + 8)
            .await
            .unwrap();
        assert!(answer.starts_with("[FILE:"));
        assert!(!answer.contains("attached"));
    }

    #[tokio::test]
    async fn a_budget_that_cannot_hold_the_reference_fails_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let refused = within_budget(dir.path(), "answer.txt", &"x".repeat(1000), 8).await;
        assert!(refused.is_err());
        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none());
    }
}
