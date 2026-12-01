//! Verify and commit the exact source changes approved and exercised by Cargo.

use crate::{
    project_files::{is_cargo_snapshot_path, validate_filename, ProjectFolder, MAX_TEXT_BYTES},
    swarm_edits::display_diff,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

#[path = "project_git/pull_checkout.rs"]
mod pull_checkout;
#[path = "project_git/push.rs"]
mod push;
pub(crate) use pull_checkout::{
    pull_checkout_tip, verified_pull_checkout_from_base, VerifiedPullCheckout,
};
#[cfg(all(test, windows))]
pub(crate) use push::fixture_push_proposal;
pub(crate) use push::{
    prepare_feature_update, prepare_push, push, update_feature, verify_destination,
    FeatureUpdateProposal, FeatureUpdateTarget, PublishedBranch, PushProposal,
};

const MAX_GIT_OUTPUT: u64 = 4 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REVIEW_BYTES: usize = 16 * 1024;
const MAX_REVIEW_LINES: usize = 200;

#[derive(Clone)]
pub(crate) struct Change {
    pub path: String,
    pub before: Option<String>,
    pub after: String,
}

pub(crate) struct CommitProposal {
    folder: ProjectFolder,
    changes: Vec<Change>,
    tested: Vec<(PathBuf, String)>,
    revision: Revision,
    identity: Identity,
    message: String,
    review: String,
}

impl CommitProposal {
    pub(crate) fn review(&self) -> &str {
        &self.review
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

#[derive(PartialEq, Eq)]
struct Revision {
    branch: String,
    head: String,
    index: Vec<u8>,
    tree: BTreeMap<String, Entry>,
}

#[derive(PartialEq, Eq)]
struct Entry {
    mode: String,
    oid: String,
}

#[derive(PartialEq, Eq)]
struct Identity {
    name: String,
    email: String,
}

pub(crate) fn prepare(
    root: &Path,
    changes: Vec<Change>,
    message: &str,
    tested: &[(PathBuf, String)],
) -> Result<CommitProposal> {
    ensure!(
        (1..=crate::project_files::MAX_EDIT_FILES).contains(&changes.len()),
        "A commit needs a bounded set of approved file edits."
    );
    ensure!(
        message == message.trim()
            && (1..=100).contains(&message.len())
            && message
                .bytes()
                .all(|byte| byte.is_ascii_graphic() || byte == b' '),
        "Use a one-line commit message with up to 100 printable characters."
    );
    let folder = ProjectFolder::select(root)?;
    let git = Git::open(folder.path())?;
    let revision = git.revision()?;
    let identity = git.identity()?;
    verify_tested(&git, &folder, &revision, &changes, tested)?;
    let mut review = format!(
        "Commit to {}\nAuthor {} <{}>\nMessage {}\n\n",
        revision.branch.trim_start_matches("refs/heads/"),
        identity.name,
        identity.email,
        message
    );
    for change in &changes {
        review.push_str(&display_diff(
            &change.path,
            change.before.as_deref(),
            &change.after,
        )?);
        review.push('\n');
    }
    ensure!(
        review.len() <= MAX_REVIEW_BYTES && review.lines().count() <= MAX_REVIEW_LINES,
        "The combined commit preview is too long. Commit a smaller approved set."
    );
    Ok(CommitProposal {
        folder,
        changes,
        tested: tested.to_vec(),
        revision,
        identity,
        message: message.into(),
        review,
    })
}

pub(crate) fn commit(proposal: CommitProposal) -> Result<String> {
    let git = Git::open(proposal.folder.path())?;
    let lock = IndexLock::acquire(git.directory.join("index.lock"))?;
    ensure!(
        git.revision()? == proposal.revision,
        "The Git branch, commit, or index changed after review. Request a new commit."
    );
    ensure!(
        git.identity()? == proposal.identity,
        "The configured Git author changed after review. Request a new commit."
    );
    verify_tested(
        &git,
        &proposal.folder,
        &proposal.revision,
        &proposal.changes,
        &proposal.tested,
    )?;

    let private_index = git.scratch.path().join("commit-index");
    fs::write(&private_index, &proposal.revision.index)?;
    for change in &proposal.changes {
        let oid = git.hash(change.after.as_bytes(), true)?;
        let mode = proposal
            .revision
            .tree
            .get(&change.path)
            .map_or("100644", |entry| &entry.mode);
        let cache = format!("{mode},{oid},{}", change.path);
        git.command(
            &["update-index", "--add", "--cacheinfo", &cache],
            Some(&private_index),
            None,
            None,
        )?;
    }
    let tree = oid_output(git.command(&["write-tree"], Some(&private_index), None, None)?)?;
    let head = &proposal.revision.head;
    let message = format!("{}\n", proposal.message());
    let id = oid_output(git.command(
        &["commit-tree", &tree, "-p", head, "--no-gpg-sign", "-F", "-"],
        Some(&private_index),
        Some(message.as_bytes()),
        Some(&proposal.identity),
    )?)?;
    let mut lock = lock;
    lock.write(&read_limited(&private_index, MAX_INDEX_BYTES)?)?;
    // The immutable tree uses the reviewed bytes. Refuse the publish if a live
    // file changed during object creation or if a Git ref moved meanwhile.
    ensure!(
        proposal.folder.snapshot_cargo_tests()? == proposal.tested,
        "The tested files changed after review. Run Cargo again before committing."
    );
    git.advance(
        &proposal.revision.branch,
        head,
        &id,
        proposal.message(),
        &proposal.identity,
    )?;
    if let Err(error) = lock.publish(&git.directory.join("index")) {
        return match git.advance(&proposal.revision.branch, &id, head, "Cancel incomplete Home AI commit", &proposal.identity) {
            Ok(()) => Err(error.context("Could not install the commit index. The branch was restored.")),
            Err(restore) => Err(error.context(format!(
                "Git wrote commit {id}, but could not install its index or restore the branch: {restore:#}"
            ))),
        };
    }
    Ok(id)
}

fn verify_tested(
    git: &Git,
    folder: &ProjectFolder,
    revision: &Revision,
    changes: &[Change],
    tested: &[(PathBuf, String)],
) -> Result<()> {
    ensure!(
        folder.snapshot_cargo_tests()? == tested,
        "The trusted folder no longer matches the passing Cargo snapshot."
    );
    let mut approved = BTreeMap::new();
    let mut unique = HashSet::new();
    for change in changes {
        validate_path(&change.path)?;
        ensure!(
            unique.insert(change.path.to_ascii_lowercase()),
            "The same path appeared more than once in the reviewed commit."
        );
        ensure!(
            change.after.len() <= MAX_TEXT_BYTES
                && change
                    .before
                    .as_ref()
                    .is_none_or(|before| before.len() <= MAX_TEXT_BYTES)
                && change.before.as_deref() != Some(change.after.as_str()),
            "A reviewed edit is oversized or unchanged."
        );
        match (&change.before, revision.tree.get(&change.path)) {
            (Some(before), Some(entry)) => {
                ensure!(
                    regular_mode(&entry.mode) && git.hash(before.as_bytes(), false)? == entry.oid,
                    "The approved baseline for {} differs from HEAD. Leave those changes for a manual commit.",
                    change.path
                );
            }
            (None, None) => {}
            _ => bail!(
                "The approved baseline for {} differs from HEAD.",
                change.path
            ),
        }
        approved.insert(change.path.as_str(), change.after.as_str());
    }

    let mut captured = HashSet::new();
    for (path, contents) in tested {
        let path = path
            .to_str()
            .context("Invalid tested project filename.")?
            .replace('\\', "/");
        validate_path(&path)?;
        ensure!(
            captured.insert(path.clone()),
            "A passing Cargo path was duplicated."
        );
        if let Some(after) = approved.remove(path.as_str()) {
            ensure!(
                after == contents,
                "The approved edit to {path} differs from the tested source."
            );
        } else {
            let entry = revision.tree.get(&path).with_context(|| {
                format!("The passing tests used uncommitted source at {path} outside this commit.")
            })?;
            ensure!(
                regular_mode(&entry.mode) && entry.oid == git.hash(contents.as_bytes(), false)?,
                "The passing tests used uncommitted source at {path} outside this commit."
            );
        }
    }
    ensure!(
        approved.is_empty(),
        "Every committed file must appear in the passing Cargo snapshot."
    );
    for path in revision.tree.keys() {
        if is_cargo_snapshot_path(Path::new(path)) {
            ensure!(
                captured.contains(path),
                "A tracked Cargo input was missing from the passing test snapshot: {path}"
            );
        }
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(path.len() <= 512, "The approved Git path is too long.");
    for part in path.split('/') {
        validate_filename(part)?;
    }
    Ok(())
}

fn regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

struct Git {
    executable: PathBuf,
    root: PathBuf,
    directory: PathBuf,
    directory_handle: File,
    scratch: tempfile::TempDir,
    _directories: Vec<File>,
}

impl Git {
    fn open(root: &Path) -> Result<Self> {
        let executable = git_executable()?;
        let directory = root.join(".git");
        let directory_handle = pin_directory(&directory)
            .context("Choose the root of an ordinary Git checkout with its own .git directory.")?;
        let mut directories = Vec::new();
        for relative in ["objects", "refs", "logs"] {
            let path = directory.join(relative);
            if path.exists() || relative != "logs" {
                scan_metadata(&path, 0, &mut 32_768, &mut directories)?;
            }
        }
        for relative in [
            "commondir",
            "config.worktree",
            "info/grafts",
            "objects/info/alternates",
            "objects/info/http-alternates",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
        ] {
            ensure!(
                matches!(fs::symlink_metadata(directory.join(relative)), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
                "This checkout has unsupported Git state at {relative}."
            );
        }
        for relative in ["HEAD", "config"] {
            directories.push(pin_read_only_file(&directory.join(relative))?);
        }
        plain_file(&directory.join("index"))?;
        let packed_refs = directory.join("packed-refs");
        if fs::symlink_metadata(&packed_refs).is_ok() {
            plain_file(&packed_refs)?;
        }
        let scratch = tempfile::Builder::new().prefix("home-ai-git-").tempdir()?;
        fs::write(scratch.path().join("empty-config"), "")?;
        fs::create_dir(scratch.path().join("no-hooks"))?;
        let git = Self {
            executable,
            root: root.into(),
            directory,
            directory_handle,
            scratch,
            _directories: directories,
        };
        let includes = git.config_query(
            &git.directory.join("config"),
            &["--get-regexp", r"^(include|includeif\..*)\.path$"],
        )?;
        ensure!(
            includes.is_none(),
            "This repository uses Git config includes. Commit it manually."
        );
        ensure!(
            git.config_query(&git.directory.join("config"), &["--get", "core.worktree"])?
                .is_none()
                && git
                    .config_query(&git.directory.join("config"), &["--get", "core.bare"])?
                    .as_deref()
                    .map(text_line)
                    .transpose()?
                    .as_deref()
                    != Some("true"),
            "Choose a normal Git checkout without a separate work tree."
        );
        ensure!(
            text_line(&git.command(&["rev-parse", "--show-object-format"], None, None, None)?)?
                == "sha1",
            "The trusted commit workflow needs a standard SHA-1 Git checkout."
        );
        ensure!(
            text_line(&git.command(&["rev-parse", "--show-ref-format"], None, None, None)?)?
                == "files",
            "The trusted commit workflow needs Git's standard files ref backend."
        );
        Ok(git)
    }

    fn checked_out_head(&self) -> Result<(String, String)> {
        let branch =
            text_line(&self.command(&["symbolic-ref", "--quiet", "HEAD"], None, None, None)?)?;
        ensure!(
            branch.starts_with("refs/heads/")
                && branch["refs/heads/".len()..].split('/').all(|part| {
                    !part.is_empty()
                        && !part.starts_with('.')
                        && !part.ends_with('.')
                        && !part.contains("..")
                        && !part.ends_with(".lock")
                        && part.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                        })
                }),
            "Select an ordinary named Git branch before committing."
        );
        let head = oid_output(self.command(
            &["rev-parse", "--verify", "HEAD^{commit}"],
            None,
            None,
            None,
        )?)?;
        Ok((branch, head))
    }

    fn sole_parent(&self, head: &str) -> Result<String> {
        validate_oid(head)?;
        let commit = self.command(&["cat-file", "commit", head], None, None, None)?;
        let mut parents = commit
            .split(|&byte| byte == b'\n')
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix(b"parent "));
        let parent = parents
            .next()
            .context("The reviewed commit must have exactly one parent.")?;
        ensure!(
            parents.next().is_none(),
            "The reviewed commit must have exactly one parent."
        );
        let parent = std::str::from_utf8(parent).context("Invalid parent commit ID.")?;
        validate_oid(parent)?;
        Ok(parent.into())
    }

    fn revision(&self) -> Result<Revision> {
        let (branch, head) = self.checked_out_head()?;
        let index = read_limited(&self.directory.join("index"), MAX_INDEX_BYTES)?;
        let inspection = self.scratch.path().join("inspect-index");
        fs::write(&inspection, &index)?;
        let tree = self.tree_entries(&head)?;
        let stage = parse_entries(
            self.command(
                &["ls-files", "--stage", "-z"],
                Some(&inspection),
                None,
                None,
            )?,
            true,
        )?;
        ensure!(
            tree == stage,
            "The Git index already contains staged changes. Leave them for a manual commit."
        );
        Ok(Revision {
            branch,
            head,
            index,
            tree,
        })
    }

    fn tree_entries(&self, commit: &str) -> Result<BTreeMap<String, Entry>> {
        validate_oid(commit)?;
        parse_entries(
            self.command(&["ls-tree", "-rz", "--full-tree", commit], None, None, None)?,
            false,
        )
    }

    fn identity(&self) -> Result<Identity> {
        let path = self.directory.join("config");
        let user_config = std::env::var_os("USERPROFILE")
            .map(|profile| PathBuf::from(profile).join(".gitconfig"));
        let setting = |key| -> Result<String> {
            let mut value = self.config_query(&path, &["--get", key])?;
            if value.is_none() {
                if let Some(file) = user_config.as_deref().filter(|file| file.is_file()) {
                    plain_file(file)?;
                    value = self.config_query(file, &["--get", key])?;
                }
            }
            let value = value
                .with_context(|| format!("Set Git {key} before asking the swarm to commit."))?;
            let value = text_line(&value)?;
            ensure!(
                !value.is_empty()
                    && value.len() <= 120
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_graphic() || byte == b' ')
                    && !value.contains(['<', '>']),
                "The configured Git author is not safe to display."
            );
            Ok(value)
        };
        Ok(Identity {
            name: setting("user.name")?,
            email: setting("user.email")?,
        })
    }

    fn config_query(&self, path: &Path, query: &[&str]) -> Result<Option<Vec<u8>>> {
        let mut cmd = self.base();
        cmd.args(["config", "--no-includes", "--file"])
            .arg(path)
            .args(query);
        let (status, out, _) = execute(cmd, None)?;
        match status.code() {
            Some(0) => Ok(Some(out)),
            Some(1) => Ok(None),
            _ => bail!("Could not read the requested Git configuration setting."),
        }
    }

    fn hash(&self, bytes: &[u8], persist: bool) -> Result<String> {
        let mut args = vec!["hash-object", "--stdin", "--no-filters"];
        if persist {
            args.push("-w");
        }
        oid_output(self.command(&args, None, Some(bytes), None)?)
    }

    fn advance(
        &self,
        branch: &str,
        old: &str,
        new: &str,
        message: &str,
        identity: &Identity,
    ) -> Result<()> {
        // HEAD is held read-only without delete sharing for this operation,
        // so branch switchers cannot replace it during the ref comparison.
        let expected = format!("ref: {branch}");
        let head = text_line(&read_limited(&self.directory.join("HEAD"), 1_024)?)?;
        ensure!(
            head == expected,
            "The checked-out Git branch changed after review."
        );
        self.command(
            &["update-ref", "--no-deref", "-m", message, branch, new, old],
            None,
            None,
            Some(identity),
        )?;
        Ok(())
    }

    fn base(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(self.scratch.path())
            .env_clear()
            .env("LC_ALL", "C");
        for name in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.scratch.path().join("empty-config"),
            )
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_LITERAL_PATHSPECS", "1");
        cmd
    }

    fn command(
        &self,
        args: &[&str],
        index: Option<&Path>,
        input: Option<&[u8]>,
        identity: Option<&Identity>,
    ) -> Result<Vec<u8>> {
        let mut cmd = self.base();
        cmd.arg("--no-pager")
            .arg("--git-dir")
            .arg(&self.directory)
            .arg("--work-tree")
            .arg(&self.root);
        let mut hooks = OsString::from("core.hooksPath=");
        hooks.push(self.scratch.path().join("no-hooks"));
        cmd.arg("-c")
            .arg(hooks)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.sparseCheckout=false",
                "-c",
                "core.preloadIndex=false",
                "-c",
                "protocol.allow=never",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        if let Some(identity) = identity {
            cmd.env("GIT_AUTHOR_NAME", &identity.name)
                .env("GIT_AUTHOR_EMAIL", &identity.email)
                .env("GIT_COMMITTER_NAME", &identity.name)
                .env("GIT_COMMITTER_EMAIL", &identity.email);
        }
        let (status, out, error) = execute(cmd, input)?;
        ensure!(
            status.success(),
            "Git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&error)
                .chars()
                .filter(|c| !c.is_control())
                .take(240)
                .collect::<String>()
        );
        Ok(out)
    }
}

fn parse_entries(bytes: Vec<u8>, index: bool) -> Result<BTreeMap<String, Entry>> {
    let text = std::str::from_utf8(&bytes).context("Invalid Git path encoding.")?;
    let mut entries = BTreeMap::new();
    for record in text.split_terminator('\0') {
        let (data, path) = record
            .split_once('\t')
            .context("Invalid Git index entry.")?;
        let parts = data.split(' ').collect::<Vec<_>>();
        ensure!(
            parts.len() == 3 && (!index || parts[2] == "0"),
            "Resolve Git index conflicts before committing."
        );
        let oid = if index { parts[1] } else { parts[2] };
        validate_oid(oid)?;
        ensure!(
            entries
                .insert(
                    path.into(),
                    Entry {
                        mode: parts[0].into(),
                        oid: oid.into()
                    }
                )
                .is_none(),
            "A path occurred twice in the Git index."
        );
    }
    Ok(entries)
}

fn text_line(bytes: &[u8]) -> Result<String> {
    let value = std::str::from_utf8(bytes)?.trim_end_matches(['\r', '\n']);
    ensure!(
        !value.chars().any(char::is_control),
        "Git returned an invalid control record."
    );
    Ok(value.into())
}

fn validate_oid(oid: &str) -> Result<()> {
    ensure!(
        oid.len() == 40 && oid.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid Git object ID."
    );
    Ok(())
}

fn oid_output(bytes: Vec<u8>) -> Result<String> {
    let oid = text_line(&bytes)?;
    validate_oid(&oid)?;
    Ok(oid)
}

fn execute(cmd: Command, input: Option<&[u8]>) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    execute_command(cmd, input, None, None)
}

fn execute_command(
    mut cmd: Command,
    input: Option<&[u8]>,
    timeout: Option<Duration>,
    permit: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    #[cfg(windows)]
    let job = timeout.map(|_| network_job()).transpose()?;
    if let Some(permit) = permit {
        crate::internet::check(permit)?;
    }
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Start the installed Git executable.")?;
    #[cfg(windows)]
    if let Some(job) = &job {
        assign_job(job, &mut child).inspect_err(|_| {
            let _ = child.kill();
        })?;
    }
    let out = child.stdout.take().context("Missing Git output pipe.")?;
    let err = child.stderr.take().context("Missing Git error pipe.")?;
    let out = thread::spawn(move || limited(out, MAX_GIT_OUTPUT));
    let err = thread::spawn(move || limited(err, 64 * 1024));
    let written = match (input, child.stdin.take()) {
        (Some(input), Some(mut pipe)) => pipe.write_all(input),
        _ => Ok(()),
    };
    let status = if let Some(deadline) = deadline {
        wait_for_network_git(&mut child, deadline, &out, &err, permit)?
    } else {
        child.wait()?
    };
    let out = out
        .join()
        .map_err(|_| anyhow!("Could not read Git output."))??;
    let err = err
        .join()
        .map_err(|_| anyhow!("Could not read Git errors."))??;
    if status.success() {
        written.context("Write to Git.")?;
    }
    Ok((status, out, err))
}

fn wait_for_network_git(
    child: &mut Child,
    deadline: Instant,
    out: &thread::JoinHandle<Result<Vec<u8>>>,
    err: &thread::JoinHandle<Result<Vec<u8>>>,
    permit: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            if out.is_finished() && err.is_finished() {
                return Ok(status);
            }
        }
        if permit.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            let _ = child.kill();
            bail!(
                "Internet access was switched off. Check the remote branch before retrying a push."
            );
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = child.kill();
            bail!(
                "The GitHub operation timed out. Check the remote branch before retrying a push."
            );
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

#[cfg(windows)]
fn network_job() -> Result<std::os::windows::io::OwnedHandle> {
    use std::{
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    // SAFETY: Null parameters request an unnamed, noninheritable job.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    ensure!(!job.is_null(), "Could not open the Git process limit.");
    // SAFETY: CreateJobObjectW returned a valid owned handle.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: The handle is owned and the initialized structure lives through the call.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    ensure!(ok != 0, "Could not set the Git process limit.");
    Ok(job)
}

#[cfg(windows)]
fn assign_job(job: &std::os::windows::io::OwnedHandle, child: &mut Child) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    // SAFETY: Both handles are valid and remain open through the call.
    let ok = unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        ensure!(
            child.try_wait()?.is_some(),
            "Could not apply the Git process limit: {error}."
        );
    }
    Ok(())
}

fn limited(input: impl Read, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "Git data exceeded the bounded review limit."
    );
    Ok(bytes)
}

fn read_limited(path: &Path, max: u64) -> Result<Vec<u8>> {
    plain_file(path)?;
    limited(File::open(path)?, max)
}

fn plain_file(path: &Path) -> Result<()> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("Check Git file {}", path.display()))?;
    ensure!(
        meta.is_file() && !reparse(&meta),
        "Git metadata must be a regular file."
    );
    Ok(())
}

fn scan_metadata(
    path: &Path,
    depth: usize,
    remaining: &mut usize,
    pinned: &mut Vec<File>,
) -> Result<()> {
    ensure!(depth <= 32, "Git metadata is nested too deeply.");
    pinned.push(pin_directory(path)?);
    for entry in fs::read_dir(path)? {
        ensure!(*remaining > 0, "Git metadata exceeds the safe scan limit.");
        *remaining -= 1;
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        ensure!(
            !reparse(&meta),
            "Git metadata contains a link or a reparse point."
        );
        if meta.is_dir() {
            scan_metadata(&entry.path(), depth + 1, remaining, pinned)?;
        } else {
            ensure!(meta.is_file(), "Git metadata contains a special file.");
            if path.components().any(|part| part.as_os_str() == "logs") {
                pinned.push(pin_log_file(&entry.path())?);
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(meta: &fs::Metadata) -> bool {
    meta.is_symlink()
}

#[cfg(windows)]
fn pin_directory(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(0x0220_0000)
        .open(path)?; // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() && !reparse(&meta),
        "Git metadata must be an ordinary local directory."
    );
    Ok(file)
}

#[cfg(not(windows))]
fn pin_directory(_path: &Path) -> Result<File> {
    bail!("The trusted Git commit workflow requires Windows.")
}

#[cfg(windows)]
fn pin_read_only_file(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !reparse(&meta),
        "Git metadata must be a regular local file."
    );
    Ok(file)
}

#[cfg(not(windows))]
fn pin_read_only_file(_path: &Path) -> Result<File> {
    bail!("The trusted Git commit workflow requires Windows.")
}

#[cfg(windows)]
fn pin_log_file(path: &Path) -> Result<File> {
    use std::{
        mem::MaybeUninit,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let file = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(0x0020_0000)
        .open(path)?;
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: The input is an owned open handle and the output points to writable storage.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    ensure!(ok != 0, "Could not inspect a Git reflog.");
    // SAFETY: A nonzero return guarantees that Win32 initialized the object information.
    let info = unsafe { info.assume_init() };
    ensure!(
        info.nNumberOfLinks == 1 && info.dwFileAttributes & 0x400 == 0,
        "A Git reflog is a link or reparse point."
    );
    Ok(file)
}

#[cfg(not(windows))]
fn pin_log_file(_path: &Path) -> Result<File> {
    bail!("The trusted Git commit workflow requires Windows.")
}

#[cfg(windows)]
fn git_executable() -> Result<PathBuf> {
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(directory) = std::env::var_os(name) {
            let path = PathBuf::from(directory).join("Git/cmd/git.exe");
            if path.is_absolute() && path.is_file() {
                return Ok(path);
            }
        }
    }
    bail!("Install Git for Windows in Program Files to enable approved commits.")
}

#[cfg(not(windows))]
fn git_executable() -> Result<PathBuf> {
    bail!("The trusted Git commit workflow requires Windows.")
}

struct IndexLock {
    path: PathBuf,
    file: Option<File>,
    published: bool,
}

impl IndexLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let file = options.write(true).create_new(true).open(&path).context(
            "The Git index is locked or unavailable. Close other Git operations and try again.",
        )?;
        Ok(Self {
            path,
            file: Some(file),
            published: false,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let file = self.file.as_mut().context("The Git index lock closed.")?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }

    fn publish(&mut self, destination: &Path) -> Result<()> {
        drop(self.file.take());
        fs::rename(&self.path, destination).context("Install the verified Git index.")?;
        self.published = true;
        Ok(())
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn timed_git_process_returns_instead_of_waiting_for_open_pipes() -> Result<()> {
        let system = std::env::var_os("SystemRoot").context("Missing Windows SystemRoot.")?;
        let powershell =
            PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let mut command = Command::new(powershell);
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 10",
        ]);
        let start = Instant::now();
        let error = execute_command(command, None, Some(Duration::from_millis(150)), None)
            .expect_err("the deadline should stop the child");
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(start.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    pub(super) struct Fixture {
        directory: tempfile::TempDir,
        git: PathBuf,
    }

    impl Fixture {
        pub(super) fn setup() -> Result<Self> {
            let this = Self {
                directory: tempfile::Builder::new()
                    .prefix("home-ai-git-test-")
                    .tempdir()?,
                git: git_executable()?,
            };
            this.git(&["init", "-b", "main", "--template="])?;
            this.git(&["config", "user.name", "Fixture Author"])?;
            this.git(&["config", "user.email", "fixture@example.invalid"])?;
            this.git(&["config", "core.autocrlf", "false"])?;
            fs::create_dir(this.path().join("src"))?;
            fs::write(
                this.path().join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
            )?;
            fs::write(this.path().join("Cargo.lock"), "version = 4\n")?;
            fs::write(
                this.path().join("src/lib.rs"),
                "pub const VALUE: u32 = 1;\n",
            )?;
            fs::write(this.path().join("unrelated.bin"), b"original")?;
            this.git(&["add", "--all"])?;
            this.git(&[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "Fixture baseline",
            ])?;
            Ok(this)
        }

        pub(super) fn path(&self) -> &Path {
            self.directory.path()
        }

        pub(super) fn git(&self, args: &[&str]) -> Result<String> {
            let output = Command::new(&self.git)
                .current_dir(self.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "NUL")
                .args(args)
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)?.replace("\r\n", "\n"))
        }

        pub(super) fn edited_source(&self) -> Result<Change> {
            let edit = Change {
                path: "src/lib.rs".into(),
                before: Some("pub const VALUE: u32 = 1;\n".into()),
                after: "pub const VALUE: u32 = 2;\n".into(),
            };
            fs::write(self.path().join(&edit.path), &edit.after)?;
            Ok(edit)
        }

        pub(super) fn snapshot(&self) -> Result<Vec<(PathBuf, String)>> {
            ProjectFolder::select(self.path())?.snapshot_cargo_tests()
        }
    }

    #[test]
    fn commits_only_reviewed_content_preserving_unrelated_files_and_refusing_hooks() -> Result<()> {
        let fixture = Fixture::setup()?;
        let edit = fixture.edited_source()?;
        fs::write(fixture.path().join("unrelated.bin"), b"working change")?;
        fs::create_dir(fixture.path().join("test-hooks"))?;
        fs::write(
            fixture.path().join("test-hooks/reference-transaction"),
            "#!/bin/sh\nprintf hook > hook-ran\nexit 1\n",
        )?;
        fixture.git(&["config", "core.hooksPath", "test-hooks"])?;
        let original = fixture.git(&["rev-parse", "HEAD"])?;
        let proposal = prepare(
            fixture.path(),
            vec![edit],
            "Update the value",
            &fixture.snapshot()?,
        )?;
        assert!(proposal.review().contains("Message Update the value"));
        assert!(proposal.review().contains("+ \"pub const VALUE: u32 = 2;"));
        assert_eq!(fixture.git(&["rev-parse", "HEAD"])?, original);
        let committed = commit(proposal)?;
        assert_eq!(fixture.git(&["rev-parse", "HEAD"])?.trim(), committed);
        assert_eq!(
            fixture.git(&["log", "-1", "--format=%s"])?,
            "Update the value\n"
        );
        assert_eq!(
            fixture.git(&["show", "--format=", "--name-only", "HEAD"])?,
            "src/lib.rs\n"
        );
        assert_eq!(fixture.git(&["diff", "--cached", "--name-only"])?, "");
        assert_eq!(
            fs::read(fixture.path().join("unrelated.bin"))?,
            b"working change"
        );
        assert!(!fixture.path().join("hook-ran").exists());
        Ok(())
    }

    #[test]
    fn refuses_a_dirty_index_or_changes_after_review() -> Result<()> {
        let fixture = Fixture::setup()?;
        let edit = fixture.edited_source()?;
        let head = fixture.git(&["rev-parse", "HEAD"])?;
        fs::write(fixture.path().join("unrelated.bin"), b"staged user edit")?;
        fixture.git(&["add", "--", "unrelated.bin"])?;
        assert!(prepare(
            fixture.path(),
            vec![edit.clone()],
            "Update the value",
            &fixture.snapshot()?
        )
        .is_err());
        assert_eq!(
            fixture.git(&["diff", "--cached", "--name-only"])?,
            "unrelated.bin\n"
        );
        fixture.git(&["restore", "--staged", "--", "unrelated.bin"])?;
        let approval = prepare(
            fixture.path(),
            vec![edit],
            "Update the value",
            &fixture.snapshot()?,
        )?;
        fs::write(
            fixture.path().join("src/lib.rs"),
            "pub const VALUE: u32 = 3;\n",
        )?;
        assert!(commit(approval).is_err());
        assert_eq!(fixture.git(&["rev-parse", "HEAD"])?, head);
        assert_eq!(fixture.git(&["diff", "--cached", "--name-only"])?, "");
        assert!(!fixture.path().join(".git/index.lock").exists());
        Ok(())
    }

    #[test]
    fn refuses_uncommitted_or_deleted_cargo_inputs_outside_the_approved_diff() -> Result<()> {
        let fixture = Fixture::setup()?;
        let edit = fixture.edited_source()?;
        fs::write(fixture.path().join("tests.rs"), "// unapproved test\n")?;
        assert!(prepare(
            fixture.path(),
            vec![edit.clone()],
            "Update the value",
            &fixture.snapshot()?
        )
        .is_err());
        fixture.git(&["add", "--", "tests.rs"])?;
        fixture.git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Add checked-in test",
        ])?;
        fs::remove_file(fixture.path().join("tests.rs"))?;
        assert!(prepare(
            fixture.path(),
            vec![edit],
            "Update the value",
            &fixture.snapshot()?
        )
        .is_err());
        Ok(())
    }
}
