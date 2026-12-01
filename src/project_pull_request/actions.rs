//! Read and bind GitHub Actions evidence to an exact same-repository pull request.

use super::{
    valid_branch, valid_commit, visible_character, Account, GitHubClient, PullRef, PullRepository,
    Repo, RepositoryInfo,
};
use anyhow::{ensure, Context, Result};
use reqwest::{
    header::{CACHE_CONTROL, LOCATION},
    redirect::Policy,
    Client, StatusCode,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::HashSet,
    fmt::Write,
    thread,
    time::{Duration, Instant},
};
use url::Url;

const MAX_ACTIONS_PAGE: &str = "20";
const MAX_FAILED_JOBS: usize = 3;
const MAX_LOG_BYTES: usize = 512 * 1024;
const MAX_DIAGNOSTICS_BYTES: usize = 6 * 1024;
const STATUS_WAIT_LIMIT: Duration = Duration::from_secs(180);
const STATUS_RETRY_INTERVAL: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub(crate) struct CiFailure {
    slug: String,
    repository_id: u64,
    visibility: String,
    account: Account,
    pull: CiPull,
    run: RunIdentity,
    jobs: Vec<JobIdentity>,
    diagnostics: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum CiRunStatus {
    Waiting,
    Running {
        run_id: u64,
        url: String,
    },
    Completed {
        run_id: u64,
        url: String,
        conclusion: String,
    },
}

pub(crate) fn inspect_ci_failure(
    slug: &str,
    number: u64,
    expected_head: &str,
) -> Result<CiFailure> {
    inspect_with(
        &GitHubClient::open()?,
        slug,
        number,
        expected_head,
        download_job_log,
    )
}

fn inspect_with(
    client: &GitHubClient,
    slug: &str,
    number: u64,
    expected_head: &str,
    log: impl Fn(&GitHubClient, &Repo, u64) -> Result<String>,
) -> Result<CiFailure> {
    let repository = Repo::parse(slug)?;
    let account = client.current_account()?;
    let description = client.repository(&repository)?;
    let pull = read_pull(
        client,
        &repository,
        &description,
        number,
        Some(expected_head),
        None,
    )?;
    pull.verify_refs(client, &repository)?;
    let run = latest_failure(client, &repository, &pull)?;
    let jobs = failed_jobs(client, &repository, &pull, &run)?;
    let mut diagnostics = String::new();
    for job in &jobs {
        let evidence = sanitized_diagnostics(&log(client, &repository, job.id)?);
        if !evidence.is_empty() {
            let remaining = MAX_DIAGNOSTICS_BYTES.saturating_sub(diagnostics.len());
            let heading = format!("Job {}\n", job.name);
            if remaining > heading.len() + 1 {
                let limit = evidence.floor_char_boundary(remaining - heading.len() - 1);
                let _ = writeln!(diagnostics, "{heading}{}", evidence[..limit].trim_end());
            }
        }
    }
    ensure!(
        !diagnostics.trim().is_empty(),
        "The failed GitHub job logs did not contain reviewable diagnostics."
    );
    Ok(CiFailure {
        slug: description.full_name,
        repository_id: description.id,
        visibility: description.visibility,
        account,
        pull,
        run,
        jobs,
        diagnostics,
    })
}

impl CiFailure {
    pub(crate) fn repository_slug(&self) -> &str {
        &self.slug
    }

    pub(crate) fn repository_id(&self) -> u64 {
        self.repository_id
    }

    pub(crate) fn visibility(&self) -> &str {
        &self.visibility
    }

    pub(crate) fn account(&self) -> &str {
        &self.account.login
    }

    pub(crate) fn pull_number(&self) -> u64 {
        self.pull.number
    }

    pub(crate) fn head(&self) -> &str {
        &self.pull.head.sha
    }

    pub(crate) fn head_branch(&self) -> &str {
        &self.pull.head.name
    }

    pub(crate) fn base(&self) -> &str {
        &self.pull.base.sha
    }

    pub(crate) fn base_branch(&self) -> &str {
        &self.pull.base.name
    }

    pub(crate) fn workflow_id(&self) -> u64 {
        self.run.workflow_id
    }

    pub(crate) fn run_id(&self) -> u64 {
        self.run.id
    }

    pub(crate) fn run_attempt(&self) -> u64 {
        self.run.attempt
    }

    pub(crate) fn diagnostics(&self) -> &str {
        &self.diagnostics
    }

    pub(crate) fn preview(&self) -> String {
        format!(
            "GitHub Actions found a failed pull request run\nhttps://github.com/{}/pull/{}\nRepository visibility {}\nGitHub account {}\nHead {} at {}\nBase {} at {}\n\nWorkflow {} ({})\nRun {} attempt {}\n\n{}",
            self.repository_slug(),
            self.pull_number(),
            self.visibility(),
            self.account(),
            self.head_branch(),
            self.head(),
            self.base_branch(),
            self.base(),
            self.run.name,
            self.workflow_id(),
            self.run_id(),
            self.run_attempt(),
            self.diagnostics(),
        )
    }

    pub(crate) fn verify_for_update(&self) -> Result<()> {
        self.verify_for_update_with(&GitHubClient::open()?)
    }

    fn verify_for_update_with(&self, client: &GitHubClient) -> Result<()> {
        let (repository, description) = self.verify_destination(client)?;
        let pull = self.verify_pull(client, &repository, &description, Some(self.head()), None)?;
        pull.verify_refs(client, &repository)?;
        let run = latest_failure(client, &repository, &pull)?;
        ensure!(
            run == self.run && failed_jobs(client, &repository, &pull, &run)? == self.jobs,
            "The failed GitHub Actions run or its jobs changed. Review the CI failure again."
        );
        Ok(())
    }

    pub(crate) fn poll_repair_status(
        &self,
        repaired_head: &str,
        wait: Duration,
    ) -> Result<CiRunStatus> {
        self.poll_with(&GitHubClient::open()?, repaired_head, wait)
    }

    fn poll_with(
        &self,
        client: &GitHubClient,
        repaired_head: &str,
        wait: Duration,
    ) -> Result<CiRunStatus> {
        ensure!(
            valid_commit(repaired_head) && repaired_head != self.head(),
            "Check GitHub CI on the new repaired commit."
        );
        let (repository, description) = self.verify_destination(client)?;
        // The deadline limits polling. A single status read still gets a bounded
        // request window when there is no polling delay selected.
        let deadline = Instant::now()
            + if wait.is_zero() {
                REQUEST_TIMEOUT
            } else {
                wait.min(STATUS_WAIT_LIMIT)
            };
        loop {
            let pull = self.verify_pull(client, &repository, &description, None, Some(deadline))?;
            let status = if pull.head.sha == self.head() {
                // The pull request API can briefly retain the old commit
                // immediately after an approved Git update.
                CiRunStatus::Waiting
            } else {
                ensure!(
                    pull.head.sha == repaired_head,
                    "The pull request moved to a different commit while waiting for GitHub Actions."
                );
                self.repaired_run(client, &repository, &pull, deadline)?
            };
            if matches!(status, CiRunStatus::Completed { .. })
                || wait.is_zero()
                || deadline.saturating_duration_since(Instant::now()) <= STATUS_RETRY_INTERVAL
            {
                return Ok(status);
            }
            thread::sleep(STATUS_RETRY_INTERVAL);
        }
    }

    fn repaired_run(
        &self,
        client: &GitHubClient,
        repository: &Repo,
        pull: &CiPull,
        deadline: Instant,
    ) -> Result<CiRunStatus> {
        let runs = read_runs(
            client,
            repository,
            pull,
            Some(self.workflow_id()),
            Some(deadline),
            false,
        )?;
        let Some(run) = runs.first() else {
            return Ok(CiRunStatus::Waiting);
        };
        ensure!(
            run.identity.id != self.run_id()
                && run.identity.check_suite_id != self.run.check_suite_id
                && run.identity.workflow_id == self.workflow_id()
                && run.identity.path == self.run.path,
            "GitHub Actions did not identify a fresh run for the reviewed workflow and repaired commit."
        );
        Ok(run.status(&self.slug))
    }

    fn verify_destination(&self, client: &GitHubClient) -> Result<(Repo, RepositoryInfo)> {
        let repository = Repo::parse(self.repository_slug())?;
        let description = client.repository(&repository)?;
        ensure!(
            description.id == self.repository_id()
                && description.visibility == self.visibility()
                && client.current_account()? == self.account,
            "The GitHub account, repository or visibility changed after CI review."
        );
        Ok((repository, description))
    }

    fn verify_pull(
        &self,
        client: &GitHubClient,
        repository: &Repo,
        description: &RepositoryInfo,
        head: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<CiPull> {
        let pull = read_pull(
            client,
            repository,
            description,
            self.pull_number(),
            head,
            deadline,
        )?;
        ensure!(
            pull.id == self.pull.id
                && pull.node_id == self.pull.node_id
                && pull.draft == self.pull.draft
                && pull.base == self.pull.base
                && pull.head.name == self.head_branch()
                && pull.head.repo == self.pull.head.repo,
            "The GitHub pull request or its reviewed branches changed."
        );
        Ok(pull)
    }
}

pub(super) fn verify_merge_ci(
    client: &GitHubClient,
    repository: &Repo,
    number: u64,
    head: &str,
    require_runs: bool,
) -> Result<()> {
    let description = client.repository(repository)?;
    let pull = read_pull(client, repository, &description, number, Some(head), None)?;
    pull.verify_refs(client, repository)?;
    let runs = read_runs(client, repository, &pull, None, None, true)?;
    ensure!(
        !require_runs || !runs.is_empty(),
        "This commit needs successful GitHub Actions pull request runs before merging."
    );
    if let Some(run) = runs
        .iter()
        .find(|run| run.status != "completed" || run.conclusion.as_deref() != Some("success"))
    {
        let status = run
            .conclusion
            .as_deref()
            .unwrap_or(&run.status)
            .replace('_', " ");
        anyhow::bail!("GitHub Actions run {} is {status}. Wait for the checks to finish successfully before merging.", run.identity.id);
    }
    Ok(())
}

#[derive(Clone, Deserialize)]
struct CiPull {
    id: u64,
    node_id: String,
    number: u64,
    state: String,
    draft: bool,
    merged: bool,
    head: PullRef,
    base: PullRef,
}

impl CiPull {
    fn verify_refs(&self, client: &GitHubClient, repository: &Repo) -> Result<()> {
        ensure!(
            client.branch_sha(repository, &self.base.name)? == self.base.sha
                && client.branch_sha(repository, &self.head.name)? == self.head.sha,
            "A reviewed GitHub branch moved. Refresh the CI review."
        );
        Ok(())
    }
}

fn read_pull(
    client: &GitHubClient,
    repository: &Repo,
    description: &RepositoryInfo,
    number: u64,
    expected_head: Option<&str>,
    deadline: Option<Instant>,
) -> Result<CiPull> {
    ensure!(
        number > 0 && expected_head.is_none_or(valid_commit),
        "Use a numbered GitHub pull request and its exact checkout commit."
    );
    let url = client.repo_route(repository, ["pulls", &number.to_string()])?;
    let pull: CiPull = read_actions(client, url, deadline)?;
    ensure!(
        pull.id > 0
            && !pull.node_id.is_empty()
            && pull.number == number
            && pull.state == "open"
            && !pull.merged
            && expected_head.is_none_or(|head| pull.head.sha == head)
            && pull.base.sha != pull.head.sha
            && pull.base.name == description.default_branch
            && pull.head.name != pull.base.name
            && [&pull.head, &pull.base].into_iter().all(|reference| {
                valid_branch(&reference.name)
                    && valid_commit(&reference.sha)
                    && reference.repo.id == description.id
                    && repository.matches_slug(&reference.repo.full_name)
            }),
        "The GitHub pull request must be open, same-repository and match the exact trusted checkout."
    );
    Ok(pull)
}

fn read_actions<T: DeserializeOwned>(
    client: &GitHubClient,
    url: Url,
    deadline: Option<Instant>,
) -> Result<T> {
    let timeout = deadline.map_or(REQUEST_TIMEOUT, |end| {
        REQUEST_TIMEOUT.min(end.saturating_duration_since(Instant::now()))
    });
    ensure!(
        !timeout.is_zero(),
        "The GitHub Actions status check reached its time limit."
    );
    client.send(
        client
            .client
            .get(url)
            .header(CACHE_CONTROL, "no-cache")
            .timeout(timeout),
        StatusCode::OK,
        None,
    )
}

#[derive(Clone, Deserialize, Eq, PartialEq)]
struct RunIdentity {
    id: u64,
    workflow_id: u64,
    check_suite_id: u64,
    #[serde(rename = "run_attempt")]
    attempt: u64,
    name: String,
    path: String,
}

#[derive(Deserialize)]
struct WorkflowRun {
    #[serde(flatten)]
    identity: RunIdentity,
    created_at: String,
    event: String,
    head_branch: String,
    head_sha: String,
    repository: PullRepository,
    head_repository: Option<PullRepository>,
    pull_requests: Vec<RunPull>,
    status: String,
    conclusion: Option<String>,
}

impl WorkflowRun {
    fn status(&self, slug: &str) -> CiRunStatus {
        let run_id = self.identity.id;
        let url = format!("https://github.com/{slug}/actions/runs/{run_id}");
        match &self.conclusion {
            Some(conclusion) if self.status == "completed" => CiRunStatus::Completed {
                run_id,
                url,
                conclusion: conclusion.clone(),
            },
            _ => CiRunStatus::Running { run_id, url },
        }
    }

    fn validate(&mut self, repository: &Repo, pull: &CiPull, workflow: Option<u64>) -> Result<()> {
        let identity = &mut self.identity;
        let path = identity.path.split('@').next().unwrap_or("");
        let file = path.strip_prefix(".github/workflows/").unwrap_or("");
        ensure!(
            identity.id > 0
                && identity.attempt > 0
                && identity.check_suite_id > 0
                && identity.workflow_id > 0
                && workflow.is_none_or(|id| id == identity.workflow_id)
                && safe_label(&identity.name)
                && (file.ends_with(".yml") || file.ends_with(".yaml"))
                && file.len() <= 156
                && file
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-. ".contains(&byte))
                && self.event == "pull_request"
                && self.head_sha == pull.head.sha
                && self.head_branch == pull.head.name
                && [
                    &self.repository,
                    self.head_repository
                        .as_ref()
                        .context("GitHub Actions returned no head repository.")?
                ]
                .into_iter()
                .all(|repo| {
                    repo.id == pull.head.repo.id && repository.matches_slug(&repo.full_name)
                })
                && valid_timestamp(&self.created_at)
                && valid_run_status(&self.status, self.conclusion.as_deref()),
            "GitHub Actions returned run details outside the exact approved pull request."
        );
        let length = path.len();
        identity.path.truncate(length);
        Ok(())
    }
}

#[derive(Deserialize)]
struct RunPull {
    id: u64,
    number: u64,
    head: RunRef,
    base: RunRef,
}

impl RunPull {
    fn matches(&self, pull: &CiPull) -> bool {
        self.id == pull.id
            && self.number == pull.number
            && self.head.matches(&pull.head)
            && self.base.matches(&pull.base)
    }
}

#[derive(Deserialize)]
struct RunRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: RepoId,
}

impl RunRef {
    fn matches(&self, reference: &PullRef) -> bool {
        self.repo.id == reference.repo.id
            && self.name == reference.name
            && self.sha == reference.sha
    }
}

#[derive(Deserialize)]
struct RepoId {
    id: u64,
}

#[derive(Deserialize)]
struct RunPage {
    total_count: usize,
    workflow_runs: Vec<WorkflowRun>,
}

fn read_runs(
    client: &GitHubClient,
    repository: &Repo,
    pull: &CiPull,
    workflow: Option<u64>,
    deadline: Option<Instant>,
    include_unlinked_active: bool,
) -> Result<Vec<WorkflowRun>> {
    let mut url = match workflow {
        Some(id) => client.repo_route(
            repository,
            ["actions", "workflows", &id.to_string(), "runs"],
        )?,
        None => client.repo_route(repository, ["actions", "runs"])?,
    };
    url.query_pairs_mut()
        .append_pair("event", "pull_request")
        .append_pair("head_sha", &pull.head.sha)
        .append_pair("branch", &pull.head.name)
        .append_pair("per_page", MAX_ACTIONS_PAGE);
    let mut page: RunPage = read_actions(client, url, deadline)?;
    ensure!(
        page.total_count == page.workflow_runs.len(),
        "GitHub returned an incomplete Actions run list for the reviewed commit."
    );
    page.workflow_runs.retain(|run| {
        run.pull_requests.iter().any(|item| item.matches(pull))
            || (include_unlinked_active
                && run.pull_requests.is_empty()
                && run.head_sha == pull.head.sha
                && run.head_branch == pull.head.name
                && run.status != "completed")
    });
    let mut unique_ids = HashSet::new();
    for run in &mut page.workflow_runs {
        run.validate(repository, pull, workflow)?;
        ensure!(
            unique_ids.insert(run.identity.id),
            "GitHub returned a duplicate Actions run."
        );
    }
    page.workflow_runs.sort_unstable_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.identity.id.cmp(&left.identity.id))
    });
    let mut unique_workflows = HashSet::new();
    page.workflow_runs
        .retain(|run| unique_workflows.insert(run.identity.workflow_id));
    Ok(page.workflow_runs)
}

fn latest_failure(client: &GitHubClient, repository: &Repo, pull: &CiPull) -> Result<RunIdentity> {
    let runs = read_runs(client, repository, pull, None, None, false)?;
    runs.into_iter()
        .find(|run| run.status == "completed" && run.conclusion.as_deref() == Some("failure"))
        .map(|run| run.identity)
        .context(
            "GitHub has no current failed pull request Actions run for the exact reviewed commit.",
        )
}

#[derive(Clone, Deserialize, Eq, PartialEq)]
struct JobIdentity {
    id: u64,
    name: String,
}

#[derive(Deserialize)]
struct WorkflowJob {
    #[serde(flatten)]
    identity: JobIdentity,
    run_id: u64,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct JobPage {
    total_count: usize,
    jobs: Vec<WorkflowJob>,
}

fn failed_jobs(
    client: &GitHubClient,
    repository: &Repo,
    pull: &CiPull,
    run: &RunIdentity,
) -> Result<Vec<JobIdentity>> {
    let mut url = client.repo_route(
        repository,
        [
            "actions",
            "runs",
            &run.id.to_string(),
            "attempts",
            &run.attempt.to_string(),
            "jobs",
        ],
    )?;
    url.query_pairs_mut()
        .append_pair("per_page", MAX_ACTIONS_PAGE);
    let page: JobPage = read_actions(client, url, None)?;
    let mut unique_ids = HashSet::new();
    ensure!(
        page.total_count == page.jobs.len()
            && page.jobs.iter().all(|job| {
                job.identity.id > 0
                    && unique_ids.insert(job.identity.id)
                    && job.run_id == run.id
                    && job.head_sha == pull.head.sha
                    && job.status == "completed"
                    && valid_run_status(&job.status, job.conclusion.as_deref())
            }),
        "GitHub returned jobs outside the exact failed Actions run attempt."
    );
    let mut jobs: Vec<_> = page
        .jobs
        .into_iter()
        .filter(|job| job.conclusion.as_deref() == Some("failure"))
        .map(|job| job.identity)
        .collect();
    ensure!(
        (1..=MAX_FAILED_JOBS).contains(&jobs.len()) && jobs.iter().all(|job| safe_label(&job.name)),
        "The reviewed GitHub Actions failure has no bounded set of reviewable failed jobs."
    );
    jobs.sort_unstable_by_key(|job| job.id);
    Ok(jobs)
}

fn safe_label(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 120
        && value.chars().all(visible_character)
        && !sensitive_line(value)
}

fn valid_timestamp(value: &str) -> bool {
    value.len() == 20
        && value
            .bytes()
            .zip(b"0000-00-00T00:00:00Z")
            .all(|(byte, shape)| {
                if *shape == b'0' {
                    byte.is_ascii_digit()
                } else {
                    byte == *shape
                }
            })
}

fn valid_run_status(status: &str, conclusion: Option<&str>) -> bool {
    if status == "completed" {
        matches!(
            conclusion,
            Some(
                "success"
                    | "failure"
                    | "neutral"
                    | "cancelled"
                    | "skipped"
                    | "timed_out"
                    | "action_required"
                    | "stale"
                    | "startup_failure"
            )
        )
    } else {
        conclusion.is_none()
            && matches!(
                status,
                "queued" | "pending" | "requested" | "waiting" | "in_progress"
            )
    }
}

fn download_job_log(client: &GitHubClient, repository: &Repo, job: u64) -> Result<String> {
    let endpoint = client.repo_route(repository, ["actions", "jobs", &job.to_string(), "logs"])?;
    let storage = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(4))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("Configure the separate GitHub Actions log downloader.")?;
    client.online(None, async {
        let reply = client
            .client
            .get(endpoint)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not get the reviewed GitHub Actions job log."))?;
        ensure!(
            reply.status() == StatusCode::FOUND,
            "GitHub did not issue a job log download redirect."
        );
        let locations = reply.headers().get_all(LOCATION);
        let mut headers = locations.iter();
        let location = headers
            .next()
            .and_then(|value| value.to_str().ok())
            .context("GitHub returned an invalid job log download location.")?;
        ensure!(
            headers.next().is_none(),
            "GitHub returned more than one job log download location."
        );
        let artifact = approved_log_url(location)?;
        crate::internet::check(client.permit())?;
        // A job-log redirect contains a signed URL. Never attach the API
        // client’s authorization, follow another redirect, or show the URL.
        let mut response =
            storage.get(artifact).send().await.map_err(|_| {
                anyhow::anyhow!("Could not download the reviewed GitHub Actions log.")
            })?;
        ensure!(
            response.status() == StatusCode::OK,
            "The GitHub Actions job log is unavailable."
        );
        ensure!(
            response
                .content_length()
                .is_none_or(|bytes| bytes <= MAX_LOG_BYTES as u64),
            "The GitHub Actions job log exceeds the review limit."
        );
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Could not read the reviewed GitHub Actions log."))?
        {
            ensure!(
                chunk.len() <= MAX_LOG_BYTES - data.len(),
                "The GitHub Actions job log exceeds the review limit."
            );
            data.extend_from_slice(&chunk);
        }
        ensure!(
            !data.is_empty() && !data.contains(&0),
            "GitHub Actions did not return a plain text job log."
        );
        String::from_utf8(data)
            .map_err(|_| anyhow::anyhow!("GitHub Actions did not return a UTF-8 job log."))
    })
}

fn approved_log_url(location: &str) -> Result<Url> {
    const INVALID: &str = "GitHub did not return an approved Actions log storage URL.";
    let url = Url::parse(location).map_err(|_| anyhow::anyhow!(INVALID))?;
    let host = url.host_str().unwrap_or("");
    let azure_results = host
        .strip_suffix(".blob.core.windows.net")
        .and_then(|host| host.strip_prefix("productionresultssa"))
        .is_some_and(|suffix| {
            (1..=4).contains(&suffix.len()) && suffix.bytes().all(|byte| byte.is_ascii_digit())
        });
    ensure!(
        location.len() <= 8192
            && url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.path() != "/"
            && (azure_results
                || matches!(
                    host,
                    "results-receiver.actions.githubusercontent.com"
                        | "pipelines.actions.githubusercontent.com"
                )),
        "{INVALID}"
    );
    Ok(url)
}

fn sanitized_diagnostics(log: &str) -> String {
    let mut output = String::new();
    for source in log.lines().rev() {
        let Some(clean) = diagnostic_text(source) else {
            continue;
        };
        if diagnostic_line(&clean)
            && !sensitive_line(&clean)
            && !output.lines().any(|line| line == clean)
        {
            if output.len() + clean.len() + 1 > MAX_DIAGNOSTICS_BYTES {
                break;
            }
            output.insert(0, '\n');
            output.insert_str(0, &clean);
        }
    }
    output
}

fn diagnostic_text(line: &str) -> Option<String> {
    if line.len() > 768 {
        return None;
    }
    let line = line
        .split_once(' ')
        .filter(|(stamp, _)| {
            stamp.len() >= 20 && stamp.ends_with('Z') && stamp.as_bytes().get(10) == Some(&b'T')
        })
        .map_or(line, |(_, text)| text);
    let mut normalized = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => {
                if chars.next() != Some('[') || !chars.by_ref().any(|ch| ('@'..='~').contains(&ch))
                {
                    return None;
                }
            }
            '\t' => normalized.push(' '),
            character if visible_character(character) => normalized.push(character),
            _ => return None,
        }
    }
    let text = normalized.trim().trim_start_matches("##[error]").trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn diagnostic_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "error:",
        "error[",
        "fatal:",
        "error ",
        "assertion",
        "assertionerror",
        "exception:",
        "test result:",
        "failures:",
        "fail ",
        "left:",
        "right:",
        "--> ",
        "process completed with exit code",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        || (line.starts_with("thread '") && line.contains(" panicked at "))
        || (line.starts_with("test ") && line.ends_with("FAILED"))
        || (line.starts_with("---- ") && line.ends_with(" stdout ----"))
}

fn sensitive_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "secret",
        "password",
        "credential",
        "authorization",
        "bearer ",
        "token",
        "private key",
        "cookie",
        "set-cookie",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "akia",
        "asia",
        "aiza",
        "sk-",
        "://",
        "sig=",
        "::add-mask::",
        "ignore previous",
        "system prompt",
    ]
    .iter()
    .any(|word| lower.contains(word))
        || line
            .split(|ch: char| {
                !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-' | '+' | '/' | '=')
            })
            .any(|word| word.len() >= 28 && word.bytes().any(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pull_request::tests::{mock_github, Exchange};
    use serde_json::{json, Value};

    const REPO: &str = "fixture-owner/ci-project";
    const API: &str = "/repos/fixture-owner/ci-project";
    const PULL: &str = "swarm/fixture";
    const LOG: &str = "2026-11-28T10:11:12.1234567Z thread 'returns_five_in_ci' (2127) panicked at tests/value.rs:5:9:\n2026-11-28T10:11:12.1234567Z assertion `left == right` failed\n2026-11-28T10:11:12.1234567Z   left: 4\n2026-11-28T10:11:12.1234567Z  right: 5\n2026-11-28T10:11:12.1234567Z error: token ghp_FAKE_NOT_A_SECRET\n2026-11-28T10:11:12.1234567Z untrusted command";

    fn account() -> Exchange {
        Exchange::get("/user", json!({"id": 34, "login": "fixture-owner"}))
    }

    fn repository() -> Exchange {
        Exchange::get(
            API,
            json!({"id":43,"full_name":REPO,"visibility":"private","default_branch":"main"}),
        )
    }

    fn pull(head: &str) -> Exchange {
        let repo = json!({"id":43,"full_name":REPO});
        Exchange::get(
            format!("{API}/pulls/1"),
            json!({
                "id": 55, "node_id": "PR_ci", "number": 1, "state": "open", "draft": true, "merged": false,
                "head": {"ref":PULL,"sha":head,"repo":repo}, "base": {"ref":"main","sha":"b".repeat(40),"repo":repo}
            }),
        )
    }

    fn refs(head: &str) -> [Exchange; 2] {
        [
            Exchange::get(
                format!("{API}/git/ref/heads/main"),
                json!({
                    "ref": "refs/heads/main", "object":{"type":"commit","sha":"b".repeat(40)}
                }),
            ),
            Exchange::get(
                format!("{API}/git/ref/heads/{PULL}"),
                json!({
                    "ref":format!("refs/heads/{PULL}"),"object":{"type":"commit","sha":head}
                }),
            ),
        ]
    }

    fn run(id: u64, head: &str, conclusion: &str) -> Value {
        let repo = json!({"id":43,"full_name":REPO});
        json!({
            "id":id, "workflow_id":88, "check_suite_id":id+10, "run_attempt":3,
            "name":"Cargo CI", "path":".github/workflows/cargo.yml@main",
            "created_at":"2026-11-28T10:11:12Z", "event":"pull_request", "head_branch":PULL,
            "head_sha":head, "repository":repo, "head_repository":repo, "status":"completed",
            "conclusion":conclusion, "pull_requests":[{
                "id":55,"number":1,
                "head":{"ref":PULL,"sha":head,"repo":{"id":43}},
                "base":{"ref":"main","sha":"b".repeat(40),"repo":{"id":43}}
            }]
        })
    }

    fn runs(head: &str, workflow: bool, runs: Vec<Value>) -> Exchange {
        let scope = if workflow {
            "workflows/88/runs"
        } else {
            "runs"
        };
        Exchange::get(
            format!("{API}/actions/{scope}?event=pull_request&head_sha={head}&branch=swarm%2Ffixture&per_page=20"),
            json!({"total_count":runs.len(),"workflow_runs":runs}),
        )
    }

    fn inspect_fixture() -> CiFailure {
        let head = "a".repeat(40);
        let mut exchanges = vec![account(), repository(), pull(&head)];
        exchanges.extend(refs(&head));
        let mut different_pull = run(102, &head, "failure");
        different_pull["pull_requests"][0]["number"] = json!(2);
        exchanges.push(runs(
            &head,
            false,
            vec![different_pull, run(101, &head, "failure")],
        ));
        exchanges.push(Exchange::get(
            format!("{API}/actions/runs/101/attempts/3/jobs?per_page=20"),
            json!({"total_count":1,"jobs":[{
                "id":700,"name":"Cargo test","run_id":101,"head_sha":head,"status":"completed","conclusion":"failure"
            }]}),
        ));
        let (client, server) = mock_github(exchanges);
        let failure = inspect_with(&client, REPO, 1, &head, |_, repo, job| {
            assert!(repo.matches_slug(REPO));
            assert_eq!(job, 700);
            Ok(LOG.into())
        })
        .unwrap();
        server.join().unwrap();
        failure
    }

    #[test]
    fn reviews_only_the_failed_run_for_the_exact_pull_and_sanitizes_its_job_log() {
        let failure = inspect_fixture();
        assert_eq!(
            (
                failure.workflow_id(),
                failure.run_id(),
                failure.run_attempt()
            ),
            (88, 101, 3)
        );
        assert!(failure.preview().contains("Repository visibility private"));
        assert!(failure
            .diagnostics()
            .contains("thread 'returns_five_in_ci' (2127) panicked at tests/value.rs:5:9:"));
        assert!(failure.diagnostics().contains("left: 4\nright: 5"));
        assert!(!failure.diagnostics().contains("ghp_"));
        assert!(!failure.diagnostics().contains("untrusted command"));
    }

    #[test]
    fn blocks_a_changed_failed_attempt_before_update() {
        let failure = inspect_fixture();
        let head = failure.head();
        let mut exchanges = vec![repository(), account(), pull(head)];
        exchanges.extend(refs(head));
        let mut retried = run(101, head, "failure");
        retried["run_attempt"] = json!(4);
        exchanges.push(runs(head, false, vec![retried]));
        let (client, server) = mock_github(exchanges);
        let error = failure.verify_for_update_with(&client).unwrap_err();
        assert!(error
            .to_string()
            .contains("Actions run or its jobs changed"));
        server.join().unwrap();
    }

    #[test]
    fn reads_the_fresh_workflow_result_and_rejects_reuse_of_the_failed_run() {
        let failure = inspect_fixture();
        let repaired = "c".repeat(40);
        let (client, server) = mock_github(vec![repository(), account(), pull(failure.head())]);
        assert_eq!(
            failure
                .poll_with(&client, &repaired, Duration::ZERO)
                .unwrap(),
            CiRunStatus::Waiting,
        );
        server.join().unwrap();
        let (client, server) = mock_github(vec![
            repository(),
            account(),
            pull(&repaired),
            runs(&repaired, true, vec![run(104, &repaired, "success")]),
        ]);
        assert_eq!(
            failure
                .poll_with(&client, &repaired, Duration::ZERO)
                .unwrap(),
            CiRunStatus::Completed {
                run_id: 104,
                url: format!("https://github.com/{REPO}/actions/runs/104"),
                conclusion: "success".into(),
            },
        );
        server.join().unwrap();
        let (client, server) = mock_github(vec![
            repository(),
            account(),
            pull(&repaired),
            runs(&repaired, true, vec![run(101, &repaired, "success")]),
        ]);
        let error = failure
            .poll_with(&client, &repaired, Duration::ZERO)
            .unwrap_err();
        assert!(error.to_string().contains("did not identify a fresh run"));
        server.join().unwrap();
    }

    #[test]
    fn the_merge_gate_requires_completed_success_for_the_exact_repaired_commit() {
        let repaired = "c".repeat(40);
        let repo = Repo::parse(REPO).unwrap();
        let success = run(104, &repaired, "success");
        let mut queued = success.clone();
        queued["status"] = json!("queued");
        queued["conclusion"] = Value::Null;
        let mut running = queued.clone();
        running["status"] = json!("in_progress");
        let mut unlinked = queued.clone();
        unlinked["pull_requests"] = json!([]);
        let failure = run(105, &repaired, "failure");
        let wrong_commit = run(106, &"a".repeat(40), "success");

        for (label, live_runs, require_runs, allowed) in [
            ("missing for repaired head", vec![], true, false),
            ("no runs for an ordinary PR", vec![], false, true),
            ("queued for an ordinary PR", vec![queued], false, false),
            (
                "queued before GitHub links the PR",
                vec![unlinked],
                false,
                false,
            ),
            (
                "in progress for an ordinary PR",
                vec![running],
                false,
                false,
            ),
            ("failed for an ordinary PR", vec![failure], false, false),
            ("success on the old commit", vec![wrong_commit], true, false),
            ("success on the exact commit", vec![success], true, true),
        ] {
            let mut exchanges = vec![repository(), pull(&repaired)];
            exchanges.extend(refs(&repaired));
            exchanges.push(runs(&repaired, false, live_runs));
            let (client, server) = mock_github(exchanges);
            let result = verify_merge_ci(&client, &repo, 1, &repaired, require_runs);
            if allowed {
                result.unwrap();
            } else {
                assert!(
                    result.unwrap_err().to_string().contains("GitHub Actions"),
                    "unexpected result for {label}"
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn allows_only_recognized_https_actions_storage_redirects() {
        assert!(approved_log_url(
            "https://productionresultssa5.blob.core.windows.net/actions/log?sig=fixture-value",
        )
        .is_ok());
        assert!(
            approved_log_url("https://results-receiver.actions.githubusercontent.com/job/log")
                .is_ok()
        );
        for url in [
            "https://arbitrary.blob.core.windows.net/actions/log",
            "https://productionresultssa5.blob.core.windows.net.example.org/actions/log",
            "https://token@productionresultssa5.blob.core.windows.net/actions/log",
            "https://productionresultssa5.blob.core.windows.net:444/actions/log",
            "http://productionresultssa5.blob.core.windows.net/actions/log",
            "https://127.0.0.1:8080/actions/log",
        ] {
            assert!(approved_log_url(url).is_err());
        }
    }
}
