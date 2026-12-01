//! Bounded GitHub checks and a complete, commit-pinned text diff for review.

use super::{valid_commit, GitHubClient, Repo};
use anyhow::{ensure, Context, Result};
use reqwest::{header::ACCEPT, StatusCode};
use serde::Deserialize;
use std::fmt::Write;

const MAX_FILES: u64 = 8;
const MAX_CHECKS: usize = 40;
const MAX_DIFF_BYTES: usize = 18 * 1024;
const MAX_DIFF_LINES: usize = 180;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct DiffTotals {
    pub(super) files: u64,
    pub(super) added: u64,
    pub(super) removed: u64,
}

#[derive(PartialEq, Eq)]
pub(super) struct ReviewSnapshot {
    runs: Vec<CheckRun>,
    statuses: Vec<CommitStatus>,
    diff: String,
}

impl ReviewSnapshot {
    pub(super) fn preview(&self) -> String {
        let mut text = String::from("GitHub checks for the reviewed head\n");
        if self.runs.is_empty() && self.statuses.is_empty() {
            text.push_str("No GitHub checks reported.\n");
        }
        for check in &self.runs {
            if let Some(app) = &check.app {
                let _ = write!(text, "{} / ", printable(&app.slug));
            }
            let _ = write!(
                text,
                "{}  {}",
                printable(&check.name),
                printable(&check.status)
            );
            if let Some(conclusion) = &check.conclusion {
                let _ = write!(text, " / {}", printable(conclusion));
            }
            text.push('\n');
        }
        for status in &self.statuses {
            let _ = writeln!(
                text,
                "{}  {}",
                printable(&status.context),
                printable(&status.state)
            );
        }
        let _ = write!(text, "\nFinal diff\n{}", printable(&self.diff));
        text
    }

    pub(super) fn ensure_mergeable(&self) -> Result<()> {
        ensure!(
            self.runs.iter().all(CheckRun::passed)
                && self.statuses.iter().all(|status| status.state == "success"),
            "A GitHub check is pending or did not pass. Wait for the checks to finish successfully before merging."
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct RunPage {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct CheckRun {
    id: u64,
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    app: Option<CheckApp>,
}

impl CheckRun {
    fn passed(&self) -> bool {
        self.status == "completed"
            && matches!(
                self.conclusion.as_deref(),
                Some("success" | "neutral" | "skipped")
            )
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct CheckApp {
    id: u64,
    slug: String,
}

#[derive(Deserialize)]
struct StatusPage {
    sha: String,
    total_count: usize,
    statuses: Vec<CommitStatus>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct CommitStatus {
    id: u64,
    context: String,
    state: String,
}

pub(super) fn snapshot(
    client: &GitHubClient,
    repository: &Repo,
    head_sha: &str,
    base_sha: &str,
    expected: DiffTotals,
) -> Result<ReviewSnapshot> {
    ensure!(
        valid_commit(head_sha) && valid_commit(base_sha) && head_sha != base_sha,
        "GitHub review needs distinct valid head and base commits."
    );
    ensure!(
        (1..=MAX_FILES).contains(&expected.files)
            && expected.added.saturating_add(expected.removed) <= MAX_DIFF_LINES as u64,
        "The pull request exceeds the bounded diff review."
    );
    let (runs, statuses) = checks(client, repository, head_sha)?;
    let comparison = format!("{base_sha}...{head_sha}");
    let diff = read_diff(client, repository, &comparison)?;
    validate_diff(&diff, expected)?;
    Ok(ReviewSnapshot {
        runs,
        statuses,
        diff,
    })
}

fn checks(
    client: &GitHubClient,
    repository: &Repo,
    head: &str,
) -> Result<(Vec<CheckRun>, Vec<CommitStatus>)> {
    // A response with more items than we can display is never eligible for an
    // approval. Request one extra item and compare the reported total as well.
    let per_page = (MAX_CHECKS + 1).to_string();
    let mut runs_url = client.repo_route(repository, ["commits", head, "check-runs"])?;
    runs_url
        .query_pairs_mut()
        .append_pair("filter", "latest")
        .append_pair("per_page", &per_page);
    let mut runs: RunPage = client.get(runs_url)?;
    let mut statuses_url = client.repo_route(repository, ["commits", head, "status"])?;
    statuses_url
        .query_pairs_mut()
        .append_pair("per_page", &per_page);
    let mut statuses: StatusPage = client.get(statuses_url)?;
    ensure!(
        runs.total_count == runs.check_runs.len()
            && statuses.total_count == statuses.statuses.len()
            && runs.total_count.saturating_add(statuses.total_count) <= MAX_CHECKS,
        "GitHub returned too many checks or an incomplete check list."
    );
    ensure!(
        statuses.sha == head
            && runs.check_runs.iter().all(|check| {
                check.head_sha == head
                    && check.id > 0
                    && check_label(&check.name, 120)
                    && check_label(&check.status, 32)
                    && check
                        .conclusion
                        .as_deref()
                        .is_none_or(|label| check_label(label, 32))
                    && check
                        .app
                        .as_ref()
                        .is_none_or(|app| app.id > 0 && check_label(&app.slug, 60))
            })
            && statuses.statuses.iter().all(|status| {
                status.id > 0 && check_label(&status.context, 120) && check_label(&status.state, 32)
            }),
        "GitHub returned an invalid check result or a different commit."
    );
    runs.check_runs.sort_unstable_by_key(|check| check.id);
    statuses.statuses.sort_unstable_by_key(|status| status.id);
    ensure!(
        !runs
            .check_runs
            .windows(2)
            .any(|pair| pair[0].id == pair[1].id)
            && !statuses
                .statuses
                .windows(2)
                .any(|pair| pair[0].id == pair[1].id),
        "GitHub returned duplicate check results."
    );
    Ok((runs.check_runs, statuses.statuses))
}

fn check_label(text: &str, max_bytes: usize) -> bool {
    !text.is_empty() && text.len() <= max_bytes && !text.chars().any(char::is_control)
}

fn read_diff(client: &GitHubClient, repository: &Repo, comparison: &str) -> Result<String> {
    let url = client.repo_route(repository, ["compare", comparison])?;
    client.online(None, async {
        let mut response = client
            .client
            .get(url)
            .header(ACCEPT, "application/vnd.github.diff")
            .send()
            .await
            .context("Fetch the final GitHub comparison.")?;
        ensure!(
            response.status() == StatusCode::OK,
            "GitHub could not supply the final diff (HTTP {}).",
            response.status().as_u16()
        );
        ensure!(
            response
                .content_length()
                .is_none_or(|length| length <= MAX_DIFF_BYTES as u64),
            "The final diff is too large to review."
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Read the final GitHub comparison.")?
        {
            ensure!(
                chunk.len() <= MAX_DIFF_BYTES - bytes.len(),
                "The final diff is too large to review."
            );
            bytes.extend_from_slice(&chunk);
        }
        String::from_utf8(bytes).context("The final diff is not reviewable UTF-8 text.")
    })
}

fn validate_diff(diff: &str, expected: DiffTotals) -> Result<()> {
    ensure!(
        diff.ends_with('\n')
            && diff.lines().count() <= MAX_DIFF_LINES
            && printable(diff).len() <= MAX_DIFF_BYTES
            && !diff.contains('\0'),
        "The final diff is incomplete or too large to review."
    );
    let mut actual = DiffTotals::default();
    let mut paths = std::collections::HashSet::new();
    let mut in_file = false;
    let mut file_has_hunk = false;
    let mut hunk = None;
    let mut missing_newline_allowed = false;
    for line in diff.split_terminator('\n') {
        if let Some(paths_header) = line.strip_prefix("diff --git ") {
            ensure!(
                (!in_file || file_has_hunk) && hunk_done(hunk) && paths.insert(paths_header),
                "GitHub returned an incomplete or unsupported file diff."
            );
            actual.files += 1;
            in_file = true;
            file_has_hunk = false;
            hunk = None;
            missing_newline_allowed = false;
        } else if line.starts_with("@@ ") {
            ensure!(
                in_file && hunk_done(hunk),
                "GitHub returned an incomplete diff hunk."
            );
            hunk = Some(hunk_counts(line)?);
            file_has_hunk = true;
            missing_newline_allowed = false;
        } else if line == "\\ No newline at end of file" {
            ensure!(
                missing_newline_allowed,
                "GitHub returned unexpected diff metadata."
            );
            missing_newline_allowed = false;
        } else if let Some((old, new)) = hunk.as_mut() {
            let (uses_old, uses_new) = match line.as_bytes().first() {
                Some(b' ') => (true, true),
                Some(b'-') => {
                    actual.removed += 1;
                    (true, false)
                }
                Some(b'+') => {
                    actual.added += 1;
                    (false, true)
                }
                _ => anyhow::bail!("GitHub returned an unsupported diff line."),
            };
            ensure!(
                *old >= u64::from(uses_old) && *new >= u64::from(uses_new),
                "GitHub returned inconsistent diff counts."
            );
            *old -= u64::from(uses_old);
            *new -= u64::from(uses_new);
            missing_newline_allowed = true;
        } else {
            ensure!(
                in_file
                    && [
                        "index ",
                        "--- ",
                        "+++ ",
                        "new file mode ",
                        "deleted file mode ",
                        "old mode ",
                        "new mode ",
                        "similarity index ",
                        "dissimilarity index ",
                        "rename from ",
                        "rename to ",
                        "copy from ",
                        "copy to "
                    ]
                    .iter()
                    .any(|prefix| line.starts_with(prefix)),
                "GitHub returned a binary or unsupported file diff."
            );
        }
    }
    ensure!(
        file_has_hunk && hunk_done(hunk) && actual == expected,
        "The final diff does not match the pull request's complete change counts."
    );
    Ok(())
}

fn hunk_done(hunk: Option<(u64, u64)>) -> bool {
    matches!(hunk, None | Some((0, 0)))
}

fn hunk_counts(header: &str) -> Result<(u64, u64)> {
    let ranges = header
        .strip_prefix("@@ ")
        .and_then(|rest| rest.split_once(" @@"))
        .map(|(ranges, _)| ranges)
        .context("Invalid diff hunk header.")?;
    let (old, new) = ranges.split_once(' ').context("Missing diff hunk range.")?;
    let count = |range: &str, prefix| -> Result<u64> {
        let range = range
            .strip_prefix(prefix)
            .context("Invalid diff hunk range.")?;
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        ensure!(
            start.bytes().all(|byte| byte.is_ascii_digit())
                && count.bytes().all(|byte| byte.is_ascii_digit()),
            "Invalid diff hunk range."
        );
        let start = start
            .parse::<u64>()
            .context("Invalid diff starting line.")?;
        let count = count.parse::<u64>().context("Invalid diff line count.")?;
        ensure!(start != 0 || count == 0, "Invalid diff starting line.");
        Ok(count)
    };
    Ok((count(old, '-')?, count(new, '+')?))
}

fn printable(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if character == '\n'
            || character == ' '
            || (character.is_ascii_graphic() && character != '\\')
        {
            escaped.push(character);
        } else {
            escaped.extend(character.escape_default());
        }
    }
    escaped
}

#[cfg(test)]
pub(super) fn test_snapshot() -> ReviewSnapshot {
    ReviewSnapshot {
        runs: Vec::new(),
        statuses: Vec::new(),
        diff: "diff --git a/file.rs b/file.rs\n--- a/file.rs\n+++ b/file.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
        time::{Duration, Instant},
    };
    use url::Url;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const EXPECTED: DiffTotals = DiffTotals {
        files: 1,
        added: 1,
        removed: 1,
    };

    #[test]
    fn requires_every_file_and_hunk_line_for_a_reviewable_diff() {
        let snapshot = test_snapshot();
        assert!(validate_diff(&snapshot.diff, EXPECTED).is_ok());
        let truncated = snapshot.diff.strip_suffix("+new\n").unwrap();
        assert!(validate_diff(truncated, EXPECTED).is_err());
        let duplicate = snapshot.diff.repeat(2);
        assert!(validate_diff(
            &duplicate,
            DiffTotals {
                files: 2,
                added: 2,
                removed: 2
            }
        )
        .is_err());
        let binary =
            "diff --git a/image.png b/image.png\nBinary files a/image.png and b/image.png differ\n";
        assert!(validate_diff(
            binary,
            DiffTotals {
                files: 1,
                added: 0,
                removed: 0
            }
        )
        .is_err());
        assert_eq!(printable("+\tline\r\n"), "+\\tline\\r\n");
    }

    #[test]
    fn reviews_the_immutable_diff_and_denies_pending_and_failed_checks() {
        let (client, server) = mock_snapshot(
            json!({"total_count": 1, "check_runs": [{
                "id": 6, "name": "lint", "head_sha": HEAD, "status": "in_progress",
                "conclusion": null, "app": {"id": 1, "slug": "test-workflow"}
            }]}),
            json!({"sha": HEAD, "total_count": 1, "statuses": [{
                "id": 1, "context": "build", "state": "failure"
            }]}),
            true,
        );
        let review = snapshot(
            &client,
            &Repo::parse("owner/example").unwrap(),
            HEAD,
            BASE,
            EXPECTED,
        )
        .unwrap();
        server.join().unwrap();
        let preview = review.preview();
        assert!(preview.contains("test-workflow / lint  in_progress"));
        assert!(preview.contains("build  failure"));
        assert!(preview.ends_with("-old\n+new\n"));
        assert!(review.ensure_mergeable().is_err());
    }

    #[test]
    fn exposes_no_reported_checks_and_rejects_incomplete_pages() {
        let (client, server) = mock_snapshot(
            json!({"total_count": 0, "check_runs": []}),
            json!({"sha": HEAD, "total_count": 0, "statuses": [], "state": "pending"}),
            true,
        );
        let repository = Repo::parse("owner/example").unwrap();
        let review = snapshot(&client, &repository, HEAD, BASE, EXPECTED).unwrap();
        server.join().unwrap();
        assert!(review.preview().contains("No GitHub checks reported."));
        assert!(review.ensure_mergeable().is_ok());

        let (client, server) = mock_snapshot(
            json!({"total_count": 41, "check_runs": []}),
            json!({"sha": HEAD, "total_count": 0, "statuses": []}),
            false,
        );
        assert!(snapshot(&client, &repository, HEAD, BASE, EXPECTED).is_err());
        server.join().unwrap();
    }

    fn mock_snapshot(
        runs: serde_json::Value,
        statuses: serde_json::Value,
        diff: bool,
    ) -> (GitHubClient, thread::JoinHandle<()>) {
        use std::io::Write as _;

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let task = thread::spawn(move || {
            let mut requests = vec![
                (
                    format!(
                        "/repos/owner/example/commits/{HEAD}/check-runs?filter=latest&per_page=41"
                    ),
                    "application/vnd.github+json",
                    runs.to_string(),
                ),
                (
                    format!("/repos/owner/example/commits/{HEAD}/status?per_page=41"),
                    "application/vnd.github+json",
                    statuses.to_string(),
                ),
            ];
            if diff {
                requests.push((
                    format!("/repos/owner/example/compare/{BASE}...{HEAD}"),
                    "application/vnd.github.diff",
                    test_snapshot().diff,
                ));
            }
            for (path, accept, response) in requests {
                let deadline = Instant::now() + Duration::from_secs(4);
                let mut stream = loop {
                    match server.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(error) => panic!("missing {path} ({error})"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), format!("GET {path} HTTP/1.1"));
                let mut matched_accept = false;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line.trim_end().is_empty() {
                        break;
                    }
                    matched_accept |= line.trim_end() == format!("accept: {accept}");
                }
                assert!(matched_accept, "wrong Accept header for {path}");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        (
            GitHubClient::new(
                url,
                "fixture-token",
                tokio_util::sync::CancellationToken::new(),
            )
            .unwrap(),
            task,
        )
    }
}
