//! Bind pull-request lifecycle review to a locally tested immutable Git tree.

use super::{
    pin_read_only_file,
    push::{configured_origin, GitHubRepository},
    regular_mode, validate_oid, verify_tested, Entry, Git, Revision,
};
use crate::project_files::{is_cargo_snapshot_path, ProjectFolder};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

const MAX_REVIEWED_COMMITS: usize = 8;

pub(crate) struct PullCheckoutTip {
    repository: GitHubRepository,
    head: String,
}

impl PullCheckoutTip {
    pub(crate) fn repository_slug(&self) -> &str {
        self.repository.slug()
    }

    pub(crate) fn head(&self) -> &str {
        &self.head
    }
}

pub(crate) struct VerifiedPullCheckout {
    folder: ProjectFolder,
    git_directory: File,
    repository: GitHubRepository,
    branch: String,
    head: String,
    parent: String,
    base: String,
    commit_count: usize,
    tested: Vec<(PathBuf, String)>,
}

impl VerifiedPullCheckout {
    pub(crate) fn repository_slug(&self) -> &str {
        self.repository.slug()
    }

    pub(crate) fn head(&self) -> &str {
        &self.head
    }

    #[cfg(test)]
    fn parent(&self) -> &str {
        &self.parent
    }

    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    pub(crate) fn commit_count(&self) -> usize {
        self.commit_count
    }

    pub(crate) fn revalidate(&self) -> Result<()> {
        let folder = ProjectFolder::select(self.folder.path())?;
        ensure!(
            folder.same_folder(&self.folder)?,
            "The trusted folder changed after pull request review."
        );
        let git = Git::open(folder.path())?;
        ensure!(
            directory_identity(&git.directory_handle)? == directory_identity(&self.git_directory)?,
            "The local Git repository changed after pull request review."
        );
        ensure!(
            configured_origin(&git)?.as_ref() == Some(&self.repository),
            "The GitHub origin changed after pull request review."
        );
        let (branch, head) = git.checked_out_head()?;
        ensure!(
            branch == self.branch && head == self.head && git.sole_parent(&head)? == self.parent,
            "The local branch, commit, or parent changed after pull request review."
        );
        read_tested_revision(&git, &folder, &self.tested, &self.branch, &self.head)?;
        Ok(())
    }
}

pub(crate) fn pull_checkout_tip(root: &Path) -> Result<Option<PullCheckoutTip>> {
    let folder = ProjectFolder::select(root)?;
    let git = Git::open(folder.path())?;
    let Some(repository) = configured_origin(&git)? else {
        return Ok(None);
    };
    let (_, head) = git.checked_out_head()?;
    Ok(Some(PullCheckoutTip { repository, head }))
}

#[cfg(test)]
fn verified_pull_checkout(
    root: &Path,
    tested: &[(PathBuf, String)],
) -> Result<Option<VerifiedPullCheckout>> {
    verify_from_base(root, tested, None)
}

pub(crate) fn verified_pull_checkout_from_base(
    root: &Path,
    tested: &[(PathBuf, String)],
    base: &str,
) -> Result<Option<VerifiedPullCheckout>> {
    validate_oid(base)?;
    verify_from_base(root, tested, Some(base))
}

fn verify_from_base(
    root: &Path,
    tested: &[(PathBuf, String)],
    requested_base: Option<&str>,
) -> Result<Option<VerifiedPullCheckout>> {
    let folder = ProjectFolder::select(root)?;
    let git = Git::open(folder.path())?;
    let Some(repository) = configured_origin(&git)? else {
        return Ok(None);
    };
    let (branch, head) = git.checked_out_head()?;
    let parent = git.sole_parent(&head)?;
    let base = requested_base.unwrap_or(&parent);
    ensure!(
        base != head,
        "The tested commit is already at the pull request base."
    );
    let revision = read_tested_revision(&git, &folder, tested, &branch, &head)?;
    let commit_count = verify_commit_chain(&git, &revision, &parent, base)?;
    Ok(Some(VerifiedPullCheckout {
        folder,
        git_directory: git.directory_handle.try_clone()?,
        repository,
        branch,
        head,
        base: base.into(),
        parent,
        commit_count,
        tested: tested.to_vec(),
    }))
}

fn read_tested_revision(
    git: &Git,
    folder: &ProjectFolder,
    tested: &[(PathBuf, String)],
    branch: &str,
    head: &str,
) -> Result<Revision> {
    // Read-only sharing keeps Git from replacing the index during the check.
    // The handle expires before returning the review so ordinary Git work can resume.
    let _index = pin_read_only_file(&git.directory.join("index"))?;
    let revision = git.revision()?;
    ensure!(
        revision.branch == branch && revision.head == head,
        "The local branch or commit changed during pull request verification."
    );
    verify_tested(git, folder, &revision, &[], tested)?;
    let (end_branch, end_head) = git.checked_out_head()?;
    ensure!(
        end_branch == branch && end_head == head,
        "The local branch or commit changed during pull request verification."
    );
    Ok(revision)
}

pub(super) fn verify_commit_chain(
    git: &Git,
    revision: &Revision,
    parent: &str,
    base: &str,
) -> Result<usize> {
    let mut ancestor = parent.to_owned();
    let mut ancestor_tree = git.tree_entries(&ancestor)?;
    verify_commit_delta(&revision.tree, &ancestor_tree)?;
    if base == parent {
        return Ok(1);
    }
    for commit_count in 2..=MAX_REVIEWED_COMMITS {
        let previous = git.sole_parent(&ancestor).context(
            "The tested commits must form a linear history back to the exact pull request base.",
        )?;
        let previous_tree = git.tree_entries(&previous)?;
        verify_commit_delta(&ancestor_tree, &previous_tree)?;
        if previous == base {
            verify_commit_delta(&revision.tree, &previous_tree)?;
            return Ok(commit_count);
        }
        ancestor = previous;
        ancestor_tree = previous_tree;
    }
    anyhow::bail!(
        "The exact pull request base must be within {MAX_REVIEWED_COMMITS} tested commits."
    )
}

fn verify_commit_delta(
    tree: &BTreeMap<String, Entry>,
    parent_tree: &BTreeMap<String, Entry>,
) -> Result<()> {
    ensure!(
        parent_tree.keys().all(|path| tree.contains_key(path)),
        "The reviewed commit deletes a file. Pull request review needs additions or edits covered by Cargo."
    );
    let mut changed = false;
    for (path, current) in tree {
        let previous = parent_tree.get(path);
        if previous == Some(current) {
            continue;
        }
        ensure!(
            is_cargo_snapshot_path(Path::new(path))
                && regular_mode(&current.mode)
                && previous.is_none_or(|entry| entry.mode == current.mode),
            "The reviewed commit includes a change outside the tested Cargo files: {:?}",
            path.chars().take(180).collect::<String>()
        );
        changed = true;
    }
    ensure!(
        changed,
        "The reviewed commit contains no tested file changes."
    );
    Ok(())
}

#[cfg(windows)]
pub(super) fn directory_identity(directory: &File) -> Result<(u32, u32, u32)> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let mut data = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: The directory handle remains open and the output buffer is writable.
    let ok = unsafe { GetFileInformationByHandle(directory.as_raw_handle(), data.as_mut_ptr()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("Identify the trusted Git directory.");
    }
    // SAFETY: A successful call fills the entire output structure.
    let data = unsafe { data.assume_init() };
    Ok((
        data.dwVolumeSerialNumber,
        data.nFileIndexHigh,
        data.nFileIndexLow,
    ))
}

#[cfg(not(windows))]
pub(super) fn directory_identity(_directory: &File) -> Result<(u32, u32, u32)> {
    anyhow::bail!("The trusted Git checkout workflow requires Windows.")
}

#[cfg(all(test, windows))]
mod tests {
    use super::{super::tests::Fixture, *};
    use std::fs;

    const ORIGIN: &str = "https://github.com/fixture/project.git";

    #[test]
    fn attests_the_tested_commit_without_writing_git_and_rejects_stale_checkout() -> Result<()> {
        let fixture = Fixture::setup()?;
        assert!(verified_pull_checkout(fixture.path(), &fixture.snapshot()?)?.is_none());
        fixture.git(&["remote", "add", "origin", ORIGIN])?;
        let parent = fixture.git(&["rev-parse", "HEAD"])?;
        let edit = fixture.edited_source()?;
        let tested = fixture.snapshot()?;
        let head = super::super::commit(super::super::prepare(
            fixture.path(),
            vec![edit],
            "Repair the tested file",
            &tested,
        )?)?;
        let index = fixture.path().join(".git/index");
        let original_index = fs::read(&index)?;
        let checkout = verified_pull_checkout(fixture.path(), &tested)?
            .context("Missing fixture attestation.")?;
        assert_eq!(checkout.repository_slug(), "fixture/project");
        assert_eq!(checkout.head(), head);
        assert_eq!(checkout.parent(), parent.trim());
        checkout.revalidate()?;
        assert_eq!(fs::read(index)?, original_index);

        fs::write(
            fixture.path().join("unrelated.bin"),
            b"unrelated staged change",
        )?;
        fixture.git(&["add", "--", "unrelated.bin"])?;
        assert!(checkout.revalidate().is_err());
        fixture.git(&["restore", "--staged", "--", "unrelated.bin"])?;
        checkout.revalidate()?;

        fixture.git(&[
            "remote",
            "set-url",
            "origin",
            "https://github.com/other/project.git",
        ])?;
        assert!(checkout.revalidate().is_err());
        fixture.git(&["remote", "set-url", "origin", ORIGIN])?;
        fixture.git(&["switch", "-c", "other-branch"])?;
        assert!(checkout.revalidate().is_err());
        fixture.git(&["switch", "main"])?;

        fs::remove_file(fixture.path().join("src/lib.rs"))?;
        assert!(checkout.revalidate().is_err());
        assert!(verified_pull_checkout(fixture.path(), &fixture.snapshot()?).is_err());
        Ok(())
    }

    #[test]
    fn refuses_empty_commits_and_commits_with_changes_outside_the_tested_files() -> Result<()> {
        let fixture = Fixture::setup()?;
        fixture.git(&["remote", "add", "origin", ORIGIN])?;
        let tested = fixture.snapshot()?;
        assert!(verified_pull_checkout(fixture.path(), &tested).is_err());

        fixture.git(&["commit", "--allow-empty", "-m", "Empty commit"])?;
        let error = verified_pull_checkout(fixture.path(), &tested)
            .err()
            .context("An empty commit must not attest.")?;
        assert!(error.to_string().contains("no tested file changes"));

        fixture.edited_source()?;
        fs::write(
            fixture.path().join("unrelated.bin"),
            b"unapproved commit content",
        )?;
        fixture.git(&["add", "--", "src/lib.rs", "unrelated.bin"])?;
        fixture.git(&["commit", "-m", "Include an unrelated binary"])?;
        let error = verified_pull_checkout(fixture.path(), &fixture.snapshot()?)
            .err()
            .context("A commit with an untested change must not attest.")?;
        assert!(error.to_string().contains("unrelated.bin"));
        Ok(())
    }

    #[test]
    fn verifies_each_commit_and_the_net_delta_from_the_exact_pull_request_base() -> Result<()> {
        let fixture = Fixture::setup()?;
        fixture.git(&["remote", "add", "origin", ORIGIN])?;
        let base = fixture.git(&["rev-parse", "HEAD"])?;
        let base = base.trim();
        fixture.edited_source()?;
        fixture.git(&["commit", "-am", "Initial swarmed change"])?;
        let first = fixture.git(&["rev-parse", "HEAD"])?;
        let edit = super::super::Change {
            path: "src/lib.rs".into(),
            before: Some("pub const VALUE: u32 = 2;\n".into()),
            after: "pub const VALUE: u32 = 3;\n".into(),
        };
        fs::write(fixture.path().join(&edit.path), &edit.after)?;
        let tested = fixture.snapshot()?;
        let head = super::super::commit(super::super::prepare(
            fixture.path(),
            vec![edit],
            "Repair the failing CI head",
            &tested,
        )?)?;
        let tip = pull_checkout_tip(fixture.path())?.context("Missing checkout tip.")?;
        assert_eq!(tip.head(), head);
        assert_eq!(tip.repository_slug(), "fixture/project");
        let checkout = verified_pull_checkout_from_base(fixture.path(), &tested, base)?
            .context("Missing multi-commit checkout attestation.")?;
        assert_eq!(checkout.head(), head);
        assert_eq!(checkout.base(), base);
        assert_eq!(checkout.parent(), first.trim());
        assert_eq!(checkout.commit_count(), 2);
        checkout.revalidate()?;
        assert!(
            verified_pull_checkout_from_base(fixture.path(), &tested, &"1".repeat(40)).is_err()
        );

        let unrelated = fixture.path().join("unrelated.bin");
        fs::write(&unrelated, b"unrelated intermediate edit")?;
        fixture.git(&["commit", "-am", "Touch an unrelated file"])?;
        fs::write(&unrelated, b"original")?;
        fs::write(
            fixture.path().join("src/lib.rs"),
            "pub const VALUE: u32 = 4;\n",
        )?;
        fixture.git(&["commit", "-am", "Restore unrelated file and fix source"])?;
        let error = verified_pull_checkout_from_base(fixture.path(), &fixture.snapshot()?, base)
            .err()
            .context("An unrelated intermediate change must fail attestation.")?;
        assert!(error.to_string().contains("unrelated.bin"));
        assert!(checkout.revalidate().is_err());
        Ok(())
    }
}
