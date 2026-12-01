//! Explicitly selected local project folders and their persistent trust registry.
//!
//! Notes use flat filenames. Swarm edits and test snapshots can use existing
//! subdirectories. Windows opens are relative to pinned directory handles and
//! reject reparse points before accessing data.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(crate) const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const REGISTRY_VERSION: u16 = 1;
const MAX_TRUSTED_FOLDERS: usize = 64;
const MAX_SOURCE_PATH_BYTES: usize = 512;
const MAX_SOURCE_DEPTH: usize = 8;
pub(crate) const MAX_EDIT_FILES: usize = 8;
const MAX_EDIT_BYTES: usize = 2 * MAX_TEXT_BYTES;
const MAX_CATALOG_FILES: usize = 128;
const MAX_CATALOG_FILE_BYTES: usize = 8 * 1024;
const MAX_SEARCH_FILE_BYTES: usize = 64 * 1024;
const MAX_SEARCH_BYTES: usize = 8 * 1024 * 1024;
// Keep spoken search results short.
const MAX_SEARCH_MATCHES: usize = 3;
const MAX_TEST_FILES: usize = 96;
const MAX_TEST_BYTES: usize = 512 * 1024;
const MAX_TEST_ENTRIES: usize = 4_096;

#[derive(Clone, Copy)]
pub(crate) struct ProjectEdit<'a> {
    pub relative: &'a str,
    pub before: Option<&'a str>,
    pub after: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SourceQuery(String);

impl SourceQuery {
    pub(crate) fn new(text: &str) -> Option<Self> {
        ((1..=128).contains(&text.len())
            && text.trim() == text
            && !text.chars().any(char::is_control))
        .then(|| Self(text.to_owned()))
    }

    pub(crate) fn review(&self) -> String {
        format!("{:?}", self.0)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SourceMatch {
    pub path: String,
    pub line: usize,
}

#[derive(Default)]
pub(crate) struct SourceSearch {
    pub matches: Vec<SourceMatch>,
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) struct ProjectFolder {
    directory: platform::Directory,
}

impl ProjectFolder {
    /// Select an existing directory using an absolute local drive path. Device,
    /// network, traversal, and metadata paths are rejected before opening it.
    pub(crate) fn select(path: &Path) -> Result<Self> {
        Ok(Self {
            directory: platform::Directory::open(path)?,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }

    pub(crate) fn same_folder(&self, other: &Self) -> Result<bool> {
        self.directory.revalidate()?;
        other.directory.revalidate()?;
        Ok(self.directory.identity()? == other.directory.identity()?)
    }

    #[cfg(test)]
    fn read_text(&self, name: &str) -> Result<String> {
        validate_filename(name)?;
        self.directory.revalidate()?;
        let mut file = self.directory.read_file(name)?;
        bounded_text(&mut file, MAX_TEXT_BYTES).context("read selected project file")
    }

    /// Read an exact edit baseline. A missing final component is eligible for
    /// creation, while a missing parent or unavailable object is an error.
    pub(crate) fn read_source(&self, relative: &str) -> Result<Option<String>> {
        self.with_source(relative, |parent, name| {
            optional_file(parent, name)?
                .map(|mut file| bounded_text(&mut file, MAX_TEXT_BYTES))
                .transpose()
        })
    }

    #[cfg(test)]
    fn apply_edit(&self, relative: &str, before: Option<&str>, after: &str) -> Result<()> {
        self.apply_edits(&[ProjectEdit {
            relative,
            before,
            after,
        }])
    }

    /// Check every baseline and acquire exclusive existing-file handles before
    /// staging changes. Keep all handles pinned until commit or rollback ends.
    pub(crate) fn apply_edits(&self, edits: &[ProjectEdit<'_>]) -> Result<()> {
        apply_prepared(&mut self.prepare_edits(edits)?)
    }

    fn prepare_edits<'a>(&'a self, edits: &'a [ProjectEdit<'a>]) -> Result<Vec<PreparedEdit<'a>>> {
        ensure!(
            (1..=MAX_EDIT_FILES).contains(&edits.len()),
            "review between one and {MAX_EDIT_FILES} project files together"
        );
        let mut seen = BTreeSet::new();
        let mut bytes = 0;
        let mut prepared = Vec::with_capacity(edits.len());
        for edit in edits {
            ensure!(
                edit.after.len() <= MAX_TEXT_BYTES
                    && !edit.after.contains('\0')
                    && edit
                        .before
                        .is_none_or(|before| before.len() <= MAX_TEXT_BYTES),
                "each edit must fit within the {MAX_TEXT_BYTES}-byte UTF-8 text limit"
            );
            bytes += edit.after.len() + edit.before.map_or(0, str::len);
            ensure!(
                bytes <= MAX_EDIT_BYTES,
                "the combined review exceeds {MAX_EDIT_BYTES} bytes"
            );
            let location = self.source_location(edit.relative)?;
            ensure!(
                seen.insert(edit.relative.replace('\\', "/").to_ascii_lowercase()),
                "the same project file appears more than once: {}",
                edit.relative
            );
            let target = if let Some(expected) = edit.before {
                let mut file = location.parent().edit_file(location.name)?;
                ensure!(
                    bounded_text(&mut file, MAX_TEXT_BYTES)? == expected,
                    "{} changed after this diff was prepared. Ask the swarm for a fresh diff.",
                    edit.relative
                );
                Some(file)
            } else {
                ensure!(
                    optional_file(location.parent(), location.name)?.is_none(),
                    "{} already exists. Ask the swarm for a fresh diff.",
                    edit.relative
                );
                None
            };
            prepared.push(PreparedEdit {
                edit,
                location,
                target,
                stage: None,
                changed: false,
            });
        }
        Ok(prepared)
    }

    /// List eligible existing source paths using stable project-relative names.
    pub(crate) fn source_catalog(&self) -> Result<Vec<String>> {
        let mut files = Vec::new();
        let mut remaining = MAX_TEST_ENTRIES;
        visit_source_files(
            &self.directory,
            Path::new(""),
            0,
            &mut remaining,
            &mut |directory, name, path| {
                if directory
                    .read_file(name)
                    .and_then(|mut file| bounded_text(&mut file, MAX_CATALOG_FILE_BYTES))
                    .is_ok()
                {
                    ensure!(
                        files.len() < MAX_CATALOG_FILES,
                        "the project has more than {MAX_CATALOG_FILES} catalog files. Name the project files directly"
                    );
                    files.push(path.to_owned());
                }
                Ok(true)
            },
        )?;
        files.sort_by_cached_key(|name| name.to_ascii_lowercase());
        ensure!(
            !files
                .windows(2)
                .any(|pair| pair[0].eq_ignore_ascii_case(&pair[1])),
            "the project has source filenames that differ only by letter case"
        );
        Ok(files)
    }

    /// Search eligible project text through pinned handles and report locations only.
    pub(crate) fn search_source(&self, query: &SourceQuery) -> Result<SourceSearch> {
        let mut search = SourceSearch::default();
        let mut remaining = MAX_TEST_ENTRIES;
        let mut bytes_left = MAX_SEARCH_BYTES;
        let needle = query.0.to_ascii_lowercase();
        visit_source_files(
            &self.directory,
            Path::new(""),
            0,
            &mut remaining,
            &mut |directory, name, path| {
                if !searchable_source(name) {
                    return Ok(true);
                }
                let Ok(mut file) = directory.read_file(name) else {
                    return Ok(true);
                };
                let len = file.metadata()?.len();
                if len > MAX_SEARCH_FILE_BYTES as u64 {
                    return Ok(true);
                }
                // A read uses its budget even when the contents are non-UTF-8.
                let cost = len as usize + 1;
                if cost > bytes_left {
                    search.truncated = true;
                    return Ok(false);
                }
                bytes_left -= cost;
                if let Ok(source) = bounded_text(&mut file, len as usize) {
                    for (index, line) in source.lines().enumerate() {
                        if line.to_ascii_lowercase().contains(&needle) {
                            if search.matches.len() == MAX_SEARCH_MATCHES {
                                search.truncated = true;
                                return Ok(false);
                            }
                            search.matches.push(SourceMatch {
                                path: path.to_owned(),
                                line: index + 1,
                            });
                        }
                    }
                }
                Ok(true)
            },
        )?;
        Ok(search)
    }

    /// Return an immutable, limited source snapshot for isolated Python tests.
    pub(crate) fn snapshot_python_tests(&self) -> Result<Vec<(PathBuf, String)>> {
        self.directory.revalidate()?;
        let mut snapshot = TestSnapshot::default();
        snapshot.collect(&self.directory, Path::new(""), 0, false)?;
        snapshot
            .files
            .sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(snapshot.files)
    }

    /// Capture only Cargo manifests, lockfiles, Rust sources and supported
    /// text fixtures. The test runner receives no user or toolchain overrides.
    pub(crate) fn snapshot_cargo_tests(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut snapshot = TestSnapshot::default();
        snapshot.collect_cargo(&self.directory, Path::new(""), 0)?;
        for required in ["Cargo.toml", "Cargo.lock"] {
            ensure!(
                snapshot.files.iter().any(|(path, _)| path
                    .to_str()
                    .is_some_and(|path| path.eq_ignore_ascii_case(required))),
                "the trusted project needs a root {required} to run isolated Cargo tests"
            );
        }
        snapshot
            .files
            .sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(snapshot.files)
    }

    fn with_source<T>(
        &self,
        relative: &str,
        access: impl FnOnce(&platform::Directory, &str) -> Result<T>,
    ) -> Result<T> {
        let location = self.source_location(relative)?;
        access(location.parent(), location.name)
    }

    fn source_location<'a>(&'a self, relative: &'a str) -> Result<ProjectTarget<'a>> {
        let mut parts = source_components(relative)?;
        let name = parts.pop().context("missing project filename")?;
        self.directory.revalidate()?;
        let mut opened = Vec::with_capacity(parts.len());
        for directory in parts {
            let parent = opened.last().unwrap_or(&self.directory);
            opened.push(parent.child_directory(directory, false)?);
        }
        Ok(ProjectTarget {
            root: &self.directory,
            directories: opened,
            name,
        })
    }

    /// Create one new note. Existing files are never opened for writing.
    pub(crate) fn create_note(&self, name: &str, content: &str) -> Result<PathBuf> {
        validate_note_name(name)?;
        ensure!(
            content.len() <= MAX_TEXT_BYTES && !content.contains('\0'),
            "note must be UTF-8 text of at most {MAX_TEXT_BYTES} bytes without NUL characters"
        );
        self.directory.revalidate()?;
        let mut file = self.directory.create_file(name)?;
        let written = (|| {
            file.write_all(content.as_bytes())?;
            file.sync_all()
        })();
        if let Err(error) = written {
            return match platform::remove_created_file(&file) {
                Ok(()) => Err(error).context("could not finish the new note; failed file removed"),
                Err(cleanup) => Err(error).with_context(|| {
                    format!(
                        "could not finish the new note; a partial file may remain at {} (cleanup failed: {cleanup})",
                        self.path().join(name).display()
                    )
                }),
            };
        }
        Ok(self.path().join(name))
    }
}

pub(crate) fn source_components(relative: &str) -> Result<Vec<&str>> {
    let parts: Vec<_> = relative.split(['/', '\\']).collect();
    ensure!(
        relative.len() <= MAX_SOURCE_PATH_BYTES && parts.len() <= MAX_SOURCE_DEPTH + 1,
        "project filename or nesting is too long"
    );
    for part in &parts {
        validate_filename(part)?;
    }
    Ok(parts)
}

pub(crate) fn is_cargo_snapshot_path(path: &Path) -> bool {
    let Some(parts) = path
        .to_str()
        .and_then(|relative| source_components(relative).ok())
    else {
        return false;
    };
    let Some((name, directories)) = parts.split_last() else {
        return false;
    };
    directories
        .iter()
        .all(|directory| source_directory(directory))
        && cargo_snapshot_filename(name)
}

fn optional_file(parent: &platform::Directory, name: &str) -> Result<Option<File>> {
    match parent.read_file(name) {
        Ok(file) => Ok(Some(file)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.raw_os_error() == Some(2)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn stage_text(parent: &platform::Directory, text: &str) -> Result<(String, File)> {
    let name = format!(".home-ai-edit-{}.tmp", uuid::Uuid::new_v4().simple());
    let mut stage = parent.create_file(&name)?;
    if let Err(error) = write_contents(&mut stage, text) {
        return Err(discard_stage(
            parent,
            &name,
            &stage,
            error.into(),
            "could not make a durable staging file",
        ));
    }
    Ok((name, stage))
}

fn write_contents(file: &mut File, text: &str) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(text.as_bytes())?;
    file.set_len(text.len() as u64)?;
    file.sync_all()
}

fn discard_stage(
    parent: &platform::Directory,
    name: &str,
    stage: &File,
    failure: anyhow::Error,
    context: &str,
) -> anyhow::Error {
    match platform::remove_created_file(stage) {
        Ok(()) => failure.context(context.to_owned()),
        Err(cleanup) => failure.context(format!(
            "{context}. A staging file may remain at {} (cleanup failed: {cleanup})",
            parent.path().join(name).display()
        )),
    }
}

struct ProjectTarget<'a> {
    root: &'a platform::Directory,
    directories: Vec<platform::Directory>,
    name: &'a str,
}

impl ProjectTarget<'_> {
    fn parent(&self) -> &platform::Directory {
        self.directories.last().unwrap_or(self.root)
    }
}

struct PreparedEdit<'a> {
    edit: &'a ProjectEdit<'a>,
    location: ProjectTarget<'a>,
    target: Option<File>,
    stage: Option<(String, File)>,
    changed: bool,
}

impl PreparedEdit<'_> {
    fn stage(&mut self) -> Result<()> {
        if self.edit.before != Some(self.edit.after) {
            let contents = self.edit.before.unwrap_or(self.edit.after);
            self.stage = Some(stage_text(self.location.parent(), contents)?);
        }
        Ok(())
    }

    fn apply(&mut self) -> Result<()> {
        let Some((_, stage)) = &self.stage else {
            return Ok(());
        };
        let parent = self.location.parent();
        parent.revalidate()?;
        if let Some(target) = &mut self.target {
            parent.validate_file(target, self.location.name)?;
            // A failed write may already have changed bytes.
            self.changed = true;
            write_contents(target, self.edit.after)?;
        } else {
            parent.publish_new_file(stage, self.location.name)?;
            self.changed = true;
        }
        Ok(())
    }

    fn finish(&mut self, rollback: bool) -> Result<()> {
        let Some((stage_name, stage)) = &self.stage else {
            return Ok(());
        };
        let parent = self.location.parent();
        if self.changed {
            if let (Some(target), Some(before)) = (&mut self.target, self.edit.before) {
                if rollback {
                    write_contents(target, before).with_context(|| {
                        format!(
                            "could not restore {}. Original text is at {}",
                            self.edit.relative,
                            parent.path().join(stage_name).display()
                        )
                    })?;
                }
            } else if !rollback {
                // This stage is now the committed new file.
                return Ok(());
            }
        }
        platform::remove_created_file(stage).with_context(|| {
            let path = if self.changed && self.target.is_none() {
                parent.path().join(self.location.name)
            } else {
                parent.path().join(stage_name)
            };
            format!("cleanup could not remove {}", path.display())
        })
    }
}

fn apply_prepared(edits: &mut [PreparedEdit<'_>]) -> Result<()> {
    let applied = (|| -> Result<()> {
        for edit in edits.iter_mut() {
            edit.stage()
                .with_context(|| format!("could not stage {}", edit.edit.relative))?;
        }
        for edit in edits.iter_mut() {
            edit.apply()
                .with_context(|| format!("could not apply {}", edit.edit.relative))?;
        }
        Ok(())
    })();
    let mut cleanup_errors = Vec::new();
    for edit in edits.iter_mut().rev() {
        if let Err(error) = edit.finish(applied.is_err()) {
            cleanup_errors.push(format!("{error:#}"));
        }
    }
    if cleanup_errors.is_empty() {
        return applied
            .context("the project edit batch could not be applied. Original files were restored");
    }
    let errors = cleanup_errors.join(". ");
    match applied {
        Ok(()) => anyhow::bail!("the edits were applied, and cleanup is incomplete. {errors}"),
        Err(error) => Err(error).context(format!(
            "the edit batch failed and rollback is incomplete. {errors}"
        )),
    }
}

struct DirectoryItem {
    name: String,
    directory: bool,
}

fn source_directory(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "target" | "build" | "dist" | "node_modules" | "venv" | "__pycache__" | "site-packages"
    )
}

fn cargo_snapshot_filename(name: &str) -> bool {
    ["Cargo.toml", "Cargo.lock"]
        .iter()
        .any(|value| value.eq_ignore_ascii_case(name))
        || Path::new(name)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "rs" | "txt" | "json" | "md"
                )
            })
}

fn searchable_source(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "makefile" | "dockerfile" | "justfile")
        || Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension,
                    "rs" | "py"
                        | "js"
                        | "jsx"
                        | "ts"
                        | "tsx"
                        | "go"
                        | "rb"
                        | "java"
                        | "kt"
                        | "swift"
                        | "c"
                        | "cpp"
                        | "cc"
                        | "h"
                        | "hpp"
                        | "cs"
                        | "sh"
                        | "ps1"
                        | "html"
                        | "css"
                        | "scss"
                        | "sql"
                        | "toml"
                        | "json"
                        | "yaml"
                        | "yml"
                        | "xml"
                        | "md"
                        | "txt"
                )
            })
}

fn visit_source_files(
    directory: &platform::Directory,
    relative: &Path,
    depth: usize,
    remaining: &mut usize,
    visit: &mut impl FnMut(&platform::Directory, &str, &str) -> Result<bool>,
) -> Result<bool> {
    let mut items = directory.items(remaining)?;
    items.sort_by_cached_key(|item| item.name.to_ascii_lowercase());
    for item in items {
        let name = &item.name;
        if validate_filename(name).is_err() {
            continue;
        }
        let path = relative.join(name);
        let normalized = path
            .to_str()
            .context("invalid source filename")?
            .replace('\\', "/");
        if source_components(&normalized).is_err() {
            continue;
        }
        if !item.directory {
            if !visit(directory, name, &normalized)? {
                return Ok(false);
            }
        } else if depth < MAX_SOURCE_DEPTH && source_directory(name) {
            let child = directory.child_directory(name, true)?;
            if !visit_source_files(&child, &path, depth + 1, remaining, visit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

struct TestSnapshot {
    files: Vec<(PathBuf, String)>,
    bytes: usize,
    remaining: usize,
}

impl Default for TestSnapshot {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            bytes: 0,
            remaining: MAX_TEST_ENTRIES,
        }
    }
}

impl TestSnapshot {
    fn collect(
        &mut self,
        directory: &platform::Directory,
        relative: &Path,
        depth: usize,
        tests: bool,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_SOURCE_DEPTH,
            "Python package nesting is too deep"
        );
        for item in directory.items(&mut self.remaining)? {
            let name = item.name.as_str();
            if validate_filename(name).is_err() {
                continue;
            }
            if item.directory {
                if !source_directory(name) {
                    continue;
                }
                let child = directory.child_directory(name, true)?;
                let tests = tests || name.eq_ignore_ascii_case("tests");
                if tests || optional_file(&child, "__init__.py")?.is_some() {
                    self.collect(&child, &relative.join(name), depth + 1, tests)?;
                }
            } else if Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
            {
                self.push(directory, relative, name)?;
            }
        }
        Ok(())
    }

    fn collect_cargo(
        &mut self,
        directory: &platform::Directory,
        relative: &Path,
        depth: usize,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_SOURCE_DEPTH,
            "Cargo project nesting is too deep"
        );
        for item in directory.items(&mut self.remaining)? {
            let name = item.name.as_str();
            if validate_filename(name).is_err() {
                continue;
            }
            if item.directory {
                if source_directory(name) {
                    let child = directory.child_directory(name, true)?;
                    self.collect_cargo(&child, &relative.join(name), depth + 1)?;
                }
            } else if cargo_snapshot_filename(name) {
                self.push(directory, relative, name)?;
            }
        }
        Ok(())
    }

    fn push(&mut self, directory: &platform::Directory, relative: &Path, name: &str) -> Result<()> {
        ensure!(
            self.files.len() < MAX_TEST_FILES,
            "the project has too many test source files"
        );
        let path = relative.join(name);
        source_components(path.to_str().context("invalid test source path")?)?;
        // Verify file identity and link count independently of enumeration.
        let source = bounded_text(&mut directory.read_file(name)?, MAX_TEXT_BYTES)?;
        self.bytes += source.len();
        ensure!(
            self.bytes <= MAX_TEST_BYTES,
            "the project source snapshot is too large for an isolated test run"
        );
        self.files.push((path, source));
        Ok(())
    }
}

/// Validate the full operation filename before displaying an approval request.
/// The same check runs again immediately before project I/O.
pub(crate) fn validate_filename(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 120
            && !name.starts_with(['.', ' '])
            && !name.ends_with(['.', ' '])
            && name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'.' | b'_' | b'-')
            }),
        "choose one filename using letters, numbers, spaces, dots, underscores, or hyphens"
    );
    ensure!(
        !reserved_device(name),
        "Windows device names are unavailable"
    );
    ensure!(
        !sensitive_component(name),
        "credential files and private application metadata are outside project access"
    );
    Ok(())
}

pub(crate) fn validate_note_name(name: &str) -> Result<()> {
    validate_filename(name)?;
    ensure!(
        Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md")
                || extension.eq_ignore_ascii_case("txt")),
        "new reports and notes must use a .md or .txt filename"
    );
    Ok(())
}

fn reserved_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

fn sensitive_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with('.') {
        return true;
    }
    let stem = lower.split('.').next().unwrap_or(&lower);
    let credential_word = stem.split(['-', '_', ' ']).any(|word| {
        matches!(
            word,
            "credentials"
                | "credential"
                | "secrets"
                | "secret"
                | "password"
                | "passwords"
                | "token"
                | "tokens"
                | "auth"
                | "apikey"
        )
    });
    credential_word
        || matches!(
            stem,
            "project-folders"
                | "credentials"
                | "credential"
                | "secrets"
                | "secret"
                | "password"
                | "passwords"
                | "token"
                | "tokens"
                | "auth"
                | "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ed25519"
                | "known_hosts"
                | "authorized_keys"
                | "login data"
                | "local state"
                | "cookies"
                | "ntuser"
                | "sam"
                | "security"
                | "system"
        )
        || matches!(
            Path::new(&lower)
                .extension()
                .and_then(|value| value.to_str()),
            Some("pem" | "key" | "pfx" | "p12" | "kdbx" | "keychain")
        )
}

fn bounded_text(file: &mut File, cap: usize) -> Result<String> {
    ensure!(
        file.metadata()?.len() <= cap as u64,
        "text file exceeds the {cap}-byte limit"
    );
    let mut bytes = Vec::new();
    Read::by_ref(file)
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= cap, "text file exceeds the {cap}-byte limit");
    ensure!(!bytes.contains(&0), "file contains binary NUL characters");
    String::from_utf8(bytes).context("file must contain valid UTF-8 text")
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct Identity {
    volume: u64,
    file_id: [u8; 16],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrustedFolder {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    identity: Identity,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryEvent {
    version: u16,
    change: Change,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Trust { folder: TrustedFolder },
    Revoke { name: String },
}

#[derive(Default)]
struct RegistryState {
    folders: BTreeMap<String, TrustedFolder>,
}

impl RegistryState {
    fn apply(&mut self, change: Change) -> Result<()> {
        match change {
            Change::Trust { folder } => {
                ensure!(
                    canonical_trust_name(&folder.name)? == folder.name,
                    "trusted folder journal contains a noncanonical name"
                );
                if let Some(existing) = self.folders.get(&folder.name) {
                    ensure!(
                        existing.path == folder.path && existing.identity == folder.identity,
                        "trusted folder name changed without a revocation"
                    );
                }
                ensure!(
                    self.folders.len() < MAX_TRUSTED_FOLDERS
                        || self.folders.contains_key(&folder.name),
                    "the trusted folder limit has been reached"
                );
                self.folders.insert(folder.name.clone(), folder);
            }
            Change::Revoke { name } => {
                ensure!(
                    canonical_trust_name(&name)? == name,
                    "trusted folder journal contains a noncanonical name"
                );
                self.folders.remove(&name);
            }
        }
        Ok(())
    }
}

fn canonical_trust_name(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name.len() <= 48
            && name.trim() == name
            && !name.contains("  ")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'-')),
        "folder names use 1 to 48 ASCII letters, digits, single spaces, or hyphens"
    );
    Ok(name.to_ascii_lowercase())
}

/// Durable trust state in the supplied application's own metadata directory.
/// Every operation rereads the locked journal so revocations from other local
/// processes take effect when they next choose a folder.
pub(crate) struct Registry {
    directory: platform::Directory,
    store: Mutex<File>,
}

impl Registry {
    /// The directory may be created as one child beneath an existing directory.
    /// Callers supply the application's metadata path, such as `workspace/.local`.
    pub(crate) fn load(state_directory: &Path) -> Result<Self> {
        let state_directory = std::path::absolute(state_directory)?;
        let directory = platform::Directory::store_directory(&state_directory)?;
        let store = directory.journal_file("project-folders.jsonl")?;
        let registry = Self {
            directory,
            store: Mutex::new(store),
        };
        registry.entries()?;
        Ok(registry)
    }

    pub(crate) fn entries(&self) -> Result<Vec<TrustedFolder>> {
        self.with_state(|_, state, _| Ok(state.folders.into_values().collect()))
    }

    /// Save a named trust grant. Replacing a name pointing at another directory
    /// requires revocation first, so an existing name cannot silently move.
    pub(crate) fn trust(&self, name: &str, folder: &ProjectFolder) -> Result<()> {
        let name = canonical_trust_name(name)?;
        folder.directory.revalidate()?;
        ensure!(
            folder.directory.identity()? != self.directory.identity()?,
            "the application's private metadata directory cannot be trusted as a project"
        );
        let entry = TrustedFolder {
            name: name.clone(),
            path: folder.path().to_owned(),
            identity: folder.directory.identity()?,
        };
        self.with_state(|store, mut state, committed| {
            if let Some(existing) = state.folders.get(&name) {
                ensure!(
                    existing.path == entry.path && existing.identity == entry.identity,
                    "this name already identifies another folder; revoke it before reusing the name"
                );
                return Ok(());
            }
            append_change(
                store,
                &mut state,
                committed,
                Change::Trust { folder: entry },
            )
        })
    }

    /// Reopen and verify a named folder. Active selection belongs to the caller.
    pub(crate) fn choose(&self, name: &str) -> Result<ProjectFolder> {
        let name = canonical_trust_name(name)?;
        self.with_state(|_, state, _| {
            let entry = state
                .folders
                .get(&name)
                .context("the named folder is not trusted")?;
            let folder = reopen_trusted(entry)?;
            ensure!(
                folder.directory.identity()? != self.directory.identity()?,
                "the application's private metadata directory is unavailable as a project"
            );
            Ok(folder)
        })
    }

    pub(crate) fn revoke(&self, name: &str) -> Result<bool> {
        let name = canonical_trust_name(name)?;
        self.with_state(|store, mut state, committed| {
            if !state.folders.contains_key(&name) {
                return Ok(false);
            }
            append_change(store, &mut state, committed, Change::Revoke { name })?;
            Ok(true)
        })
    }

    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut File, RegistryState, u64) -> Result<T>,
    ) -> Result<T> {
        self.directory.revalidate()?;
        let mut store = self
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("trusted folder store lock was interrupted"))?;
        store.lock()?;
        let result = (|| {
            self.directory
                .validate_file(&store, "project-folders.jsonl")?;
            let (state, committed) = read_state(&mut store)?;
            operation(&mut store, state, committed)
        })();
        let unlock = store.unlock();
        let output = result?;
        unlock?;
        Ok(output)
    }
}

fn reopen_trusted(entry: &TrustedFolder) -> Result<ProjectFolder> {
    let folder = ProjectFolder::select(&entry.path)?;
    ensure!(
        folder.directory.identity()? == entry.identity,
        "the trusted folder identity changed; revoke and explicitly select it again"
    );
    Ok(folder)
}

fn read_state(store: &mut File) -> Result<(RegistryState, u64)> {
    ensure!(
        store.metadata()?.len() <= MAX_REGISTRY_BYTES,
        "trusted folder journal exceeds its 1 MiB limit"
    );
    store.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    Read::by_ref(store)
        .take(MAX_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_REGISTRY_BYTES,
        "trusted folder journal exceeds its 1 MiB limit"
    );
    let committed = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let mut state = RegistryState::default();
    for line in bytes[..committed]
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let event: RegistryEvent =
            serde_json::from_slice(line).context("invalid trusted folder journal record")?;
        ensure!(
            event.version == REGISTRY_VERSION,
            "unsupported trusted folder registry version"
        );
        state.apply(event.change)?;
    }
    Ok((state, committed as u64))
}

fn append_change(
    store: &mut File,
    state: &mut RegistryState,
    committed: u64,
    change: Change,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(&RegistryEvent {
        version: REGISTRY_VERSION,
        change,
    })?;
    bytes.push(b'\n');
    ensure!(
        committed + bytes.len() as u64 <= MAX_REGISTRY_BYTES,
        "trusted folder journal reached its 1 MiB limit"
    );
    // Validate state transitions before writing. The journal owns this metadata
    // file, including repair of a final record interrupted by a previous crash.
    let event: RegistryEvent = serde_json::from_slice(&bytes)?;
    state.apply(event.change)?;
    store.set_len(committed)?;
    store.seek(SeekFrom::Start(committed))?;
    store.write_all(&bytes)?;
    store.sync_all()?;
    Ok(())
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::{c_void, OsString},
        fs::OpenOptions,
        io,
        mem::{size_of, size_of_val, zeroed},
        os::windows::{
            ffi::OsStringExt,
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle},
        },
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_SYSTEM, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY,
        },
    };

    type Handle = *mut c_void;
    const READ_ATTRIBUTES: u32 = 0x80;
    const TRAVERSE_DIRECTORY: u32 = 0x20;
    const DELETE: u32 = 0x1_0000;
    const SYNCHRONIZE: u32 = 0x10_0000;
    const SHARE_READ_WRITE: u32 = 3;
    const OPEN: u32 = 1;
    const CREATE: u32 = 2;
    const OPEN_IF: u32 = 3;
    const DIRECTORY: u32 = 1;
    const NON_DIRECTORY: u32 = 0x40;
    const SYNCHRONOUS_IO: u32 = 0x20;
    const OPEN_REPARSE_POINT: u32 = 0x20_0000;
    const ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: Handle,
        object_name: *mut UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }

    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        creation_time: [u32; 2],
        access_time: [u32; 2],
        write_time: [u32; 2],
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    #[repr(C)]
    struct FileIdInformation {
        volume: u64,
        id: [u8; 16],
    }

    #[repr(C)]
    struct RenameInformation {
        replace_if_exists: u8,
        root_directory: Handle,
        filename_length: u32,
        filename: [u16; 120],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtCreateFile(
            file_handle: *mut Handle,
            desired_access: u32,
            object_attributes: *mut ObjectAttributes,
            io_status: *mut IoStatusBlock,
            allocation_size: *const i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *const c_void,
            ea_length: u32,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
        fn NtSetInformationFile(
            file_handle: Handle,
            io_status: *mut IoStatusBlock,
            file_information: *mut c_void,
            length: u32,
            class: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root_path: *const u16) -> u32;
        fn GetFileType(file: Handle) -> u32;
        fn GetFileInformationByHandle(file: Handle, information: *mut FileInformation) -> i32;
        fn GetFileInformationByHandleEx(
            file: Handle,
            class: u32,
            information: *mut c_void,
            bytes: u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            file: Handle,
            class: u32,
            information: *const c_void,
            bytes: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            file: Handle,
            buffer: *mut u16,
            characters: u32,
            flags: u32,
        ) -> u32;
    }

    #[derive(Debug)]
    pub(super) struct Directory {
        // Keeping every ancestor open without FILE_SHARE_DELETE prevents the
        // selected path from being renamed or replaced during an operation.
        handles: Vec<File>,
        path: PathBuf,
        listing: Mutex<()>,
    }

    impl Directory {
        pub(super) fn open(path: &Path) -> Result<Self> {
            let (drive, components) = local_components(path)?;
            ensure!(
                !components.is_empty(),
                "select a project folder below the drive root"
            );
            Self::open_components(drive, &components, false)
        }

        fn open_components(drive: char, components: &[&str], store: bool) -> Result<Self> {
            let root = format!("{drive}:\\");
            let mut wide: Vec<u16> = root.encode_utf16().collect();
            wide.push(0);
            // Only drive-letter paths reach this call. Remote mapped drives are
            // rejected before opening files, and UNC/device namespaces never reach it.
            let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
            ensure!(
                matches!(kind, 2 | 3 | 6),
                "project folders must be on a local disk"
            );
            let root = OpenOptions::new()
                .read(true)
                .share_mode(SHARE_READ_WRITE)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(format!(r"\\?\{drive}:\"))
                .context("open the selected local volume")?;
            validate_kind(&root, true)?;
            let mut handles = vec![root];
            for (index, component) in components.iter().enumerate() {
                let parent = handles.last().context("missing directory anchor")?;
                let list = if !store && index + 1 == components.len() {
                    FILE_LIST_DIRECTORY
                } else {
                    0
                };
                let child = open_child(
                    parent,
                    component,
                    READ_ATTRIBUTES | SYNCHRONIZE | TRAVERSE_DIRECTORY | list,
                    OPEN,
                    DIRECTORY,
                    SHARE_READ_WRITE,
                )
                .with_context(|| format!("open selected directory component {component}"))?;
                validate_kind(&child, true)?;
                handles.push(child);
            }
            let path = final_path(handles.last().context("missing directory anchor")?)?;
            // Recheck resolved long names as well, so an 8.3 directory alias
            // cannot disguise a credential or application metadata directory.
            parse_components(&path, store)?;
            Ok(Self {
                handles,
                path,
                listing: Mutex::new(()),
            })
        }

        pub(super) fn store_directory(path: &Path) -> Result<Self> {
            let (drive, mut components) = local_components_allow_store(path)?;
            let name = components
                .pop()
                .context("metadata directory cannot be a drive root")?;
            let mut parent = Self::open_components(drive, &components, true)?;
            parent.revalidate()?;
            let handle = open_child(
                parent.root(),
                name,
                READ_ATTRIBUTES | SYNCHRONIZE | TRAVERSE_DIRECTORY,
                OPEN_IF,
                DIRECTORY,
                SHARE_READ_WRITE,
            )
            .context("open the application's project metadata directory")?;
            validate_kind(&handle, true)?;
            parent.path = final_path(&handle)?;
            local_components_allow_store(&parent.path)?;
            parent.handles.push(handle);
            Ok(parent)
        }

        fn root(&self) -> &File {
            self.handles
                .last()
                .expect("a directory always owns its volume anchor")
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        pub(super) fn items(&self, remaining: &mut usize) -> Result<Vec<DirectoryItem>> {
            self.revalidate()?;
            let _listing = self
                .listing
                .lock()
                .map_err(|_| anyhow::anyhow!("project directory listing was interrupted"))?;
            let mut buffer = [0u64; 2048];
            let mut class = FileFullDirectoryRestartInfo;
            let mut items = Vec::new();
            loop {
                let success = unsafe {
                    GetFileInformationByHandleEx(
                        self.root().as_raw_handle(),
                        class as u32,
                        buffer.as_mut_ptr().cast(),
                        size_of_val(&buffer) as u32,
                    )
                };
                if success == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                        break;
                    }
                    return Err(error).context("list the pinned project directory");
                }
                class = FileFullDirectoryInfo;
                // FileFullDirectoryInfo requires eight-byte alignment. Decode
                // its bounded variable-length records without struct casts.
                let records = unsafe {
                    std::slice::from_raw_parts(buffer.as_ptr().cast(), size_of_val(&buffer))
                };
                parse_items(records, remaining, &mut items)?;
            }
            Ok(items)
        }

        pub(super) fn child_directory(&self, name: &str, list_entries: bool) -> Result<Self> {
            let list = if list_entries { FILE_LIST_DIRECTORY } else { 0 };
            let child = open_child(
                self.root(),
                name,
                READ_ATTRIBUTES | SYNCHRONIZE | TRAVERSE_DIRECTORY | list,
                OPEN,
                DIRECTORY,
                SHARE_READ_WRITE,
            )
            .with_context(|| format!("open project directory {name}"))?;
            validate_kind(&child, true)?;
            let path = final_path(&child)?;
            self.validate_child_path(&path, name)?;
            Ok(Self {
                handles: vec![child],
                path,
                listing: Mutex::new(()),
            })
        }

        pub(super) fn revalidate(&self) -> Result<()> {
            for handle in &self.handles {
                validate_kind(handle, true)?;
            }
            ensure!(
                final_path(self.root())? == self.path,
                "selected directory path changed"
            );
            Ok(())
        }

        pub(super) fn identity(&self) -> Result<Identity> {
            let mut information: FileIdInformation = unsafe { zeroed() };
            // FILE_ID_INFO provides the full 128-bit identifier, including ReFS.
            let success = unsafe {
                GetFileInformationByHandleEx(
                    self.root().as_raw_handle(),
                    18,
                    (&mut information as *mut FileIdInformation).cast(),
                    size_of::<FileIdInformation>() as u32,
                )
            };
            ensure!(
                success != 0,
                "cannot identify selected directory: {}",
                io::Error::last_os_error()
            );
            Ok(Identity {
                volume: information.volume,
                file_id: information.id,
            })
        }

        pub(super) fn read_file(&self, name: &str) -> Result<File> {
            self.open_file(name, 1, OPEN, 1)
        }

        pub(super) fn edit_file(&self, name: &str) -> Result<File> {
            self.open_file(name, 1 | 2, OPEN, 0)
        }

        pub(super) fn create_file(&self, name: &str) -> Result<File> {
            // DELETE access is used only to clean up this newly created file if
            // its initial write fails. Existing files fail FILE_CREATE atomically.
            self.open_file(name, 2 | DELETE, CREATE, 0)
        }

        pub(super) fn publish_new_file(&self, source: &File, name: &str) -> Result<()> {
            self.revalidate()?;
            let mut info = RenameInformation {
                replace_if_exists: 0,
                root_directory: null_mut(),
                filename_length: 0,
                filename: [0; 120],
            };
            let filename: Vec<_> = name.encode_utf16().collect();
            ensure!(
                filename.len() <= info.filename.len(),
                "filename is too long"
            );
            info.filename[..filename.len()].copy_from_slice(&filename);
            info.filename_length = (filename.len() * 2) as u32;
            let mut status = IoStatusBlock {
                status: 0,
                information: 0,
            };
            // NtSetInformationFile resolves a simple name with a null root
            // in the staged file's current parent. The stage is our own
            // exclusive handle in the pinned project directory.
            let result = unsafe {
                NtSetInformationFile(
                    source.as_raw_handle(),
                    &mut status,
                    (&mut info as *mut RenameInformation).cast(),
                    size_of::<RenameInformation>() as u32,
                    10, // FileRenameInformation
                )
            };
            if result < 0 {
                return Err(io::Error::from_raw_os_error(unsafe {
                    RtlNtStatusToDosError(result) as i32
                }))
                .with_context(|| format!("could not publish new project file {name}"));
            }
            Ok(())
        }

        pub(super) fn journal_file(&self, name: &str) -> Result<File> {
            self.open_file(name, 1 | 2, OPEN_IF, SHARE_READ_WRITE)
        }

        fn open_file(&self, name: &str, access: u32, disposition: u32, share: u32) -> Result<File> {
            let file = open_child(
                self.root(),
                name,
                access | READ_ATTRIBUTES | SYNCHRONIZE,
                disposition,
                NON_DIRECTORY,
                share,
            )
            .with_context(|| format!("open project file {name}"))?;
            if let Err(error) = self.validate_file(&file, name) {
                if disposition == CREATE {
                    remove_created_file(&file).context(
                        "failed to clean up the newly created file after validation failed",
                    )?;
                }
                return Err(error);
            }
            Ok(file)
        }

        pub(super) fn validate_file(&self, file: &File, name: &str) -> Result<()> {
            let information = validate_kind(file, false)?;
            ensure!(
                information.links == 1,
                "project files with multiple hard links are unavailable"
            );
            let path = final_path(file)?;
            self.validate_child_path(&path, name)
        }

        fn validate_child_path(&self, path: &Path, name: &str) -> Result<()> {
            ensure!(
                path.parent() == Some(self.path.as_path())
                    && path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(name)),
                "object handle resolved outside the selected project path"
            );
            Ok(())
        }
    }

    fn parse_items(
        mut records: &[u8],
        remaining: &mut usize,
        items: &mut Vec<DirectoryItem>,
    ) -> Result<()> {
        const NAME_OFFSET: usize = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        const ATTRIBUTES_OFFSET: usize = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileAttributes);
        const LENGTH_OFFSET: usize = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength);
        loop {
            ensure!(
                records.len() >= NAME_OFFSET,
                "invalid directory entry header"
            );
            let get = |offset| {
                u32::from_le_bytes(
                    records[offset..offset + 4]
                        .try_into()
                        .expect("entry header"),
                )
            };
            let next = get(0) as usize;
            let attributes = get(ATTRIBUTES_OFFSET);
            let length = get(LENGTH_OFFSET) as usize;
            let record_len = if next == 0 { records.len() } else { next };
            ensure!(
                record_len <= records.len()
                    && record_len >= NAME_OFFSET
                    && next.is_multiple_of(8)
                    && length <= record_len - NAME_OFFSET
                    && length.is_multiple_of(2),
                "invalid directory entry length"
            );
            let name = records[NAME_OFFSET..NAME_OFFSET + length]
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>();
            const DOT: u16 = b'.' as u16;
            if name.as_slice() != [DOT] && name.as_slice() != [DOT, DOT] {
                *remaining = remaining
                    .checked_sub(1)
                    .context("the project has too many directory entries")?;
                if attributes
                    & (ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)
                    == 0
                {
                    if let Ok(name) = String::from_utf16(&name) {
                        items.push(DirectoryItem {
                            name,
                            directory: attributes & ATTRIBUTE_DIRECTORY != 0,
                        });
                    }
                }
            }
            if next == 0 {
                return Ok(());
            }
            records = &records[next..];
        }
    }

    /// Called exclusively for handles obtained with FILE_CREATE. Cleanup is
    /// attached to that exact new object, so no pathname can substitute a file.
    pub(super) fn remove_created_file(file: &File) -> Result<()> {
        let delete = 1_u8;
        ensure!(
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    4, // FileDispositionInfo
                    (&delete as *const u8).cast(),
                    size_of::<u8>() as u32,
                )
            } != 0,
            "cannot remove the failed new file: {}",
            io::Error::last_os_error()
        );
        Ok(())
    }

    fn local_components(path: &Path) -> Result<(char, Vec<&str>)> {
        parse_components(path, false)
    }

    fn local_components_allow_store(path: &Path) -> Result<(char, Vec<&str>)> {
        parse_components(path, true)
    }

    fn parse_components(path: &Path, store: bool) -> Result<(char, Vec<&str>)> {
        let value = path
            .to_str()
            .context("folder path must contain valid Unicode")?;
        let bytes = value.as_bytes();
        ensure!(
            bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
                && !value.contains('\0'),
            "select an absolute local drive path such as C:\\Projects\\Example"
        );
        let components: Vec<_> = value[3..]
            .split(['\\', '/'])
            .filter(|component| !component.is_empty())
            .collect();
        for component in &components {
            ensure!(
                *component != "."
                    && *component != ".."
                    && !component.ends_with(['.', ' '])
                    && !component.chars().any(|character| character.is_control()
                        || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
                    && !reserved_device(component),
                "folder path contains a traversal, device, or ambiguous component"
            );
            let private_store = store && component.eq_ignore_ascii_case(".local");
            ensure!(
                private_store || !sensitive_component(component),
                "credential directories and private metadata are outside project access"
            );
        }
        Ok(((bytes[0] as char).to_ascii_uppercase(), components))
    }

    fn open_child(
        parent: &File,
        name: &str,
        access: u32,
        disposition: u32,
        kind: u32,
        share: u32,
    ) -> io::Result<File> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = u16::try_from(wide.len() * 2)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "filename is too long"))?;
        let mut name = UnicodeString {
            length: bytes,
            maximum_length: bytes,
            buffer: wide.as_mut_ptr(),
        };
        let mut attributes = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: parent.as_raw_handle(),
            object_name: &mut name,
            // OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE. The kernel rejects any
            // filesystem reparse while resolving this one relative component.
            attributes: 0x40 | 0x1000,
            security_descriptor: null_mut(),
            security_quality_of_service: null_mut(),
        };
        let mut handle = null_mut();
        let mut status = IoStatusBlock {
            status: 0,
            information: 0,
        };
        // All pointers remain valid for this synchronous call. A successful
        // handle is immediately transferred to File for deterministic closure.
        let result = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &mut attributes,
                &mut status,
                null(),
                0x80,
                share,
                disposition,
                kind | SYNCHRONOUS_IO | OPEN_REPARSE_POINT,
                null(),
                0,
            )
        };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(unsafe {
                RtlNtStatusToDosError(result) as i32
            }));
        }
        if handle.is_null() || handle as isize == -1 {
            return Err(io::Error::other(
                "Windows returned an invalid project handle",
            ));
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn validate_kind(file: &File, directory: bool) -> Result<FileInformation> {
        ensure!(
            unsafe { GetFileType(file.as_raw_handle()) } == 1,
            "project access requires a regular disk object"
        );
        let mut information: FileInformation = unsafe { zeroed() };
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } != 0,
            "cannot inspect project object: {}",
            io::Error::last_os_error()
        );
        ensure!(
            information.attributes & ATTRIBUTE_REPARSE_POINT == 0,
            "symbolic links, junctions, and other reparse points are unavailable"
        );
        ensure!(
            (information.attributes & ATTRIBUTE_DIRECTORY != 0) == directory,
            "project object has an unexpected file type"
        );
        Ok(information)
    }

    fn final_path(file: &File) -> Result<PathBuf> {
        let mut wide = vec![0; 32768];
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                wide.as_mut_ptr(),
                wide.len() as u32,
                0,
            )
        } as usize;
        ensure!(
            length > 0 && length < wide.len(),
            "cannot resolve project file handle: {}",
            io::Error::last_os_error()
        );
        let path = OsString::from_wide(&wide[..length]);
        let path = path
            .to_str()
            .context("resolved path is not valid Unicode")?;
        let path = path
            .strip_prefix(r"\\?\")
            .context("resolved project object is not a local drive path")?;
        // The public boundary rejects verbatim syntax. Remove the internal
        // Win32 namespace prefix so saved paths pass the same selection checks.
        let bytes = path.as_bytes();
        ensure!(
            bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':',
            "resolved project object is outside a local drive"
        );
        Ok(PathBuf::from(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_reject_escape_devices_credentials_and_executable_notes() {
        for name in [
            "../outside.txt",
            "subdir/report.md",
            r"subdir\report.md",
            r"C:\outside.txt",
            r"\\server\outside.txt",
            r"\\?\C:\outside.txt",
            "note.txt:stream",
            "NUL.txt",
            "com1.txt",
            "CON .md",
            "note.txt.",
            "note.txt ",
            " note.txt",
            ".env",
            "credentials.json",
            "client-secret.json",
            "access_token.txt",
            "id_rsa",
            "private.pem",
            "project-folders.jsonl",
        ] {
            assert!(validate_filename(name).is_err(), "accepted {name}");
        }
        for name in ["run.ps1", "page.html", "app.exe", "script.cmd"] {
            assert!(validate_note_name(name).is_err(), "accepted {name}");
        }
        assert!(validate_filename("main.rs").is_ok());
        assert!(validate_note_name("Meeting notes.MD").is_ok());
        assert!(validate_note_name("status-2026.txt").is_ok());
    }

    #[test]
    fn trust_names_are_case_insensitive_and_unambiguous() -> Result<()> {
        assert_eq!(canonical_trust_name("Home AI")?, "home ai");
        assert_eq!(canonical_trust_name("HOME-AI")?, "home-ai");
        for name in ["", " Home AI", "Home AI ", "Home  AI", "../home", "home_ai"] {
            assert!(canonical_trust_name(name).is_err(), "accepted {name}");
        }
        Ok(())
    }

    #[test]
    fn source_paths_allow_nested_files_and_reject_escapes() {
        assert_eq!(
            source_components(r"src/models\numbers.py").unwrap(),
            ["src", "models", "numbers.py"]
        );
        for path in [
            "",
            "/absolute.py",
            r"C:\absolute.py",
            r"\\server\absolute.py",
            "src/../outside.py",
            "src//main.py",
            "src/main.py:stream",
            "src/NUL.py",
            "src/.git/config",
            "src/credentials/settings.py",
        ] {
            assert!(source_components(path).is_err(), "accepted {path}");
        }
    }

    #[cfg(windows)]
    fn workspace() -> Result<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .prefix("home-project-files-")
            .tempdir()?)
    }

    #[cfg(windows)]
    #[test]
    fn windows_source_search_limits_output_and_ignores_unavailable_content() -> Result<()> {
        use std::fs;

        let workspace = workspace()?;
        let root = workspace.path();
        for directory in ["src", "target", ".git", "credentials"] {
            fs::create_dir(root.join(directory))?;
        }
        let source = "first line\nconst timeOut: usize = 42;\n";
        for path in [
            "src/alpha.rs",
            "src/beta.py",
            "target/generated.rs",
            ".git/config.txt",
            "credentials/settings.json",
            "secret.json",
            "binary.exe",
        ] {
            fs::write(root.join(path), source)?;
        }
        fs::write(root.join("noise.rs"), b"timeout\0binary")?;
        fs::write(
            root.join("oversized.md"),
            "timeout".repeat(MAX_SEARCH_FILE_BYTES),
        )?;
        let folder = ProjectFolder::select(root)?;
        let query = SourceQuery::new("TIMEOUT").unwrap();
        let search = folder.search_source(&query)?;
        assert_eq!(
            search.matches,
            [
                SourceMatch {
                    path: "src/alpha.rs".into(),
                    line: 2
                },
                SourceMatch {
                    path: "src/beta.py".into(),
                    line: 2
                },
            ]
        );
        assert!(!search.truncated);
        fs::write(root.join("src/more.ts"), "timeout\ntimeout\n")?;
        let search = folder.search_source(&query)?;
        assert_eq!(search.matches.len(), MAX_SEARCH_MATCHES);
        assert!(search.truncated);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_scoped_reads_and_new_notes_preserve_existing_data() -> Result<()> {
        let workspace = workspace()?;
        let folder = ProjectFolder::select(workspace.path())?;
        std::fs::write(workspace.path().join("existing.txt"), "original")?;
        assert_eq!(folder.read_text("EXISTING.TXT")?, "original");
        assert!(folder.create_note("existing.txt", "replacement").is_err());
        assert_eq!(folder.read_text("existing.txt")?, "original");
        let path = folder.create_note("new-note.md", "New note\n")?;
        assert_eq!(path.parent(), Some(folder.path()));
        assert_eq!(folder.read_text("new-note.md")?, "New note\n");
        assert!(folder
            .create_note("large.txt", &"a".repeat(MAX_TEXT_BYTES + 1))
            .is_err());
        assert!(!workspace.path().join("large.txt").exists());
        std::fs::write(
            workspace.path().join("too-large.txt"),
            vec![b'x'; MAX_TEXT_BYTES + 1],
        )?;
        assert!(folder.read_text("too-large.txt").is_err());
        std::fs::write(workspace.path().join("binary.txt"), [0, 1])?;
        assert!(folder.read_text("binary.txt").is_err());
        std::fs::write(workspace.path().join("invalid.txt"), [0xff])?;
        assert!(folder.read_text("invalid.txt").is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_nested_edits_compare_exact_bytes_and_preserve_conflicts() -> Result<()> {
        let workspace = workspace()?;
        let src = workspace.path().join("source");
        std::fs::create_dir(&src)?;
        std::fs::write(src.join("sum.py"), "def sum(a, b):\r\n    return a - b\r\n")?;
        let folder = ProjectFolder::select(workspace.path())?;
        let initial = folder.read_source("source/sum.py")?.unwrap();
        assert!(initial.contains("\r\n"));
        let changed = initial.replace("a - b", "a + b");
        std::fs::write(src.join("sum.py"), "# External edit\n")?;
        assert!(folder
            .apply_edit("source/sum.py", Some(&initial), &changed)
            .is_err());
        assert_eq!(
            std::fs::read_to_string(src.join("sum.py"))?,
            "# External edit\n"
        );
        std::fs::write(src.join("sum.py"), &initial)?;
        folder.apply_edit("source/sum.py", Some(&initial), &changed)?;
        assert_eq!(std::fs::read_to_string(src.join("sum.py"))?, changed);

        assert_eq!(folder.read_source("source/new.py")?, None);
        assert!(folder.read_source("missing-parent/new.py").is_err());
        folder.apply_edit("source/new.py", None, "# New file\n")?;
        assert!(folder
            .apply_edit("source/new.py", None, "# Do not replace\n")
            .is_err());
        assert_eq!(std::fs::read_to_string(src.join("new.py"))?, "# New file\n");
        assert_eq!(std::fs::read_dir(&src)?.count(), 2);

        std::fs::hard_link(src.join("sum.py"), src.join("alias.py"))?;
        assert!(folder.read_source("source/alias.py").is_err());
        assert!(folder
            .apply_edit("source/alias.py", Some(&changed), "bad")
            .is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_batch_checks_all_baselines_before_writing_and_applies_nested_files() -> Result<()> {
        let workspace = workspace()?;
        std::fs::create_dir(workspace.path().join("src"))?;
        let root = workspace.path();
        let first = root.join("one.rs");
        let second = root.join("src/two.rs");
        std::fs::write(&first, "one\r\n")?;
        std::fs::write(&second, "two\n")?;
        let folder = ProjectFolder::select(root)?;
        let first_edit = ProjectEdit {
            relative: "one.rs",
            before: Some("one\r\n"),
            after: "changed one\r\n",
        };
        let valid = ProjectEdit {
            relative: "src/two.rs",
            before: Some("two\n"),
            after: "changed two\n",
        };
        let stale = ProjectEdit {
            before: Some("old two\n"),
            ..valid
        };
        assert!(folder.apply_edits(&[first_edit, stale]).is_err());
        assert_eq!(std::fs::read_to_string(&first)?, "one\r\n");
        assert_eq!(std::fs::read_to_string(&second)?, "two\n");
        let duplicate = ProjectEdit {
            relative: r"SRC\TWO.RS",
            ..valid
        };
        assert!(folder.apply_edits(&[valid, duplicate]).is_err());
        folder.apply_edits(&[first_edit, valid])?;
        assert_eq!(std::fs::read_to_string(&first)?, "changed one\r\n");
        assert_eq!(std::fs::read_to_string(&second)?, "changed two\n");
        assert_eq!(std::fs::read_dir(root)?.count(), 2);
        assert_eq!(std::fs::read_dir(root.join("src"))?.count(), 1);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_batch_rolls_back_existing_and_new_files_when_later_publish_fails() -> Result<()> {
        let workspace = workspace()?;
        let root = workspace.path();
        std::fs::write(root.join("existing.rs"), "before")?;
        let folder = ProjectFolder::select(root)?;
        let edits = [
            ProjectEdit {
                relative: "existing.rs",
                before: Some("before"),
                after: "after",
            },
            ProjectEdit {
                relative: "created.rs",
                before: None,
                after: "our new source",
            },
            ProjectEdit {
                relative: "conflict.rs",
                before: None,
                after: "would overwrite",
            },
        ];
        let mut prepared = folder.prepare_edits(&edits)?;
        std::fs::write(root.join("conflict.rs"), "external file")?;
        let error = apply_prepared(&mut prepared).unwrap_err();
        assert!(format!("{error:#}").contains("Original files were restored"));
        drop(prepared);
        assert_eq!(std::fs::read_to_string(root.join("existing.rs"))?, "before");
        assert_eq!(
            std::fs::read_to_string(root.join("conflict.rs"))?,
            "external file"
        );
        assert!(!root.join("created.rs").exists());
        assert_eq!(std::fs::read_dir(root)?.count(), 2);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_cargo_snapshot_and_voice_catalog_are_scoped_and_sorted() -> Result<()> {
        let workspace = workspace()?;
        let root = workspace.path();
        let folder = ProjectFolder::select(root)?;
        assert!(folder.snapshot_cargo_tests().is_err());
        for directory in [
            "src",
            "tests",
            "target",
            ".cargo",
            "credentials",
            "child",
            "child/src",
        ] {
            std::fs::create_dir(root.join(directory))?;
        }
        let expected = [
            "build.rs",
            "Cargo.lock",
            "Cargo.toml",
            "child/Cargo.toml",
            "child/src/lib.rs",
            "src/lib.rs",
            "tests/case.json",
            "tests/smoke.rs",
        ];
        for file in expected.into_iter().chain([
            "target/generated.rs",
            ".cargo/config.toml",
            "credentials/private.rs",
        ]) {
            std::fs::write(root.join(file), file)?;
        }
        std::fs::write(root.join("bin"), [0, 1, 0, 2])?;
        std::fs::write(
            root.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"nightly\"",
        )?;
        let catalog = folder.source_catalog()?;
        assert_eq!(
            catalog,
            [
                "build.rs",
                "Cargo.lock",
                "Cargo.toml",
                "child/Cargo.toml",
                "child/src/lib.rs",
                "rust-toolchain.toml",
                "src/lib.rs",
                "tests/case.json",
                "tests/smoke.rs",
            ]
        );
        let snapshot = folder.snapshot_cargo_tests()?;
        let files: BTreeSet<_> = snapshot
            .iter()
            .map(|(path, contents)| {
                let normalized = path.to_str().unwrap().replace('\\', "/");
                assert_eq!(&normalized, contents);
                normalized
            })
            .collect();
        assert_eq!(files, expected.map(str::to_owned).into());
        assert_eq!(snapshot, folder.snapshot_cargo_tests()?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_python_snapshot_keeps_sources_and_tests_under_the_selected_folder() -> Result<()> {
        let workspace = workspace()?;
        let folder = ProjectFolder::select(workspace.path())?;
        for directory in ["calculator", "tests", "tests/unit", ".git", "other", "venv"] {
            std::fs::create_dir(workspace.path().join(directory))?;
        }
        for file in [
            "main.py",
            "calculator/__init__.py",
            "calculator/operations.py",
            "tests/unit/test_operations.py",
            "tests/unit/example.json",
            "other/ignored.py",
            "venv/__init__.py",
            ".git/hooks.py",
            ".env",
            "client-secret.py",
        ] {
            std::fs::write(workspace.path().join(file), "fixture")?;
        }
        let snapshot = folder.snapshot_python_tests()?;
        let paths: Vec<_> = snapshot.iter().map(|tuple| tuple.0.clone()).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from(r"calculator\__init__.py"),
                PathBuf::from(r"calculator\operations.py"),
                PathBuf::from("main.py"),
                PathBuf::from(r"tests\unit\test_operations.py"),
            ]
        );
        assert!(snapshot.iter().all(|(_, contents)| contents == "fixture"));
        std::fs::hard_link(
            workspace.path().join("main.py"),
            workspace.path().join("tests/alias.py"),
        )?;
        assert!(folder.snapshot_python_tests().is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_hardlinks_and_pins_the_selected_directory() -> Result<()> {
        let workspace = workspace()?;
        let project = workspace.path().join("project");
        std::fs::create_dir(&project)?;
        std::fs::write(workspace.path().join("outside.txt"), "outside")?;
        std::fs::hard_link(
            workspace.path().join("outside.txt"),
            project.join("alias.txt"),
        )?;
        let folder = ProjectFolder::select(&project)?;
        assert!(folder.read_text("alias.txt").is_err());
        assert!(std::fs::rename(&project, workspace.path().join("moved")).is_err());
        assert!(folder.create_note("../outside.txt", "replacement").is_err());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("outside.txt"))?,
            "outside"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_cleanup_removes_only_the_owned_failed_creation() -> Result<()> {
        let workspace = workspace()?;
        std::fs::write(workspace.path().join("existing.md"), "original")?;
        let folder = ProjectFolder::select(workspace.path())?;
        let mut created = folder.directory.create_file("failed.md")?;
        created.write_all(b"partial")?;
        platform::remove_created_file(&created)?;
        drop(created);
        assert!(!workspace.path().join("failed.md").exists());
        assert_eq!(folder.read_text("existing.md")?, "original");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_trust_registry_persists_revokes_and_detects_root_substitution() -> Result<()> {
        let workspace = workspace()?;
        let project = workspace.path().join("project");
        std::fs::create_dir(&project)?;
        let state = workspace.path().join(".local");
        let first = Registry::load(&state)?;
        let folder = ProjectFolder::select(&project)?;
        first.trust("Home AI", &folder)?;
        let second = Registry::load(&state)?;
        assert_eq!(second.entries()?.len(), 1);
        assert_eq!(second.entries()?[0].name, "home ai");
        assert!(folder.same_folder(&second.choose("HOME AI")?)?);
        drop(folder);
        std::fs::rename(&project, workspace.path().join("original"))?;
        std::fs::create_dir(&project)?;
        assert!(first.choose("home ai").is_err());
        assert!(second.revoke("HOME AI")?);
        assert!(first.entries()?.is_empty());
        assert!(first.choose("home ai").is_err());
        assert!(!first.revoke("home ai")?);
        let replacement = ProjectFolder::select(&project)?;
        first.trust("Home AI", &replacement)?;
        assert!(replacement.same_folder(&second.choose("home ai")?)?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_registry_repairs_only_an_incomplete_final_record() -> Result<()> {
        let workspace = workspace()?;
        let state = workspace.path().join(".local");
        let registry = Registry::load(&state)?;
        let folder = ProjectFolder::select(workspace.path())?;
        registry.trust("project", &folder)?;
        let journal = state.join("project-folders.jsonl");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)?
            .write_all(b"{incomplete")?;
        assert_eq!(registry.entries()?.len(), 1);
        assert!(registry.revoke("project")?);
        assert!(Registry::load(&state)?.entries()?.is_empty());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)?
            .write_all(b"{invalid}\n")?;
        assert!(registry.entries().is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_selection_rejects_device_network_and_sensitive_paths() -> Result<()> {
        for path in [
            r"\\?\C:\Projects",
            r"\\.\C:\Projects",
            r"\\server\share\project",
            r"C:\project\..\other",
            r"C:project",
            r"C:\Users\User\.ssh",
            r"C:\Projects\.git\objects",
            r"C:\Projects\con.txt",
            r"C:\Projects\project.",
        ] {
            assert!(
                ProjectFolder::select(Path::new(path)).is_err(),
                "accepted {path}"
            );
        }
        let workspace = workspace()?;
        std::fs::create_dir(workspace.path().join(".local"))?;
        assert!(ProjectFolder::select(&workspace.path().join(".local")).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_symlinks_cannot_bypass_the_directory_or_file_boundary() -> Result<()> {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let workspace = workspace()?;
        let project = workspace.path().join("project");
        let outside = workspace.path().join("outside");
        std::fs::create_dir(&project)?;
        std::fs::create_dir(&outside)?;
        std::fs::write(outside.join("source.txt"), "outside")?;
        // Windows requires Developer Mode or symbolic-link privileges. A host
        // without either cannot construct this fixture. Hardlink and pinned-root
        // checks are separate unconditional Windows tests.
        if let Err(error) = symlink_dir(&outside, workspace.path().join("linked-project")) {
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314)
            {
                eprintln!("symlink fixture unavailable without Windows Developer Mode");
                return Ok(());
            }
            return Err(error.into());
        }
        assert!(ProjectFolder::select(&workspace.path().join("linked-project")).is_err());
        assert!(
            ProjectFolder::select(&workspace.path().join("linked-project").join("child")).is_err()
        );
        symlink_file(outside.join("source.txt"), project.join("linked.txt"))?;
        let folder = ProjectFolder::select(&project)?;
        assert!(folder.read_text("linked.txt").is_err());
        assert!(folder.create_note("linked.txt", "replacement").is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("source.txt"))?,
            "outside"
        );
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use anyhow::bail;

    #[derive(Debug)]
    pub(super) struct Directory;

    pub(super) fn remove_created_file(_file: &File) -> Result<()> {
        bail!("scoped project files currently require Windows")
    }

    impl Directory {
        pub(super) fn open(_path: &Path) -> Result<Self> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn path(&self) -> &Path {
            unreachable!("directory construction fails on this platform")
        }

        pub(super) fn items(&self, _remaining: &mut usize) -> Result<Vec<DirectoryItem>> {
            anyhow::bail!("trusted project folders are available on Windows")
        }

        pub(super) fn revalidate(&self) -> Result<()> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn identity(&self) -> Result<Identity> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn store_directory(_path: &Path) -> Result<Self> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn read_file(&self, _name: &str) -> Result<File> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn create_file(&self, _name: &str) -> Result<File> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn edit_file(&self, _name: &str) -> Result<File> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn child_directory(&self, _name: &str, _list_entries: bool) -> Result<Self> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn publish_new_file(&self, _source: &File, _name: &str) -> Result<()> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn journal_file(&self, _name: &str) -> Result<File> {
            bail!("scoped project files currently require Windows")
        }

        pub(super) fn validate_file(&self, _file: &File, _name: &str) -> Result<()> {
            bail!("scoped project files currently require Windows")
        }
    }
}
