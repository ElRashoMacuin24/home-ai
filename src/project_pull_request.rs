//! GitHub draft review and transport for a published, tested feature branch.

pub(crate) mod actions;
mod lifecycle;
mod review;

pub(crate) use lifecycle::{
    inspect_pull_base, prepare_lifecycle, LifecycleKind, LifecycleProposal, LifecycleReceipt,
};

use crate::{internet, project_git::PublishedBranch};
use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{
    header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION},
    redirect::Policy,
    Client, RequestBuilder, StatusCode,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    env, fs,
    future::Future,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;
use url::Url;

const API_ORIGIN: &str = "https://api.github.com/";
const API_VERSION: &str = "2026-03-10";
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_TOKEN_BYTES: u64 = 1024;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024;

#[derive(Debug)]
struct UncertainWrite(&'static str);

impl std::fmt::Display for UncertainWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for UncertainWrite {}

fn response_error(
    uncertain_write: Option<&'static str>,
    read_error: &'static str,
) -> anyhow::Error {
    match uncertain_write {
        Some(message) => UncertainWrite(message).into(),
        None => anyhow!(read_error),
    }
}

/// Uses a fixed HTTPS host and does not follow redirects or use proxy settings.
/// Synchronous entry points are called from the separate permissions worker.
pub(crate) struct GitHubClient {
    endpoint: Url,
    client: Client,
    push_header: HeaderValue,
    runtime: Runtime,
    permit: CancellationToken,
}

impl GitHubClient {
    pub(crate) fn open() -> Result<Self> {
        let permit = internet::permit()?;
        Self::new(Url::parse(API_ORIGIN)?, &authentication_token()?, permit)
    }

    fn new(endpoint: Url, token: &str, permit: CancellationToken) -> Result<Self> {
        ensure!(
            !token.is_empty()
                && token.len() <= MAX_TOKEN_BYTES as usize
                && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "The GitHub credential format is invalid."
        );
        let mut headers = HeaderMap::new();
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("The GitHub credential format is invalid.")?;
        auth.set_sensitive(true);
        headers.insert(AUTHORIZATION, auth);
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static(API_VERSION),
        );
        let client = Client::builder()
            .user_agent("Home-AI-Draft-PR")
            .default_headers(headers)
            .no_proxy()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(5))
            .timeout(HTTP_TIMEOUT)
            .build()
            .context("Configure the GitHub client.")?;
        // Construct the Git HTTPS credential in memory without passing it as
        // an argument. The push worker gives it only to the Git child.
        let push_header = client
            .get(endpoint.clone())
            .basic_auth("x-access-token", Some(token))
            .build()?
            .headers()
            .get(AUTHORIZATION)
            .context("Construct the GitHub HTTPS credential.")?
            .clone();
        Ok(Self {
            endpoint,
            client,
            push_header,
            runtime: Builder::new_current_thread().enable_all().build()?,
            permit,
        })
    }

    pub(crate) fn permit(&self) -> &CancellationToken {
        &self.permit
    }

    fn online<T>(
        &self,
        uncertain_write: Option<&'static str>,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        internet::check(&self.permit)?;
        self.runtime
            .block_on(self.permit.run_until_cancelled(request))
            .unwrap_or_else(|| Err(response_error(uncertain_write, internet::OFF)))
    }

    pub(crate) fn push_header(&self) -> String {
        format!(
            "Authorization: {}",
            self.push_header
                .to_str()
                .expect("Base64 credentials are ASCII")
        )
    }

    pub(crate) fn account(&self) -> Result<String> {
        Ok(self.current_account()?.login)
    }

    pub(crate) fn push_repository(&self, slug: &str) -> Result<(u64, String)> {
        let repository = self.repository(&Repo::parse(slug)?)?;
        Ok((repository.id, repository.visibility))
    }

    fn current_account(&self) -> Result<Account> {
        let account: Account = self.get(self.route(["user"])?)?;
        ensure!(
            account.id != 0 && valid_login(&account.login),
            "GitHub did not identify a valid authenticated account."
        );
        Ok(account)
    }

    fn repository(&self, repository: &Repo) -> Result<RepositoryInfo> {
        let description: RepositoryInfo = self.get(self.repo_route(repository, [])?)?;
        ensure!(
            description.id != 0
                && repository.matches_slug(&description.full_name)
                && valid_branch(&description.default_branch)
                && matches!(
                    description.visibility.as_str(),
                    "public" | "private" | "internal"
                ),
            "GitHub returned a different repository or an invalid default branch."
        );
        Ok(description)
    }

    fn branch_sha(&self, repository: &Repo, branch: &str) -> Result<String> {
        ensure!(
            valid_branch(branch),
            "The reviewed GitHub branch name is invalid."
        );
        let route = ["git", "ref", "heads"].into_iter().chain(branch.split('/'));
        let remote: RemoteRef = self.get(self.repo_route(repository, route)?)?;
        ensure!(
            remote.name == format!("refs/heads/{branch}")
                && remote.object.kind == "commit"
                && valid_commit(&remote.object.sha),
            "GitHub returned a different branch or an invalid commit."
        );
        Ok(remote.object.sha)
    }

    fn route<'a>(&self, parts: impl IntoIterator<Item = &'a str>) -> Result<Url> {
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow!("The GitHub endpoint is unavailable."))?
            .clear()
            .extend(parts);
        Ok(url)
    }

    fn repo_route<'a>(
        &self,
        repository: &'a Repo,
        suffix: impl IntoIterator<Item = &'a str>,
    ) -> Result<Url> {
        self.route(
            ["repos", repository.owner.as_str(), repository.name.as_str()]
                .into_iter()
                .chain(suffix),
        )
    }

    fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        self.send(self.client.get(url), StatusCode::OK, None)
    }

    fn send<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        expected: StatusCode,
        uncertain_write: Option<&'static str>,
    ) -> Result<T> {
        self.online(uncertain_write, async {
            let mut response = request.send().await.map_err(|_| {
                response_error(
                    uncertain_write,
                    "Could not verify GitHub repository or account state.",
                )
            })?;
            let status = response.status();
            if let Some(uncertain) = uncertain_write
                .filter(|_| status.is_server_error() || (status.is_success() && status != expected))
            {
                return Err(UncertainWrite(uncertain).into());
            }
            ensure!(
                status == expected,
                "GitHub declined the request (HTTP {}).",
                status.as_u16()
            );
            let invalid_reply = || {
                response_error(
                    uncertain_write,
                    "GitHub returned an invalid verification response.",
                )
            };
            if response
                .content_length()
                .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
            {
                return Err(invalid_reply());
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| invalid_reply())? {
                if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                    return Err(invalid_reply());
                }
                body.extend_from_slice(&chunk);
            }
            // API errors and arbitrary response text can contain private data.
            // Only return parsed and validated fields to the caller.
            serde_json::from_slice(&body).map_err(|_| invalid_reply())
        })
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
struct Account {
    id: u64,
    login: String,
}

#[derive(Deserialize)]
struct RepositoryInfo {
    id: u64,
    full_name: String,
    default_branch: String,
    visibility: String,
    allow_merge_commit: Option<bool>,
}

#[derive(Deserialize)]
struct RemoteRef {
    #[serde(rename = "ref")]
    name: String,
    object: RemoteObject,
}

#[derive(Deserialize)]
struct RemoteObject {
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

struct Repo {
    owner: String,
    name: String,
}

impl Repo {
    fn parse(slug: &str) -> Result<Self> {
        let (owner, name) = slug
            .split_once('/')
            .context("Use an exact GitHub owner/repository.")?;
        ensure!(
            valid_login(owner)
                && (1..=100).contains(&name.len())
                && !matches!(name, "." | "..")
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
            "Use an exact GitHub owner/repository."
        );
        Ok(Self {
            owner: owner.into(),
            name: name.into(),
        })
    }

    fn matches_slug(&self, slug: &str) -> bool {
        slug.split_once('/').is_some_and(|(owner, name)| {
            owner.eq_ignore_ascii_case(&self.owner) && name.eq_ignore_ascii_case(&self.name)
        })
    }
}

struct Refs {
    head: String,
    head_sha: String,
    base: String,
    base_sha: String,
}

struct Destination<'a> {
    slug: &'a str,
    id: u64,
    visibility: &'a str,
    login: &'a str,
}

pub(crate) struct DraftPullRequest {
    repository: Repo,
    repository_id: u64,
    visibility: String,
    account: Account,
    references: Refs,
    title: String,
    body: String,
}

pub(crate) fn prepare(
    branch: &PublishedBranch,
    title: String,
    body: String,
) -> Result<DraftPullRequest> {
    DraftPullRequest::prepare_with(
        &GitHubClient::open()?,
        Destination {
            slug: branch.repository().slug(),
            id: branch.repository_id(),
            visibility: branch.visibility(),
            login: branch.account(),
        },
        Refs {
            head: branch.branch().into(),
            head_sha: branch.commit().into(),
            base: branch.base_branch().into(),
            base_sha: branch.base_commit().into(),
        },
        title,
        body,
    )
}

impl DraftPullRequest {
    fn prepare_with(
        client: &GitHubClient,
        destination: Destination<'_>,
        references: Refs,
        title: String,
        body: String,
    ) -> Result<Self> {
        let repository = Repo::parse(destination.slug)?;
        ensure!(
            valid_branch(&references.head)
                && valid_branch(&references.base)
                && references.head != references.base
                && valid_commit(&references.head_sha)
                && valid_commit(&references.base_sha)
                && references.head_sha != references.base_sha,
            "The approved GitHub feature and base refs are invalid."
        );
        ensure!(
            !title.is_empty()
                && title.len() <= 256
                && title.trim() == title
                && title.chars().all(visible_character)
                && body.len() <= MAX_BODY_BYTES
                && body
                    .chars()
                    .all(|character| character == '\n' || visible_character(character)),
            "Write a reviewable GitHub draft title and body."
        );
        let account = client.current_account()?;
        ensure!(
            account.login.eq_ignore_ascii_case(destination.login),
            "The authenticated GitHub account changed after the push."
        );
        let description = client.repository(&repository)?;
        ensure!(
            description.id == destination.id
                && description.visibility == destination.visibility
                && description.default_branch == references.base,
            "The GitHub repository, visibility or default base changed after the push."
        );
        let draft = Self {
            repository: Repo::parse(&description.full_name)?,
            repository_id: description.id,
            visibility: description.visibility,
            account,
            references,
            title,
            body,
        };
        draft.verify_refs(client)?;
        Ok(draft)
    }

    pub(crate) fn preview(&self) -> String {
        format!(
            "Open a draft pull request at https://github.com/{}/{}\nRepository visibility {}\nGitHub account {}\nHead {} at {}\nBase {} at {}\n\nTitle\n{}\n\nBody\n{}",
            self.repository.owner,
            self.repository.name,
            self.visibility,
            self.account.login,
            self.references.head,
            self.references.head_sha,
            self.references.base,
            self.references.base_sha,
            self.title,
            self.body,
        )
    }

    pub(crate) fn create(self) -> Result<String> {
        self.create_with(&GitHubClient::open()?)
    }

    fn create_with(self, client: &GitHubClient) -> Result<String> {
        ensure!(
            client.current_account()? == self.account,
            "The authenticated GitHub account changed after draft review."
        );
        let description = client.repository(&self.repository)?;
        ensure!(
            description.id == self.repository_id
                && description.visibility == self.visibility
                && description.default_branch == self.references.base,
            "The GitHub repository, visibility or default base changed after draft review."
        );
        // GitHub's create endpoint does not take an expected SHA. Minimize the
        // interval before POST and check both returned SHAs as well.
        self.verify_refs(client)?;
        let request = client
            .client
            .post(client.repo_route(&self.repository, ["pulls"])?)
            .json(&CreateRequest {
                title: &self.title,
                body: &self.body,
                head: &self.references.head,
                base: &self.references.base,
                draft: true,
            });
        let created: CreatedDraft = client.send(
            request,
            StatusCode::CREATED,
            Some("Could not confirm whether GitHub created the draft. Check the repository before retrying."),
        )?;
        ensure!(
            created.draft
                && created.state == "open"
                && created.title == self.title
                && created.body.as_deref().unwrap_or("") == self.body
                && created.user == self.account
                && created.head.matches(&self, &self.references.head, &self.references.head_sha)
                && created.base.matches(&self, &self.references.base, &self.references.base_sha),
            "GitHub returned a draft that differed from the review. Check the repository before retrying."
        );
        let url = Url::parse(&created.html_url).map_err(|_| {
            anyhow!("GitHub returned an invalid draft URL. Check the repository before retrying.")
        })?;
        let reviewed_path = format!(
            "/{}/{}/pull/{}",
            self.repository.owner, self.repository.name, created.number,
        );
        ensure!(
            created.number != 0
                && url.scheme() == "https"
                && url.host_str() == Some("github.com")
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path().eq_ignore_ascii_case(&reviewed_path),
            "GitHub returned an unexpected draft URL. Check the repository before retrying."
        );
        Ok(url.to_string())
    }

    fn verify_refs(&self, client: &GitHubClient) -> Result<()> {
        ensure!(
            client.branch_sha(&self.repository, &self.references.base)? == self.references.base_sha,
            "The reviewed GitHub base branch no longer points to the tested parent commit."
        );
        ensure!(
            client.branch_sha(&self.repository, &self.references.head)? == self.references.head_sha,
            "The published feature branch no longer points to the tested commit."
        );
        Ok(())
    }
}

#[derive(Serialize)]
struct CreateRequest<'a> {
    title: &'a str,
    body: &'a str,
    head: &'a str,
    base: &'a str,
    draft: bool,
}

#[derive(Deserialize)]
struct CreatedDraft {
    draft: bool,
    state: String,
    title: String,
    body: Option<String>,
    number: u64,
    html_url: String,
    user: Account,
    head: PullRef,
    base: PullRef,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct PullRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: PullRepository,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct PullRepository {
    id: u64,
    full_name: String,
}

impl PullRef {
    fn matches(&self, review: &DraftPullRequest, expected_ref: &str, expected_sha: &str) -> bool {
        self.name == expected_ref
            && self.sha == expected_sha
            && self.repo.id == review.repository_id
            && review.repository.matches_slug(&self.repo.full_name)
    }
}

fn valid_login(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 240
        && !branch.starts_with('-')
        && !branch.contains("..")
        && branch.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
}

fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn visible_character(character: char) -> bool {
    !character.is_control()
        && !matches!(
            character,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
        )
}

fn authentication_token() -> Result<String> {
    for variable in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(value) = env::var(variable) {
            if !value.trim().is_empty() {
                return Ok(value.trim().to_owned());
            }
        }
    }
    let executable = github_cli()?;
    let mut command = Command::new(&executable);
    command
        .args(["auth", "token", "--hostname", "github.com"])
        .current_dir(
            executable
                .parent()
                .context("The GitHub CLI path is invalid.")?,
        )
        .env("GH_HOST", "github.com")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env_remove("GH_REPO")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let timeout = "GitHub CLI credential retrieval timed out.";
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let mut child = command.spawn().context("Start the installed GitHub CLI.")?;
    let stdout = child
        .stdout
        .take()
        .context("Read the GitHub CLI credential.")?;
    let (send, receive) = mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("github-auth".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = stdout
                .take(MAX_TOKEN_BYTES + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = send.send(result);
        });
    if reader.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("Read the GitHub CLI credential.");
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(timeout);
            }
        }
    };
    ensure!(
        status.success(),
        "Sign in to GitHub CLI for github.com to use GitHub publishing."
    );
    let bytes = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| anyhow!(timeout))?
        .map_err(|_| anyhow!("Read the GitHub CLI credential."))?;
    ensure!(
        bytes.len() <= MAX_TOKEN_BYTES as usize,
        "The GitHub CLI credential is too large."
    );
    String::from_utf8(bytes)
        .map(|token| token.trim().to_owned())
        .map_err(|_| anyhow!("Read the GitHub CLI credential."))
}

fn github_cli() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use std::path::{Component, Prefix};
        for key in ["ProgramW6432", "ProgramFiles"] {
            let Some(base) = env::var_os(key).map(PathBuf::from) else {
                continue;
            };
            if !matches!(
                base.components().next(),
                Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))
            ) || !base.is_absolute()
                || !base
                    .parent()
                    .is_some_and(|parent| parent.parent().is_none())
                || !base.file_name().is_some_and(|name| name == "Program Files")
            {
                continue;
            }
            let directory = base.join("GitHub CLI");
            let executable = directory.join("gh.exe");
            let installed = [&base, &directory, &executable].into_iter().all(|path| {
                fs::symlink_metadata(path).is_ok_and(|meta| meta.file_attributes() & 0x400 == 0)
            });
            if installed && executable.is_file() {
                return Ok(executable);
            }
        }
    }
    #[cfg(not(windows))]
    for executable in ["/usr/bin/gh", "/usr/local/bin/gh"] {
        if fs::symlink_metadata(executable).is_ok_and(|meta| meta.is_file()) {
            return Ok(PathBuf::from(executable));
        }
    }
    anyhow::bail!(
        "Install and sign in to GitHub CLI, or supply a GitHub token in the app environment."
    )
}

#[cfg(test)]
pub(crate) fn fixture_draft_proposal() -> DraftPullRequest {
    DraftPullRequest {
        repository: Repo::parse("fixture-owner/garden-fixture-draft-approval").unwrap(),
        repository_id: 73,
        visibility: "private".into(),
        account: Account {
            id: 174,
            login: "fixture-account".into(),
        },
        references: Refs {
            head: "codex/garden-review".into(),
            head_sha: "a".repeat(40),
            base: "main".into(),
            base_sha: "b".repeat(40),
        },
        title: "Adjust the tested garden total".into(),
        body: "Explain the fix.\n\nVerified with Cargo.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_client_refuses_requests_before_transport() {
        let revoked = CancellationToken::new();
        let client = GitHubClient::new(
            Url::parse("http://127.0.0.1:1").unwrap(),
            "fixture-token",
            revoked.clone(),
        )
        .unwrap();
        revoked.cancel();
        assert_eq!(client.account().unwrap_err().to_string(), internet::OFF);
    }
    use serde_json::{json, Value};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread::JoinHandle,
    };

    const REPO_PATH: &str = "/repos/fixture-owner/garden-fixture-draft-approval";
    const REPO_SLUG: &str = "fixture-owner/garden-fixture-draft-approval";
    const PR_URL: &str = "https://github.com/fixture-owner/garden-fixture-draft-approval/pull/7";

    pub(super) struct Exchange {
        pub(super) method: &'static str,
        pub(super) path: String,
        pub(super) request: Option<Value>,
        pub(super) status: &'static str,
        pub(super) response: Value,
    }

    impl Exchange {
        pub(super) fn get(path: impl Into<String>, response: Value) -> Self {
            Self {
                method: "GET",
                path: path.into(),
                request: None,
                status: "200 OK",
                response,
            }
        }
    }

    fn live_refs(review: &DraftPullRequest, feature_sha: &str) -> Vec<Exchange> {
        vec![
            Exchange::get(
                "/user",
                json!({"id": review.account.id, "login": review.account.login}),
            ),
            Exchange::get(
                REPO_PATH,
                json!({
                    "id": review.repository_id,
                    "full_name": REPO_SLUG,
                    "default_branch": review.references.base,
                    "visibility": review.visibility,
                }),
            ),
            Exchange::get(
                format!("{REPO_PATH}/git/ref/heads/{}", review.references.base),
                json!({
                    "ref": format!("refs/heads/{}", review.references.base),
                    "object": {"type": "commit", "sha": review.references.base_sha},
                }),
            ),
            Exchange::get(
                format!("{REPO_PATH}/git/ref/heads/{}", review.references.head),
                json!({
                    "ref": format!("refs/heads/{}", review.references.head),
                    "object": {"type": "commit", "sha": feature_sha},
                }),
            ),
        ]
    }

    fn create_exchange(review: &DraftPullRequest, returned_draft: bool) -> Exchange {
        let repo = json!({"id": review.repository_id, "full_name": REPO_SLUG});
        Exchange {
            method: "POST",
            path: format!("{REPO_PATH}/pulls"),
            request: Some(json!({
                "title": review.title,
                "body": review.body,
                "head": review.references.head,
                "base": review.references.base,
                "draft": true,
            })),
            status: "201 Created",
            response: json!({
                "title": review.title,
                "body": review.body,
                "draft": returned_draft,
                "state": "open",
                "number": 7,
                "html_url": PR_URL,
                "user": {"id": review.account.id, "login": review.account.login},
                "head": {
                    "ref": review.references.head,
                    "sha": review.references.head_sha,
                    "repo": repo,
                },
                "base": {
                    "ref": review.references.base,
                    "sha": review.references.base_sha,
                    "repo": repo,
                },
            }),
        }
    }

    pub(super) fn mock_github(exchanges: Vec<Exchange>) -> (GitHubClient, JoinHandle<()>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let endpoint = Url::parse(&format!("http://{}/", server.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            for exchange in exchanges {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match server.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing {}", exchange.path);
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("loopback accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(
                    line.trim_end(),
                    format!("{} {} HTTP/1.1", exchange.method, exchange.path),
                );
                let mut headers = std::collections::HashMap::new();
                loop {
                    line.clear();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    let header = line.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    let (name, value) = header.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                }
                assert_eq!(headers["authorization"], "Bearer fixture-token");
                assert_eq!(headers["x-github-api-version"], API_VERSION);
                let size = headers
                    .get("content-length")
                    .map_or(0, |value| value.parse().unwrap());
                let mut body = vec![0; size];
                request.read_exact(&mut body).unwrap();
                if let Some(expected) = exchange.request {
                    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
                } else {
                    assert!(body.is_empty());
                }
                let response = exchange.response.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    exchange.status,
                    response.len(),
                    response,
                )
                .unwrap();
            }
        });
        (
            GitHubClient::new(endpoint, "fixture-token", CancellationToken::new()).unwrap(),
            worker,
        )
    }

    #[test]
    fn reviews_and_posts_exact_draft_to_reviewed_github_refs() {
        let fixture = fixture_draft_proposal();
        let mut requests = live_refs(&fixture, &fixture.references.head_sha);
        requests.extend(live_refs(&fixture, &fixture.references.head_sha));
        requests.push(create_exchange(&fixture, true));
        let expected_preview = fixture.preview();
        let (client, server) = mock_github(requests);
        assert_eq!(
            client.push_header(),
            "Authorization: Basic eC1hY2Nlc3MtdG9rZW46Zml4dHVyZS10b2tlbg==",
        );
        let proposal = DraftPullRequest::prepare_with(
            &client,
            Destination {
                slug: REPO_SLUG,
                id: fixture.repository_id,
                visibility: &fixture.visibility,
                login: &fixture.account.login,
            },
            fixture.references,
            fixture.title,
            fixture.body,
        )
        .unwrap();
        assert_eq!(proposal.preview(), expected_preview);
        assert!(expected_preview.contains(PR_URL.split("/pull/").next().unwrap()));
        assert!(expected_preview.contains("Repository visibility private"));
        assert!(expected_preview.contains("GitHub account fixture-account"));
        assert!(expected_preview.ends_with(
            "Title\nAdjust the tested garden total\n\nBody\nExplain the fix.\n\nVerified with Cargo.",
        ));
        assert_eq!(proposal.create_with(&client).unwrap(), PR_URL);
        server.join().unwrap();
    }

    #[test]
    fn refuses_to_post_when_reviewed_feature_branch_moved() {
        let review = fixture_draft_proposal();
        let (client, server) = mock_github(live_refs(&review, &"c".repeat(40)));
        let error = review.create_with(&client).unwrap_err().to_string();
        assert!(error.contains("feature branch no longer points to the tested commit"));
        server.join().unwrap();
    }

    #[test]
    fn refuses_to_report_success_if_response_is_not_a_draft() {
        let review = fixture_draft_proposal();
        let mut requests = live_refs(&review, &review.references.head_sha);
        requests.push(create_exchange(&review, false));
        let (client, server) = mock_github(requests);
        let error = review.create_with(&client).unwrap_err().to_string();
        assert!(error.contains("differed from the review"));
        server.join().unwrap();
    }
}
