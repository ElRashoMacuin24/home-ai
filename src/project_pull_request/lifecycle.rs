//! Review and apply explicitly approved changes to an existing GitHub pull request.

use super::{
    review::{self, DiffTotals, ReviewSnapshot},
    valid_branch, valid_commit, visible_character, Account, GitHubClient, PullRef, Repo,
    RepositoryInfo, UncertainWrite, MAX_BODY_BYTES,
};
use anyhow::{ensure, Context, Result};
use reqwest::{header::CACHE_CONTROL, RequestBuilder, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;
use std::{
    thread,
    time::{Duration, Instant},
};

const READY_QUERY: &str = "
mutation HomeAiReady($pullRequestId: ID!) {
  markPullRequestReadyForReview(input: {pullRequestId: $pullRequestId}) {
    pullRequest {
      id number url isDraft state headRefName headRefOid baseRefName baseRefOid
      repository { nameWithOwner visibility }
      autoMergeRequest { enabledAt }
    }
  }
}";
const MERGE_RECEIPT_QUERY: &str = "
query HomeAiMergeReceipt($pullRequestId: ID!) {
  node(id: $pullRequestId) {
    ... on PullRequest {
      id number state merged mergeCommit { oid }
      mergedBy { login ... on User { databaseId } }
    }
  }
}";
const READY_UNCERTAIN: &str =
    "Could not verify whether GitHub marked the pull request ready. Check GitHub before retrying.";
const MERGE_UNCERTAIN: &str =
    "Could not verify the exact merge on GitHub. Check the pull request before retrying.";
const MERGE_VERIFY_TIMEOUT: Duration = Duration::from_secs(12);
const MERGE_READ_TIMEOUT: Duration = Duration::from_secs(3);
const MERGE_RETRY_MS: [u64; 7] = [0, 100, 250, 500, 1_000, 2_000, 3_000];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LifecycleKind {
    Ready,
    Merge,
}

#[derive(Debug)]
pub(crate) enum LifecycleReceipt {
    Ready { url: String },
    Merged { url: String, commit: String },
}

pub(crate) struct LifecycleProposal {
    repository: Repo,
    repository_id: u64,
    visibility: String,
    account: Account,
    pull: PullRequest,
    review: ReviewSnapshot,
    kind: LifecycleKind,
    reviewed_tree: String,
    require_ci: bool,
}

pub(crate) fn inspect_pull_base(repository_slug: &str, number: u64, head: &str) -> Result<String> {
    let client = GitHubClient::open()?;
    let repository = Repo::parse(repository_slug)?;
    let description = client.repository(&repository)?;
    let pull = read_pull_request(&client, &repository, number)?;
    pull.verify_target(&repository, &description, number)?;
    ensure!(
        pull.head.sha == head,
        "The pull request head differs from the tested local checkout."
    );
    Ok(pull.base.sha)
}

pub(crate) fn prepare_lifecycle(
    repository_slug: &str,
    number: u64,
    expected_head: &str,
    expected_base: &str,
    kind: LifecycleKind,
    require_ci: bool,
) -> Result<LifecycleProposal> {
    LifecycleProposal::prepare_with(
        &GitHubClient::open()?,
        repository_slug,
        number,
        expected_head,
        expected_base,
        kind,
        require_ci,
    )
}

impl LifecycleProposal {
    fn prepare_with(
        client: &GitHubClient,
        repository_slug: &str,
        number: u64,
        expected_head: &str,
        expected_base: &str,
        kind: LifecycleKind,
        require_ci: bool,
    ) -> Result<Self> {
        ensure!(
            number > 0
                && number <= i32::MAX as u64
                && valid_commit(expected_head)
                && valid_commit(expected_base)
                && expected_head != expected_base,
            "Review a specific GitHub pull request and its exact tested commits."
        );
        let account = client.current_account()?;
        let description = client.repository(&Repo::parse(repository_slug)?)?;
        let repository = Repo::parse(&description.full_name)?;
        let pull = read_pull_request(client, &repository, number)?;
        pull.verify(&repository, &description, number, kind)?;
        ensure!(
            pull.head.sha == expected_head && pull.base.sha == expected_base,
            "The pull request does not match the tested commit and its reviewed base."
        );
        let commit = read_commit(client, &repository, &pull.head.sha)?;
        ensure!(
            commit.parents.len() == 1 && (commit.parents[0].sha == pull.base.sha) != require_ci,
            "The reviewed GitHub history differs from the attested local feature history."
        );
        let review = pull.snapshot(client, &repository)?;
        if kind == LifecycleKind::Merge {
            super::actions::verify_merge_ci(
                client,
                &repository,
                number,
                &pull.head.sha,
                require_ci,
            )?;
            review.ensure_mergeable()?;
            pull.ensure_mergeable()?;
        }
        pull.verify_refs(client, &repository)?;
        Ok(Self {
            repository,
            repository_id: description.id,
            visibility: description.visibility,
            account,
            pull,
            review,
            kind,
            reviewed_tree: commit.tree.sha,
            require_ci,
        })
    }

    pub(crate) fn preview(&self) -> String {
        let instruction = match self.kind {
            LifecycleKind::Ready => "Mark this GitHub pull request ready for review",
            LifecycleKind::Merge => "Merge this GitHub pull request with a merge commit",
        };
        let state = match self.kind {
            LifecycleKind::Ready => "Open draft",
            LifecycleKind::Merge => "Open and ready",
        };
        format!(
            "{instruction}\n{}\nRepository visibility {}\nGitHub account {}\nCurrent state {state}\nHead {} at {}\nBase {} at {}\nLocal check passed for this head: cargo test --offline --locked\n\nTitle\n{}\n\nBody\n{}\n\n{}",
            self.pull.html_url,
            self.visibility,
            self.account.login,
            self.pull.head.name,
            self.pull.head.sha,
            self.pull.base.name,
            self.pull.base.sha,
            self.pull.title,
            self.pull.body.as_deref().unwrap_or(""),
            self.review.preview(),
        )
    }

    pub(crate) fn confirm(
        self,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<LifecycleReceipt> {
        self.confirm_with(&GitHubClient::open()?, before_write)
    }

    fn confirm_with(
        self,
        client: &GitHubClient,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<LifecycleReceipt> {
        ensure!(
            client.current_account()? == self.account,
            "The authenticated GitHub account changed after review."
        );
        let description = self.verify_repository(client)?;
        self.verify_reviewed_pull(client, &description)?;
        let review = self.pull.snapshot(client, &self.repository)?;
        if self.kind == LifecycleKind::Merge {
            review.ensure_mergeable()?;
        }
        ensure!(
            review == self.review,
            "The GitHub checks or diff changed after review. Request a new approval."
        );
        let description = self.verify_repository(client)?;
        self.pull.verify_refs(client, &self.repository)?;
        let current = self.verify_reviewed_pull(client, &description)?;
        if self.kind == LifecycleKind::Merge {
            current.ensure_mergeable()?;
            super::actions::verify_merge_ci(
                client,
                &self.repository,
                self.pull.number,
                &self.pull.head.sha,
                self.require_ci,
            )?;
        }
        before_write()?;
        match self.kind {
            LifecycleKind::Ready => self.mark_ready(client),
            LifecycleKind::Merge => self.merge(client),
        }
    }

    fn verify_repository(&self, client: &GitHubClient) -> Result<RepositoryInfo> {
        let description = client.repository(&self.repository)?;
        ensure!(
            description.id == self.repository_id && description.visibility == self.visibility,
            "The GitHub repository or visibility changed after review."
        );
        Ok(description)
    }

    fn verify_reviewed_pull(
        &self,
        client: &GitHubClient,
        repository: &RepositoryInfo,
    ) -> Result<PullRequest> {
        let pull = read_pull_request(client, &self.repository, self.pull.number)?;
        pull.verify(&self.repository, repository, self.pull.number, self.kind)?;
        ensure!(
            pull.matches_review(&self.pull),
            "The GitHub pull request changed after review. Request a new approval."
        );
        Ok(pull)
    }

    fn mark_ready(&self, client: &GitHubClient) -> Result<LifecycleReceipt> {
        let request = client.client.post(client.route(["graphql"])?).json(&json!({
            "query": READY_QUERY,
            "variables": {"pullRequestId": self.pull.node_id}
        }));
        let response: GraphResponse<ReadyData> =
            client.send(request, StatusCode::OK, Some(READY_UNCERTAIN))?;
        let ready = response
            .data
            .and_then(|data| data.mark_pull_request_ready_for_review)
            .and_then(|mutation| mutation.pull_request)
            .context(READY_UNCERTAIN)?;
        ensure!(
            !response.errors
                && ready.id == self.pull.node_id
                && ready.number == self.pull.number
                && ready.url == self.pull.html_url
                && !ready.is_draft
                && ready.auto_merge_request.is_none()
                && ready.state == "OPEN"
                && ready.head_ref_name == self.pull.head.name
                && ready.head_ref_oid == self.pull.head.sha
                && ready.base_ref_name == self.pull.base.name
                && ready.base_ref_oid == self.pull.base.sha
                && self
                    .repository
                    .matches_slug(&ready.repository.name_with_owner)
                && ready
                    .repository
                    .visibility
                    .eq_ignore_ascii_case(&self.visibility),
            "{READY_UNCERTAIN}"
        );
        Ok(LifecycleReceipt::Ready {
            url: self.pull.html_url.clone(),
        })
    }

    fn merge(&self, client: &GitHubClient) -> Result<LifecycleReceipt> {
        let number = self.pull.number.to_string();
        let request = client
            .client
            .put(client.repo_route(&self.repository, ["pulls", number.as_str(), "merge"])?)
            .json(&json!({"sha": self.pull.head.sha, "merge_method": "merge"}));
        let response = client.send::<MergeResponse>(request, StatusCode::OK, Some(MERGE_UNCERTAIN));
        let reported_sha = match response {
            Ok(response) => {
                ensure!(
                    response.merged,
                    "GitHub declined to merge this pull request."
                );
                response.sha.filter(|sha| valid_commit(sha))
            }
            Err(error) if error.is::<UncertainWrite>() => None,
            Err(error) => return Err(error),
        };
        self.verify_merge_receipt(client, reported_sha.as_deref())
    }

    fn verify_merge_receipt(
        &self,
        client: &GitHubClient,
        reported_sha: Option<&str>,
    ) -> Result<LifecycleReceipt> {
        // The current REST PR representation omits the merge commit. Query the
        // reviewed immutable node ID instead of reading a moving branch tip.
        let graphql = client.route(["graphql"])?;
        let lookup = json!({
            "query": MERGE_RECEIPT_QUERY,
            "variables": {"pullRequestId": self.pull.node_id}
        });
        let deadline = Instant::now() + MERGE_VERIFY_TIMEOUT;
        // A successful or ambiguous PUT can settle after the first read.
        // Reconciliation only reads GitHub and never retries the merge request.
        for milliseconds in MERGE_RETRY_MS {
            let delay = Duration::from_millis(milliseconds);
            if delay >= deadline.saturating_duration_since(Instant::now()) {
                break;
            }
            thread::sleep(delay);
            let request = client.client.post(graphql.clone()).json(&lookup);
            let Ok(response) =
                read_receipt::<GraphResponse<MergeReceiptData>>(client, request, deadline)
            else {
                continue;
            };
            if response.errors {
                continue;
            }
            let Some(merged) = response.data.and_then(|data| data.node) else {
                continue;
            };
            ensure!(
                merged.id == self.pull.node_id
                    && merged.number == self.pull.number
                    && matches!(merged.state.as_str(), "OPEN" | "CLOSED" | "MERGED"),
                "{MERGE_UNCERTAIN}"
            );
            if !merged.merged {
                ensure!(merged.state == "OPEN", "{MERGE_UNCERTAIN}");
                continue;
            }
            ensure!(
                merged.merged_by.as_ref().is_none_or(|actor| {
                    actor.login == self.account.login && actor.database_id == Some(self.account.id)
                }) && merged.merge_commit.as_ref().is_none_or(|commit| {
                    valid_commit(&commit.oid)
                        && reported_sha.is_none_or(|reported| reported == commit.oid)
                }),
                "{MERGE_UNCERTAIN}"
            );
            let Some(commit_object) = merged.merge_commit else {
                continue;
            };
            if merged.state != "MERGED" || merged.merged_by.is_none() {
                continue;
            }
            let sha = commit_object.oid;
            let commit_url = client.repo_route(&self.repository, ["git", "commits", &sha])?;
            let Ok(commit) =
                read_receipt::<GitCommit>(client, client.client.get(commit_url), deadline)
            else {
                continue;
            };
            // The merge endpoint pins the head SHA. The resulting Git commit
            // must also have the reviewed base parent and the exact tested tree.
            ensure!(
                commit.sha == sha
                    && commit.parents.len() == 2
                    && commit.parents[0].sha == self.pull.base.sha
                    && commit.parents[1].sha == self.pull.head.sha
                    && commit.tree.sha == self.reviewed_tree,
                "{MERGE_UNCERTAIN}"
            );
            return Ok(LifecycleReceipt::Merged {
                url: self.pull.html_url.clone(),
                commit: sha,
            });
        }
        anyhow::bail!(MERGE_UNCERTAIN)
    }
}

fn read_receipt<T: DeserializeOwned>(
    client: &GitHubClient,
    request: RequestBuilder,
    deadline: Instant,
) -> Result<T> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "{MERGE_UNCERTAIN}");
    client.send(
        request
            .header(CACHE_CONTROL, "no-cache, no-store")
            .timeout(remaining.min(MERGE_READ_TIMEOUT)),
        StatusCode::OK,
        None,
    )
}

#[derive(Deserialize)]
struct PullRequest {
    id: u64,
    node_id: String,
    number: u64,
    html_url: String,
    title: String,
    body: Option<String>,
    state: String,
    draft: bool,
    merged: bool,
    auto_merge: Option<serde::de::IgnoredAny>,
    mergeable: Option<bool>,
    mergeable_state: String,
    head: PullRef,
    base: PullRef,
    changed_files: u64,
    additions: u64,
    deletions: u64,
}

impl PullRequest {
    fn verify_target(
        &self,
        repository: &Repo,
        description: &RepositoryInfo,
        number: u64,
    ) -> Result<()> {
        let expected_url = format!(
            "https://github.com/{}/{}/pull/{number}",
            repository.owner, repository.name
        );
        ensure!(
            self.id > 0
                && valid_node_id(&self.node_id)
                && self.number == number
                && self.html_url.eq_ignore_ascii_case(&expected_url)
                && self.state == "open"
                && !self.merged
                && self.base.name == description.default_branch
                && self.base.name != self.head.name
                && self.base.sha != self.head.sha
                && [&self.head, &self.base].into_iter().all(|reference| {
                    valid_branch(&reference.name)
                        && valid_commit(&reference.sha)
                        && reference.repo.id == description.id
                        && repository.matches_slug(&reference.repo.full_name)
                }),
            "The pull request is not open with same-repository refs targeting the reviewed default branch."
        );
        Ok(())
    }

    fn verify(
        &self,
        repository: &Repo,
        description: &RepositoryInfo,
        number: u64,
        kind: LifecycleKind,
    ) -> Result<()> {
        self.verify_target(repository, description, number)?;
        ensure!(
            !self.title.is_empty()
                && self.title.len() <= 256
                && self.title.chars().all(visible_character)
                && self.body.as_deref().is_none_or(|body| {
                    body.len() <= MAX_BODY_BYTES
                        && body
                            .chars()
                            .all(|character| character == '\n' || visible_character(character))
                }),
            "The pull request title or body cannot be shown safely in full."
        );
        ensure!(
            self.auto_merge.is_none(),
            "GitHub auto-merge is enabled for this pull request. Disable it before requesting an approval."
        );
        match kind {
            LifecycleKind::Ready => {
                ensure!(self.draft, "The pull request is already ready for review.")
            }
            LifecycleKind::Merge => {
                ensure!(
                    !self.draft,
                    "Mark the pull request ready in a separate approval before merging."
                );
                ensure!(
                    description.allow_merge_commit == Some(true),
                    "The GitHub repository does not allow standard merge commits."
                );
            }
        }
        Ok(())
    }

    fn ensure_mergeable(&self) -> Result<()> {
        ensure!(
            self.mergeable == Some(true) && self.mergeable_state == "clean",
            "GitHub has not confirmed that this pull request is ready to merge under its normal rules."
        );
        Ok(())
    }

    fn matches_review(&self, reviewed: &Self) -> bool {
        self.id == reviewed.id
            && self.node_id == reviewed.node_id
            && self.number == reviewed.number
            && self.html_url == reviewed.html_url
            && self.title == reviewed.title
            && self.body == reviewed.body
            && self.draft == reviewed.draft
            && self.head == reviewed.head
            && self.base == reviewed.base
            && self.totals() == reviewed.totals()
    }

    fn verify_refs(&self, client: &GitHubClient, repository: &Repo) -> Result<()> {
        ensure!(
            client.branch_sha(repository, &self.base.name)? == self.base.sha
                && client.branch_sha(repository, &self.head.name)? == self.head.sha,
            "The reviewed GitHub head or base branch moved. Request a new review."
        );
        Ok(())
    }

    fn totals(&self) -> DiffTotals {
        DiffTotals {
            files: self.changed_files,
            added: self.additions,
            removed: self.deletions,
        }
    }

    fn snapshot(&self, client: &GitHubClient, repository: &Repo) -> Result<ReviewSnapshot> {
        review::snapshot(
            client,
            repository,
            &self.head.sha,
            &self.base.sha,
            self.totals(),
        )
    }
}

fn read_pull_request(client: &GitHubClient, repository: &Repo, number: u64) -> Result<PullRequest> {
    client.get(client.repo_route(repository, ["pulls", &number.to_string()])?)
}

fn valid_node_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_=+/".contains(&byte))
}

#[derive(Deserialize)]
struct GitCommit {
    sha: String,
    tree: Object,
    parents: Vec<Object>,
}

#[derive(Deserialize)]
struct Object {
    sha: String,
}

fn read_commit(client: &GitHubClient, repository: &Repo, sha: &str) -> Result<GitCommit> {
    let commit: GitCommit = client.get(client.repo_route(repository, ["git", "commits", sha])?)?;
    ensure!(
        commit.sha == sha && valid_commit(&commit.tree.sha),
        "GitHub returned a different commit or an invalid tree."
    );
    Ok(commit)
}

#[derive(Deserialize)]
struct GraphResponse<T> {
    data: Option<T>,
    #[serde(default, deserialize_with = "has_errors")]
    errors: bool,
}

fn has_errors<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let errors = Option::<Vec<serde::de::IgnoredAny>>::deserialize(deserializer)?;
    Ok(errors.is_some_and(|errors| !errors.is_empty()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyData {
    mark_pull_request_ready_for_review: Option<ReadyMutation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyMutation {
    pull_request: Option<ReadyPull>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyPull {
    id: String,
    number: u64,
    url: String,
    is_draft: bool,
    state: String,
    head_ref_name: String,
    head_ref_oid: String,
    base_ref_name: String,
    base_ref_oid: String,
    repository: ReadyRepo,
    auto_merge_request: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyRepo {
    name_with_owner: String,
    visibility: String,
}

#[derive(Deserialize)]
struct MergeResponse {
    merged: bool,
    sha: Option<String>,
}

#[derive(Deserialize)]
struct MergeReceiptData {
    node: Option<MergedPull>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergedPull {
    id: String,
    number: u64,
    merged: bool,
    state: String,
    merge_commit: Option<MergedObject>,
    merged_by: Option<MergedActor>,
}

#[derive(Deserialize)]
struct MergedObject {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergedActor {
    login: String,
    database_id: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pull_request::tests::{mock_github, Exchange};
    use serde_json::Value;

    const SLUG: &str = "fixture-owner/garden-fixture-draft-approval";
    const URL: &str = "https://github.com/fixture-owner/garden-fixture-draft-approval/pull/7";
    const PR: &str = "/repos/fixture-owner/garden-fixture-draft-approval/pulls/7";
    const FEATURE: &str = "swarm/faf3598cdfc043fea865c66c20fc71ee";

    fn account() -> Value {
        json!({"login":"fixture-account","id":174})
    }

    fn pull(draft: bool) -> Value {
        json!({
            "id": 71,
            "node_id": "PR_fixture7",
            "number": 7,
            "html_url": URL,
            "title": "Fix the test",
            "body": "Checked locally.\n\nReady for review.",
            "state": "open",
            "draft": draft,
            "merged": false,
            "mergeable": true,
            "mergeable_state": if draft { "draft" } else { "clean" },
            "head": {"ref": FEATURE, "sha": "a".repeat(40), "repo":{"id":73,"full_name":SLUG}},
            "base": {"ref": "main", "sha": "b".repeat(40), "repo":{"id":73,"full_name":SLUG}},
            "changed_files": 1,
            "additions": 1,
            "deletions": 1
        })
    }

    fn proposal(kind: LifecycleKind) -> LifecycleProposal {
        LifecycleProposal {
            repository: Repo::parse(SLUG).unwrap(),
            repository_id: 73,
            visibility: "private".into(),
            account: serde_json::from_value(account()).unwrap(),
            pull: serde_json::from_value(pull(kind == LifecycleKind::Ready)).unwrap(),
            review: review::test_snapshot(),
            kind,
            reviewed_tree: "e".repeat(40),
            require_ci: false,
        }
    }

    fn ready_exchange(head: &str) -> Exchange {
        Exchange {
            method: "POST",
            path: "/graphql".into(),
            request: Some(json!({
                "query": READY_QUERY, "variables": {"pullRequestId": "PR_fixture7"}
            })),
            status: "200 OK",
            response: json!({
                "data": {"markPullRequestReadyForReview": {"pullRequest": {
                    "id": "PR_fixture7",
                    "number": 7,
                    "url": URL,
                    "isDraft": false,
                    "state": "OPEN",
                    "headRefName": FEATURE,
                    "headRefOid": head,
                    "baseRefName": "main",
                    "baseRefOid": "b".repeat(40),
                    "repository": {"nameWithOwner": SLUG, "visibility": "PRIVATE"}
                }}}
            }),
        }
    }

    #[test]
    fn ready_sends_the_exact_node_id_and_verifies_the_returned_refs() {
        let proposal = proposal(LifecycleKind::Ready);
        let (client, server) = mock_github(vec![ready_exchange(&"a".repeat(40))]);
        let result = proposal.mark_ready(&client).unwrap();
        assert!(matches!(result, LifecycleReceipt::Ready { url } if url == URL));
        server.join().unwrap();

        let (client, server) = mock_github(vec![ready_exchange(&"c".repeat(40))]);
        assert_eq!(
            proposal.mark_ready(&client).unwrap_err().to_string(),
            READY_UNCERTAIN
        );
        server.join().unwrap();
    }

    fn merge_exchange(status: &'static str, response: Value) -> Exchange {
        Exchange {
            method: "PUT",
            path: format!("{PR}/merge"),
            request: Some(json!({"sha": "a".repeat(40), "merge_method": "merge"})),
            status,
            response,
        }
    }

    fn pull_receipt(merged: bool) -> Exchange {
        Exchange {
            method: "POST",
            path: "/graphql".into(),
            request: Some(json!({
                "query": MERGE_RECEIPT_QUERY, "variables": {"pullRequestId": "PR_fixture7"}
            })),
            status: "200 OK",
            response: json!({
                "data": {"node": {
                    "id": "PR_fixture7",
                    "number": 7,
                    "merged": merged,
                    "state": if merged { "MERGED" } else { "OPEN" },
                    "mergeCommit": merged.then(|| json!({"oid": "d".repeat(40)})),
                    "mergedBy": merged.then(|| json!({"login": "fixture-account", "databaseId": 174}))
                }}
            }),
        }
    }

    fn commit_receipt(base: &str) -> Exchange {
        let sha = "d".repeat(40);
        Exchange::get(
            format!("/repos/{SLUG}/git/commits/{sha}"),
            json!({
                "sha": sha,
                "tree": {"sha": "e".repeat(40)},
                "parents": [{"sha": base}, {"sha": "a".repeat(40)}]
            }),
        )
    }

    #[test]
    fn merge_requires_the_reviewed_head_sha_and_verifies_the_result() {
        let (client, server) = mock_github(vec![
            merge_exchange("200 OK", json!({"merged": true, "sha": "d".repeat(40)})),
            pull_receipt(true),
            commit_receipt(&"b".repeat(40)),
        ]);
        let receipt = proposal(LifecycleKind::Merge).merge(&client).unwrap();
        assert!(
            matches!(receipt, LifecycleReceipt::Merged { url, commit } if url == URL && commit == "d".repeat(40))
        );
        server.join().unwrap();
    }

    #[test]
    fn a_moved_base_after_the_merge_request_is_not_reported_as_verified() {
        let (client, server) = mock_github(vec![
            merge_exchange("200 OK", json!({"merged": true, "sha": "d".repeat(40)})),
            pull_receipt(true),
            commit_receipt(&"c".repeat(40)),
        ]);
        let error = proposal(LifecycleKind::Merge).merge(&client).unwrap_err();
        assert_eq!(error.to_string(), MERGE_UNCERTAIN);
        server.join().unwrap();
    }

    #[test]
    fn an_ambiguous_merge_retries_reads_until_the_commit_is_visible() {
        let mut pending_commit = commit_receipt(&"b".repeat(40));
        pending_commit.status = "404 Not Found";
        let (client, server) = mock_github(vec![
            merge_exchange("502 Bad Gateway", json!({})),
            pull_receipt(false),
            pull_receipt(true),
            pending_commit,
            pull_receipt(true),
            commit_receipt(&"b".repeat(40)),
        ]);
        let receipt = proposal(LifecycleKind::Merge).merge(&client).unwrap();
        assert!(
            matches!(receipt, LifecycleReceipt::Merged { url, commit } if url == URL && commit == "d".repeat(40))
        );
        server.join().unwrap();
    }

    #[test]
    fn a_definitive_merge_rejection_does_not_retry() {
        let (client, server) = mock_github(vec![merge_exchange(
            "409 Conflict",
            json!({"message": "ref mismatch"}),
        )]);
        let error = proposal(LifecycleKind::Merge).merge(&client).unwrap_err();
        assert_eq!(error.to_string(), "GitHub declined the request (HTTP 409).");
        server.join().unwrap();
    }

    #[test]
    fn an_edited_pull_request_stops_confirmation_before_the_write() {
        let mut changed = pull(true);
        changed["title"] = json!("Different title after review");
        let (client, server) = mock_github(vec![
            Exchange::get("/user", account()),
            Exchange::get(
                format!("/repos/{SLUG}"),
                json!({
                    "id": 73, "full_name": SLUG, "default_branch": "main",
                    "visibility": "private", "allow_merge_commit": true
                }),
            ),
            Exchange::get(PR, changed),
        ]);
        let error = proposal(LifecycleKind::Ready)
            .confirm_with(&client, || panic!("stale review reached the write"))
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("pull request changed after review"));
        server.join().unwrap();
    }
}
