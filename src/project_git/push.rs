//! Publish reviewed commits to precisely scoped GitHub feature branches.

use super::{
    execute_command,
    pull_checkout::{directory_identity, verify_commit_chain},
    validate_oid, Git,
};
use crate::{project_files::ProjectFolder, project_pull_request::GitHubClient};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{self, File},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GitHubRepository {
    slug: String,
    url: String,
}

impl GitHubRepository {
    fn parse(url: &str) -> Result<Self> {
        let path = url
            .strip_prefix("https://github.com/")
            .context("Set origin to an HTTPS GitHub repository to publish swarm changes.")?;
        let (owner, name) = path
            .split_once('/')
            .context("Use an origin of the form https://github.com/owner/repo.git.")?;
        let repo = name.strip_suffix(".git").unwrap_or(name);
        ensure!(
            (1..=39).contains(&owner.len())
                && owner.as_bytes()[0].is_ascii_alphanumeric()
                && owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
                && owner
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && !owner.contains("--")
                && (1..=100).contains(&repo.len())
                && !matches!(repo, "." | "..")
                && repo
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "Use a plain GitHub owner and repository in the HTTPS origin."
        );
        let slug = format!("{owner}/{repo}");
        Ok(Self {
            url: format!("https://github.com/{slug}.git"),
            slug,
        })
    }

    pub(crate) fn slug(&self) -> &str {
        &self.slug
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

pub(crate) struct PushProposal {
    destination: Destination,
    review: String,
}

impl PushProposal {
    pub(crate) fn review(&self) -> &str {
        &self.review
    }
}

pub(crate) struct FeatureUpdateTarget {
    pub repository_slug: String,
    pub repository_id: u64,
    pub visibility: String,
    pub account: String,
    pub branch: String,
    pub previous: String,
    pub base_branch: String,
    pub base_commit: String,
}

pub(crate) struct FeatureUpdateProposal {
    destination: Destination,
    previous: String,
    git_directory: File,
    review: String,
}

impl FeatureUpdateProposal {
    pub(crate) fn review(&self) -> &str {
        &self.review
    }
}

#[derive(Clone)]
struct Destination {
    folder: Arc<ProjectFolder>,
    local_branch: String,
    repository: GitHubRepository,
    repository_id: u64,
    visibility: String,
    branch: String,
    commit: String,
    base: Base,
    account: String,
}

#[derive(Clone)]
pub(crate) struct PublishedBranch(Destination);

impl PublishedBranch {
    pub(crate) fn repository(&self) -> &GitHubRepository {
        &self.0.repository
    }

    pub(crate) fn repository_id(&self) -> u64 {
        self.0.repository_id
    }

    pub(crate) fn visibility(&self) -> &str {
        &self.0.visibility
    }

    pub(crate) fn branch(&self) -> &str {
        &self.0.branch
    }

    pub(crate) fn commit(&self) -> &str {
        &self.0.commit
    }

    pub(crate) fn base_branch(&self) -> &str {
        &self.0.base.branch
    }

    pub(crate) fn base_commit(&self) -> &str {
        &self.0.base.commit
    }

    pub(crate) fn account(&self) -> &str {
        &self.0.account
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Base {
    branch: String,
    commit: String,
}

struct RemoteState {
    base: Base,
    feature_commit: Option<String>,
}

pub(crate) fn prepare_push(
    root: &Path,
    exact_commit: &str,
    branch_suffix: &str,
) -> Result<Option<PushProposal>> {
    let suffix =
        Uuid::parse_str(branch_suffix).context("Invalid identifier for the swarm branch.")?;
    let branch = format!("swarm/{}", suffix.simple());
    let folder = Arc::new(ProjectFolder::select(root)?);
    let git = Git::open(folder.path())?;
    let Some(repository) = configured_origin(&git)? else {
        return Ok(None);
    };
    let local = checked_out_commit(&git, exact_commit)?;
    let github = GitHubClient::open()?;
    let account = github.account()?;
    let (repository_id, visibility) = github.push_repository(repository.slug())?;
    let header = github.push_header();
    let transport = Transport::create(
        &git,
        Endpoint::GitHub {
            repository: &repository,
            header: &header,
            permit: github.permit(),
        },
    )?;
    let base = verify_initial_remote(&transport, &local, &branch)?;
    let review = format!(
        "GitHub account {account}\nRemote {}\nVisibility {visibility}\nNew branch {branch}\nCommit {exact_commit}\nBase branch {}\nBase commit {}",
        repository.url(),
        base.branch,
        base.commit,
    );
    Ok(Some(PushProposal {
        destination: Destination {
            folder,
            local_branch: local.branch,
            repository,
            repository_id,
            visibility,
            branch,
            commit: exact_commit.into(),
            base,
            account,
        },
        review,
    }))
}

pub(crate) fn push(proposal: PushProposal) -> Result<PublishedBranch> {
    let destination = proposal.destination;
    let git = verify_checkout(&destination, &destination.base.commit)?;
    let github = verify_remote_authority(&destination)?;
    let header = github.push_header();
    let transport = Transport::create(
        &git,
        Endpoint::GitHub {
            repository: &destination.repository,
            header: &header,
            permit: github.permit(),
        },
    )?;
    verify_remote(&transport, &destination, None)?;
    verify_local_head(&git, &destination, &destination.base.commit)?;
    transport.create_branch(&destination.branch, &destination.commit)?;
    Ok(PublishedBranch(destination))
}

pub(crate) fn verify_destination(published: &PublishedBranch) -> Result<()> {
    verify_checkout(&published.0, published.base_commit())?;
    Ok(())
}

pub(crate) fn prepare_feature_update(
    root: &Path,
    exact_commit: &str,
    target: FeatureUpdateTarget,
) -> Result<FeatureUpdateProposal> {
    validate_update_target(exact_commit, &target)?;
    let folder = Arc::new(ProjectFolder::select(root)?);
    let git = Git::open(folder.path())?;
    let repository =
        configured_origin(&git)?.context("Set the reviewed GitHub repository as origin.")?;
    ensure!(
        repository
            .slug()
            .eq_ignore_ascii_case(&target.repository_slug),
        "The GitHub origin differs from the reviewed pull request repository."
    );
    let local = checked_out_commit(&git, exact_commit)?;
    ensure!(
        local.parent == target.previous,
        "The approved CI fix must directly extend the exact reviewed feature head."
    );
    let revision = git.revision()?;
    ensure!(
        revision.branch == local.branch && revision.head == exact_commit,
        "The local branch changed while preparing the feature update."
    );
    verify_commit_chain(&git, &revision, &target.previous, &target.base_commit)?;
    let destination = Destination {
        folder,
        local_branch: local.branch,
        repository,
        repository_id: target.repository_id,
        visibility: target.visibility,
        branch: target.branch,
        commit: exact_commit.into(),
        base: Base {
            branch: target.base_branch,
            commit: target.base_commit,
        },
        account: target.account,
    };
    let github = verify_remote_authority(&destination)?;
    let header = github.push_header();
    let transport = Transport::create(
        &git,
        Endpoint::GitHub {
            repository: &destination.repository,
            header: &header,
            permit: github.permit(),
        },
    )?;
    verify_remote(&transport, &destination, Some(&target.previous))?;
    let review = format!(
        "Fast-forward the existing feature branch after the CI repair\nGitHub account {}\nRemote {}\nVisibility {}\nFeature branch {}\nCurrent commit {}\nApproved commit {}\nDefault branch {}\nBase commit {}",
        destination.account,
        destination.repository.url(),
        destination.visibility,
        destination.branch,
        target.previous,
        destination.commit,
        destination.base.branch,
        destination.base.commit,
    );
    Ok(FeatureUpdateProposal {
        destination,
        previous: target.previous,
        git_directory: git.directory_handle.try_clone()?,
        review,
    })
}

pub(crate) fn update_feature(
    proposal: FeatureUpdateProposal,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<String> {
    let FeatureUpdateProposal {
        destination,
        previous,
        git_directory,
        ..
    } = proposal;
    let git = verify_checkout(&destination, &previous)?;
    ensure!(
        directory_identity(&git.directory_handle)? == directory_identity(&git_directory)?,
        "The local Git repository changed after the feature update review."
    );
    let github = verify_remote_authority(&destination)?;
    let header = github.push_header();
    let transport = Transport::create(
        &git,
        Endpoint::GitHub {
            repository: &destination.repository,
            header: &header,
            permit: github.permit(),
        },
    )?;
    verify_remote(&transport, &destination, Some(&previous))?;
    verify_local_head(&git, &destination, &previous)?;
    transport.advance_branch(
        &destination.branch,
        &previous,
        &destination.commit,
        before_write,
    )?;
    Ok(destination.commit)
}

fn validate_update_target(exact_commit: &str, target: &FeatureUpdateTarget) -> Result<()> {
    validate_oid(exact_commit)?;
    validate_oid(&target.previous)?;
    validate_oid(&target.base_commit)?;
    ensure!(
        exact_commit != target.previous
            && target.previous != target.base_commit
            && safe_feature_branch(&target.branch)
            && safe_branch(&target.base_branch)
            && target.base_branch != target.branch
            && target.repository_id != 0,
        "The reviewed feature branch, base, or CI fix commit is invalid."
    );
    Ok(())
}

struct LocalCommit {
    branch: String,
    parent: String,
}

fn checked_out_commit(git: &Git, expected: &str) -> Result<LocalCommit> {
    validate_oid(expected)?;
    let (branch, head) = git.checked_out_head()?;
    ensure!(
        head == expected,
        "The local Git branch moved after the reviewed commit."
    );
    Ok(LocalCommit {
        branch,
        parent: git.sole_parent(expected)?,
    })
}

fn verify_checkout(destination: &Destination, expected_parent: &str) -> Result<Git> {
    let folder = ProjectFolder::select(destination.folder.path())?;
    ensure!(
        folder.same_folder(&destination.folder)?,
        "The trusted folder changed after the publishing review."
    );
    let git = Git::open(folder.path())?;
    ensure!(
        configured_origin(&git)?.as_ref() == Some(&destination.repository),
        "The GitHub origin changed after the publishing review."
    );
    verify_local_head(&git, destination, expected_parent)?;
    Ok(git)
}

fn verify_local_head(git: &Git, destination: &Destination, expected_parent: &str) -> Result<()> {
    let local = checked_out_commit(git, &destination.commit)?;
    ensure!(
        local.branch == destination.local_branch && local.parent == expected_parent,
        "The reviewed local branch or commit base changed. Request a new publishing review."
    );
    Ok(())
}

fn verify_remote_authority(destination: &Destination) -> Result<GitHubClient> {
    let github = GitHubClient::open()?;
    ensure!(
        github.account()? == destination.account,
        "The authenticated GitHub account changed after the publishing review."
    );
    let (id, visibility) = github.push_repository(destination.repository.slug())?;
    ensure!(
        id == destination.repository_id && visibility == destination.visibility,
        "The GitHub repository identity or visibility changed after the publishing review."
    );
    Ok(github)
}

pub(super) fn configured_origin(git: &Git) -> Result<Option<GitHubRepository>> {
    let path = git.directory.join("config");
    let read = |key| -> Result<Option<GitHubRepository>> {
        let Some(value) = git.config_query(&path, &["--null", "--get-all", key])? else {
            return Ok(None);
        };
        let url = value
            .strip_suffix(&[0])
            .filter(|url| !url.contains(&0))
            .context("Configure exactly one GitHub origin URL for swarm publishing.")?;
        let url = std::str::from_utf8(url).context("The GitHub origin URL must be text.")?;
        GitHubRepository::parse(url).map(Some)
    };
    let origin = read("remote.origin.url")?;
    if let Some(push_url) = read("remote.origin.pushurl")? {
        ensure!(
            origin.as_ref() == Some(&push_url),
            "The configured GitHub push URL must match origin for swarm publishing."
        );
    }
    Ok(origin)
}

fn verify_initial_remote(
    transport: &Transport<'_>,
    local: &LocalCommit,
    branch: &str,
) -> Result<Base> {
    let remote = transport.remote_state(branch)?;
    ensure!(
        remote.base.commit == local.parent,
        "The reviewed commit must be directly based on the GitHub default branch. Publishing would include other history or the remote base moved."
    );
    ensure!(
        remote.feature_commit.is_none(),
        "The proposed GitHub branch already exists. Request a fresh publishing review."
    );
    Ok(remote.base)
}

fn verify_remote(
    transport: &Transport<'_>,
    destination: &Destination,
    expected_feature: Option<&str>,
) -> Result<()> {
    let remote = transport.remote_state(&destination.branch)?;
    ensure!(
        remote.base == destination.base,
        "The GitHub default branch changed after review. Request a new publishing review."
    );
    ensure!(
        remote.feature_commit.as_deref() == expected_feature,
        "{}",
        if expected_feature.is_some() {
            "The reviewed GitHub feature branch changed. Request a new feature update review."
        } else {
            "The proposed GitHub branch already exists. Request a fresh publishing review."
        }
    );
    Ok(())
}

enum Endpoint<'a> {
    GitHub {
        repository: &'a GitHubRepository,
        header: &'a str,
        permit: &'a CancellationToken,
    },
    #[cfg(test)]
    Local(&'a Path),
}

struct Transport<'a> {
    git: &'a Git,
    endpoint: Endpoint<'a>,
}

impl<'a> Transport<'a> {
    fn create(git: &'a Git, endpoint: Endpoint<'a>) -> Result<Self> {
        let transport = git.scratch.path().join("transport");
        fs::create_dir(&transport)?;
        fs::create_dir(transport.join("refs"))?;
        fs::create_dir(transport.join("objects"))?;
        fs::write(transport.join("HEAD"), "ref: refs/heads/unused\n")?;
        // Ref discovery uses only the isolated repo and immutable source objects.
        // A shallow boundary can hide history from the single-parent check.
        let shallow = git.directory.join("shallow");
        ensure!(
            matches!(fs::symlink_metadata(&shallow), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
            "Publishing requires a complete local Git checkout."
        );
        Ok(Self { git, endpoint })
    }

    fn remote_state(&self, branch: &str) -> Result<RemoteState> {
        let feature_ref = format!("refs/heads/{branch}");
        let out = self.run(&["ls-remote", "--symref"], &["HEAD", &feature_ref])?;
        parse_remote(&out, &feature_ref)
    }

    fn create_branch(&self, branch: &str, commit: &str) -> Result<()> {
        self.push_branch(branch, commit, None)
    }

    fn advance_branch(
        &self,
        branch: &str,
        previous: &str,
        commit: &str,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        validate_oid(previous)?;
        ensure!(
            safe_feature_branch(branch)
                && previous != commit
                && self.git.sole_parent(commit)? == previous,
            "Only a direct fast-forward of the reviewed GitHub feature branch is supported."
        );
        before_write()?;
        self.push_branch(branch, commit, Some(previous))
    }

    fn push_branch(&self, branch: &str, commit: &str, previous: Option<&str>) -> Result<()> {
        let reference = format!("refs/heads/{branch}");
        let refspec = format!("{commit}:{reference}");
        let old = previous.unwrap_or_default();
        // A non-empty lease is only reachable through advance_branch, which
        // first proves the approved commit is an immutable child of the exact lease.
        let lease = format!("--force-with-lease={reference}:{old}");
        let out = self.run(
            &[
                "push",
                "--porcelain",
                "--no-verify",
                "--no-signed",
                "--no-follow-tags",
                "--recurse-submodules=no",
                &lease,
            ],
            &[&refspec],
        )?;
        let out = std::str::from_utf8(&out).context("Read Git push receipt.")?;
        let mut updates = out.lines().filter(|line| line.contains('\t'));
        let expected = format!("*\t{refspec}\t[new branch]");
        let expected_advance = format!(" \t{refspec}\t");
        let confirmed = updates.next().is_some_and(|line| {
            if previous.is_some() {
                line.starts_with(&expected_advance)
            } else {
                line == expected
            }
        });
        ensure!(
            confirmed && updates.next().is_none(),
            "Git did not confirm the reviewed branch update. Check GitHub before retrying."
        );
        Ok(())
    }

    fn run(&self, operation: &[&str], ref_args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = self.git.base();
        cmd.arg("--no-pager")
            .arg("--git-dir")
            .arg(self.git.scratch.path().join("transport"))
            .env("GIT_OBJECT_DIRECTORY", self.git.directory.join("objects"))
            .args([
                "-c",
                "protocol.allow=never",
                "-c",
                "credential.helper=",
                "-c",
                "http.followRedirects=false",
                "-c",
                "http.sslVerify=true",
                "-c",
                "http.lowSpeedLimit=32",
                "-c",
                "http.lowSpeedTime=20",
                "-c",
                "push.negotiate=false",
            ]);
        let permit = match self.endpoint {
            Endpoint::GitHub {
                repository,
                header,
                permit,
            } => {
                // Passing auth in the process environment keeps it out of argv and
                // leaves all persisted Git config and credential helpers untouched.
                cmd.env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                    .env("GIT_CONFIG_VALUE_0", header)
                    .args(["-c", "protocol.https.allow=always"])
                    .args(operation)
                    .arg(repository.url());
                Some(permit)
            }
            #[cfg(test)]
            Endpoint::Local(path) => {
                cmd.args(["-c", "protocol.file.allow=always"])
                    .args(operation)
                    .arg(path);
                None
            }
        };
        cmd.args(ref_args);
        let timeout = Duration::from_secs(if operation[0] == "push" { 45 } else { 25 });
        let (status, out, _) = execute_command(cmd, None, Some(timeout), permit)?;
        ensure!(
            status.success(),
            "GitHub {} failed. Check repository access and whether the branch already exists.",
            operation[0]
        );
        Ok(out)
    }
}

fn parse_remote(out: &[u8], feature_ref: &str) -> Result<RemoteState> {
    let text = std::str::from_utf8(out).context("Invalid GitHub ref data.")?;
    let (mut base_branch, mut base_commit, mut feature_commit) = (None, None, None);
    for line in text.lines() {
        let (value, name) = line.split_once('\t').context("Invalid GitHub ref data.")?;
        match name {
            "HEAD" => {
                if let Some(reference) = value.strip_prefix("ref: refs/heads/") {
                    ensure!(base_branch.is_none(), "Duplicate GitHub default branch.");
                    ensure!(
                        safe_branch(reference),
                        "Unsupported GitHub default branch name."
                    );
                    base_branch = Some(reference.to_owned());
                } else {
                    ensure!(base_commit.is_none(), "Duplicate GitHub default commit.");
                    validate_oid(value)?;
                    base_commit = Some(value.to_owned());
                }
            }
            name if name == feature_ref => {
                ensure!(feature_commit.is_none(), "Duplicate GitHub feature branch.");
                validate_oid(value)?;
                feature_commit = Some(value.to_owned());
            }
            _ => bail!("Unexpected GitHub ref data."),
        }
    }
    Ok(RemoteState {
        base: Base {
            branch: base_branch.context("GitHub did not report a default branch.")?,
            commit: base_commit.context("GitHub did not report a default commit.")?,
        },
        feature_commit,
    })
}

fn safe_branch(branch: &str) -> bool {
    branch.len() <= 128
        && branch.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && !part.contains("..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        })
}

fn safe_feature_branch(branch: &str) -> bool {
    branch.strip_prefix("swarm/").is_some_and(|suffix| {
        Uuid::parse_str(suffix).is_ok_and(|id| id.simple().to_string() == suffix)
    })
}

#[cfg(all(test, windows))]
pub(crate) fn fixture_push_proposal(root: &Path) -> Result<PushProposal> {
    Ok(PushProposal {
        destination: Destination {
            folder: Arc::new(ProjectFolder::select(root)?),
            local_branch: "refs/heads/main".into(),
            repository: GitHubRepository::parse("https://github.com/fixture/project.git")?,
            repository_id: 1,
            visibility: "private".into(),
            branch: "swarm/faf3598cdfc043fea865c66c20fc71ee".into(),
            commit: "1".repeat(40),
            base: Base {
                branch: "main".into(),
                commit: "2".repeat(40),
            },
            account: "fixture-user".into(),
        },
        review: "Push a new feature branch to https://github.com/fixture/project.git".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::{super::tests::Fixture, *};

    const FEATURE: &str = "swarm/faf3598cdfc043fea865c66c20fc71ee";

    #[test]
    fn only_accepts_an_unambiguous_https_github_origin() -> Result<()> {
        assert_eq!(
            GitHubRepository::parse("https://github.com/School-Demos/Sample.repo")?.url(),
            "https://github.com/School-Demos/Sample.repo.git"
        );
        for url in [
            "git@github.com:owner/repo.git",
            "https://github.com.example/owner/repo.git",
            "https://token@github.com/owner/repo.git",
            "https://github.com/owner/repo.git?query=yes",
            "https://github.com/owner/repo%2Finjected",
            "https://github.com/owner/..",
            "https://github.com/owner/repo/elsewhere",
        ] {
            assert!(GitHubRepository::parse(url).is_err(), "{url}");
        }
        let fixture = Fixture::setup()?;
        assert!(configured_origin(&Git::open(fixture.path())?)?.is_none());
        fixture.git(&["remote", "add", "origin", "https://github.com/owner/repo"])?;
        assert_eq!(
            configured_origin(&Git::open(fixture.path())?)?
                .context("Missing fixture origin.")?
                .slug(),
            "owner/repo"
        );
        fixture.git(&[
            "config",
            "--add",
            "remote.origin.pushurl",
            "https://github.com/elsewhere/repo",
        ])?;
        assert!(configured_origin(&Git::open(fixture.path())?).is_err());
        fixture.git(&["config", "--unset-all", "remote.origin.pushurl"])?;
        fixture.git(&[
            "config",
            "--add",
            "remote.origin.url",
            "https://github.com/elsewhere/repo",
        ])?;
        assert!(configured_origin(&Git::open(fixture.path())?).is_err());
        Ok(())
    }

    #[test]
    fn publishes_only_the_reviewed_tip_and_never_overwrites_the_remote_feature() -> Result<()> {
        let fixture = Fixture::setup()?;
        let remote = tempfile::tempdir()?;
        let remote_path = remote.path().to_str().context("Invalid fixture remote.")?;
        fixture.git(&["init", "--bare", "--initial-branch=main", remote_path])?;
        fixture.git(&["push", remote_path, "HEAD:refs/heads/main"])?;
        let original = fixture.git(&["rev-parse", "HEAD"])?;
        let edit = fixture.edited_source()?;
        let approved = super::super::commit(super::super::prepare(
            fixture.path(),
            vec![edit],
            "Update the reviewed file",
            &fixture.snapshot()?,
        )?)?;

        // A normal push would keep the configured pre-push hook and URL rewrite.
        let hooks = fixture.path().join("private-hooks");
        fs::create_dir(&hooks)?;
        fs::write(hooks.join("pre-push"), "#!/bin/sh\nexit 1\n")?;
        fixture.git(&["config", "core.hooksPath", "private-hooks"])?;
        fixture.git(&["config", "url.ext::untrusted.insteadOf", remote_path])?;
        let git = Git::open(fixture.path())?;
        let transport = Transport::create(&git, Endpoint::Local(remote.path()))?;
        let local = checked_out_commit(&git, &approved)?;
        let unrelated = LocalCommit {
            branch: local.branch.clone(),
            parent: approved.clone(),
        };
        assert!(verify_initial_remote(&transport, &unrelated, FEATURE).is_err());
        assert_eq!(
            verify_initial_remote(&transport, &local, FEATURE)?.commit,
            original.trim()
        );
        transport.create_branch(FEATURE, &approved)?;
        assert_eq!(
            transport.remote_state(FEATURE)?.feature_commit.as_deref(),
            Some(approved.as_str())
        );
        assert!(verify_initial_remote(&transport, &local, FEATURE).is_err());
        assert!(transport.create_branch(FEATURE, original.trim()).is_err());
        assert!(transport.create_branch(FEATURE, &approved).is_err());
        let state = transport.remote_state(FEATURE)?;
        assert_eq!(state.feature_commit.as_deref(), Some(approved.as_str()));
        assert_eq!(state.base.commit, original.trim());
        assert_eq!(state.base.branch, "main");
        Ok(())
    }

    #[test]
    fn accepts_one_fast_forward_and_refuses_stale_or_unauthorized_updates() -> Result<()> {
        let fixture = Fixture::setup()?;
        let remote = tempfile::tempdir()?;
        let remote_path = remote.path().to_str().context("Invalid fixture remote.")?;
        fixture.git(&["init", "--bare", "--initial-branch=main", remote_path])?;
        fixture.git(&["push", remote_path, "HEAD:refs/heads/main"])?;
        let base = fixture.git(&["rev-parse", "HEAD"])?;
        let base = base.trim();
        fixture.edited_source()?;
        fixture.git(&["commit", "-am", "Previous CI commit"])?;
        let previous = fixture.git(&["rev-parse", "HEAD"])?;
        let previous = previous.trim();
        fs::write(
            fixture.path().join("src/lib.rs"),
            "pub const VALUE: u32 = 3;\n",
        )?;
        fixture.git(&["commit", "-am", "Approved CI repair"])?;
        let repair = fixture.git(&["rev-parse", "HEAD"])?;
        let repair = repair.trim();
        let repair_tree = fixture.git(&["rev-parse", "HEAD^{tree}"])?;
        let competing_repair = fixture.git(&[
            "commit-tree",
            repair_tree.trim(),
            "-p",
            previous,
            "-m",
            "Competing repair",
        ])?;
        let competing_repair = competing_repair.trim();

        let git = Git::open(fixture.path())?;
        let transport = Transport::create(&git, Endpoint::Local(remote.path()))?;
        transport.create_branch(FEATURE, previous)?;
        let blocked = transport.advance_branch(FEATURE, previous, repair, || {
            bail!("trust changed before write")
        });
        assert!(blocked.is_err());
        assert_eq!(
            transport.remote_state(FEATURE)?.feature_commit.as_deref(),
            Some(previous)
        );
        assert!(transport
            .advance_branch("main", base, previous, || panic!("invalid branch"))
            .is_err());
        assert!(transport
            .advance_branch(FEATURE, previous, base, || panic!("invalid parent"))
            .is_err());
        transport.advance_branch(FEATURE, previous, repair, || Ok(()))?;
        assert!(transport
            .advance_branch(FEATURE, previous, competing_repair, || Ok(()))
            .is_err());
        let state = transport.remote_state(FEATURE)?;
        assert_eq!(state.feature_commit.as_deref(), Some(repair));
        assert_eq!(state.base.commit, base);
        Ok(())
    }
}
