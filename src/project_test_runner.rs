use anyhow::{ensure, Context, Result};
use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
};

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const CARGO_TEST: &str = "cargo.exe test --offline --locked";
const PYTHON_UNITTEST: &str =
    "python.exe -I -B -S -X utf8 -m unittest discover -s . -p test_*.py -v";
const PYTHON_UNITTEST_WITH_TESTS_DIR: &str = concat!(
    "python.exe -I -B -S -X utf8 -c \"",
    "import os, sys, unittest; sys.path.insert(0, os.getcwd()); ",
    "suite = unittest.TestLoader().discover('.', 'test_*.py'); ",
    "suite.addTests(unittest.TestLoader().discover('tests', 'test_*.py', 'tests')); ",
    "result = unittest.TextTestRunner(verbosity=2).run(suite); ",
    "sys.exit(0 if result.testsRun and result.wasSuccessful() else 1)\""
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestCommand {
    PythonUnittest,
    PythonUnittestWithTestsDir,
    CargoTest,
}

pub(crate) struct TestResult {
    pub(crate) passed: bool,
    pub(crate) output: String,
}

impl TestCommand {
    pub(crate) fn for_files(files: &[(PathBuf, String)]) -> Self {
        let mut tests_dir = false;
        for (path, _) in files {
            let normalized = path
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if normalized == "tests/__init__.py" {
                return Self::PythonUnittest;
            }
            tests_dir |= normalized.starts_with("tests/");
        }
        if tests_dir {
            Self::PythonUnittestWithTestsDir
        } else {
            Self::PythonUnittest
        }
    }

    pub(crate) fn preview(self) -> &'static str {
        match self {
            Self::PythonUnittest => PYTHON_UNITTEST,
            Self::PythonUnittestWithTestsDir => PYTHON_UNITTEST_WITH_TESTS_DIR,
            Self::CargoTest => CARGO_TEST,
        }
    }

    pub(crate) fn run(self, files: &[(PathBuf, String)]) -> Result<TestResult> {
        validate_sources(self, files)?;
        platform::run(self, files)
    }
}

fn validate_sources(command: TestCommand, files: &[(PathBuf, String)]) -> Result<()> {
    ensure!(
        !files.is_empty() && files.len() <= MAX_FILES,
        "test snapshot must contain between one and {MAX_FILES} files"
    );
    let mut seen = HashSet::with_capacity(files.len());
    let mut bytes = 0;
    let mut includes_test = false;
    let mut has_manifest = false;
    let mut has_lockfile = false;
    for (path, content) in files {
        let path = path.to_str().filter(|path| path.is_ascii());
        let path = path
            .filter(|path| path.len() <= 200 && !path.contains(':'))
            .map(Path::new)
            .ok_or_else(|| anyhow::anyhow!("invalid source path in test snapshot"))?;
        let mut key = String::new();
        for part in path.components() {
            let Component::Normal(name) = part else {
                anyhow::bail!("test snapshot paths must stay inside the project");
            };
            let name = name.to_str().expect("checked ASCII path");
            crate::project_files::validate_filename(name)?;
            if !key.is_empty() {
                key.push('/');
            }
            key.push_str(&name.to_ascii_lowercase());
        }
        let name = key.rsplit('/').next().context("empty test source path")?;
        if command == TestCommand::CargoTest {
            ensure!(
                matches!(name, "cargo.toml" | "cargo.lock")
                    || path.extension().is_some_and(|ext| ["rs", "txt", "json"]
                        .iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))),
                "the Cargo snapshot supports Rust source, Cargo manifests, lockfiles, and text fixtures"
            );
            has_manifest |= key == "cargo.toml";
            has_lockfile |= key == "cargo.lock";
        } else {
            ensure!(
                path.extension().is_some_and(|ext| ext == "py"),
                "the Python test snapshot supports only .py files"
            );
            includes_test |= name.starts_with("test_");
        }
        ensure!(seen.insert(key), "duplicate Windows path in test snapshot");
        ensure!(
            content.len() <= MAX_FILE_BYTES && !content.contains('\0'),
            "test source file exceeds its limit or contains NUL"
        );
        bytes += content.len();
        ensure!(
            bytes <= MAX_SOURCE_BYTES,
            "test snapshot exceeds the total source size limit"
        );
    }
    if command == TestCommand::CargoTest {
        ensure!(
            has_manifest && has_lockfile,
            "Cargo tests need Cargo.toml and Cargo.lock in the selected project root"
        );
    } else {
        ensure!(includes_test, "test snapshot contains no test_*.py files");
    }
    Ok(())
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub(super) fn run(_command: TestCommand, _files: &[(PathBuf, String)]) -> Result<TestResult> {
        anyhow::bail!("isolated project test execution is available on Windows")
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use anyhow::anyhow;
    use std::{
        env,
        ffi::{c_void, OsStr, OsString},
        fs::{self, File},
        io::{self, Read},
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            fs::MetadataExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        process::Command,
        ptr::{null, null_mut},
        thread,
    };
    use uuid::Uuid;
    use windows_sys::Win32::{
        Foundation::{
            LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
                SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_W,
            },
            FreeSid, GetSecurityDescriptorSacl,
            Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
            CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION,
            OBJECT_INHERIT_ACE, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
        },
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE,
        },
        System::{
            JobObjects::{
                CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            },
            Pipes::CreatePipe,
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
                InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
                WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
                DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            },
        },
    };

    const PYTHON_TIME_LIMIT_SECS: u32 = 30;
    const CARGO_TIME_LIMIT_SECS: u32 = 90;
    const PROCESS_BYTES: usize = 512 * 1024 * 1024;
    const MAX_OUTPUT_BYTES: usize = 16 * 1024;
    const MAX_RUNTIME_BYTES: u64 = 200 * 1024 * 1024;
    const MAX_RUST_RUNTIME_BYTES: u64 = 1024 * 1024 * 1024;
    const PYTHON_DIR: &str = ".local/python/cpython-3.12.14-windows-x86_64-none";
    const RUST_TARGET: &str = "x86_64-pc-windows-msvc";

    pub(super) fn run(command: TestCommand, files: &[(PathBuf, String)]) -> Result<TestResult> {
        let sandbox = tempfile::Builder::new()
            .prefix("home-ai-project-test-")
            .tempdir()
            .context("create disposable project test directory")?;
        let profile = Profile::create()?;
        grant_access(
            sandbox.path(),
            profile.sid,
            FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
        )?;
        let project = sandbox.path().join("project");
        for (path, contents) in files {
            let target = project.join(path);
            fs::create_dir_all(target.parent().expect("snapshot file has a parent"))?;
            fs::write(target, contents)?;
        }
        if command == TestCommand::CargoTest {
            let scratch = sandbox.path().join("scratch");
            fs::create_dir(&scratch)?;
            grant_access(
                &scratch,
                profile.sid,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE,
            )?;
            set_low_integrity(&scratch)?;
            let (cargo, variables) = stage_cargo(sandbox.path(), &scratch)?;
            launch(&profile, &cargo, &project, command, &variables)
        } else {
            let runtime = env::current_dir()?.join(PYTHON_DIR);
            ensure!(
                runtime.join("python.exe").is_file(),
                "isolated tests need the bundled Python runtime at {PYTHON_DIR}"
            );
            let python = sandbox.path().join("python");
            stage_runtime(&runtime, &python)?;
            launch(&profile, &python.join("python.exe"), &project, command, &[])
        }
    }

    fn stage_runtime(source: &Path, target: &Path) -> Result<()> {
        fn copy(source: &Path, target: &Path, total: &mut u64, depth: usize) -> Result<()> {
            ensure!(depth <= 32, "bundled Python runtime directory is too deep");
            let metadata = fs::symlink_metadata(source)?;
            ensure!(
                metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "bundled Python runtime contains a reparse point"
            );
            if metadata.is_dir() {
                fs::create_dir(target)?;
                for entry in fs::read_dir(source)? {
                    let entry = entry?;
                    if ["site-packages", "__pycache__"]
                        .iter()
                        .any(|name| entry.file_name() == *name)
                    {
                        continue;
                    }
                    copy(
                        &entry.path(),
                        &target.join(entry.file_name()),
                        total,
                        depth + 1,
                    )?;
                }
            } else {
                ensure!(
                    metadata.is_file(),
                    "bundled Python asset is not a regular file"
                );
                *total = total
                    .checked_add(metadata.len())
                    .context("Python asset size overflow")?;
                ensure!(
                    *total <= MAX_RUNTIME_BYTES,
                    "bundled Python exceeds its copy limit"
                );
                // Copy bytes into a newly created file so the destination keeps its
                // parent ACL. CopyFile can preserve source ACLs on Windows.
                let mut source = File::open(source)?;
                let mut output = File::create_new(target)?;
                let copied = io::copy(&mut (&mut source).take(metadata.len() + 1), &mut output)?;
                ensure!(
                    copied == metadata.len(),
                    "bundled Python asset changed during copy"
                );
            }
            Ok(())
        }

        let metadata = fs::symlink_metadata(source)?;
        ensure!(
            metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "the bundled Python runtime must be a local directory"
        );
        fs::create_dir(target)?;
        let mut total = 0;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            if ["DLLs", "Lib", "python.exe"]
                .iter()
                .any(|fixed| name == *fixed)
                || entry.path().extension().is_some_and(|ext| ext == "dll")
            {
                copy(&entry.path(), &target.join(name), &mut total, 0)?;
            }
        }
        Ok(())
    }

    struct CargoStage {
        bytes: u64,
    }

    impl CargoStage {
        fn copy(&mut self, source: &Path, target: &Path) -> Result<()> {
            let metadata = fs::symlink_metadata(source)
                .with_context(|| format!("find Cargo runtime asset {}", source.display()))?;
            ensure!(
                metadata.is_file()
                    && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "Cargo runtime asset must be a local regular file"
            );
            self.bytes = self
                .bytes
                .checked_add(metadata.len())
                .context("Cargo runtime size overflow")?;
            ensure!(
                self.bytes <= MAX_RUST_RUNTIME_BYTES,
                "installed Cargo runtime exceeds its copy limit"
            );
            let mut input = File::open(source)?;
            let mut output = File::create_new(target)?;
            let copied = io::copy(&mut (&mut input).take(metadata.len() + 1), &mut output)?;
            ensure!(
                copied == metadata.len(),
                "Cargo runtime asset changed during copy"
            );
            Ok(())
        }

        fn copy_matching(
            &mut self,
            source: &Path,
            target: &Path,
            extensions: &[&str],
        ) -> Result<()> {
            let metadata = fs::symlink_metadata(source)?;
            ensure!(
                metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "Cargo runtime asset directory must be local"
            );
            fs::create_dir_all(target)?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                if entry.path().extension().is_some_and(|ext| {
                    extensions
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
                }) {
                    self.copy(&entry.path(), &target.join(entry.file_name()))?;
                }
            }
            Ok(())
        }
    }

    fn stage_cargo(
        sandbox: &Path,
        scratch: &Path,
    ) -> Result<(PathBuf, Vec<(&'static str, OsString)>)> {
        // Locally installed stable toolchain. Never consult a project's
        // rust-toolchain file, PATH, or rustup proxy.
        let rustup = match env::var_os("RUSTUP_HOME") {
            Some(path) => PathBuf::from(path),
            None => {
                PathBuf::from(env::var_os("USERPROFILE").context("Windows requires USERPROFILE")?)
                    .join(".rustup")
            }
        };
        ensure!(
            rustup.is_absolute(),
            "RUSTUP_HOME must point to the installed toolchain"
        );
        let installed = rustup
            .join("toolchains")
            .join(format!("stable-{RUST_TARGET}"));
        let installed_bin = installed.join("bin");
        let sysroot = Path::new("lib").join("rustlib").join(RUST_TARGET);
        let toolchain = sandbox.join("toolchain");
        let bin = toolchain.join("bin");
        let rust_lib = toolchain.join(&sysroot).join("lib");
        let mut stage = CargoStage { bytes: 0 };
        stage
            .copy_matching(&installed_bin, &bin, &["dll"])
            .context("install the stable x64 MSVC Rust toolchain to use isolated Cargo tests")?;
        for name in ["cargo.exe", "rustc.exe", "rustdoc.exe"] {
            stage.copy(&installed_bin.join(name), &bin.join(name))?;
        }
        stage.copy_matching(
            &installed.join(&sysroot).join("lib"),
            &rust_lib,
            &["rlib", "rmeta", "lib", "dll"],
        )?;
        stage.copy_matching(
            &installed.join("lib/rustlib/etc"),
            &toolchain.join("lib/rustlib/etc"),
            &["natvis"],
        )?;

        let program_files = PathBuf::from(
            env::var_os("ProgramFiles(x86)").context("Windows requires ProgramFiles(x86)")?,
        );
        let native_lib = sandbox.join("native-libs");
        let vc = visual_cpp_tools(&program_files)?;
        let sdk = latest_version(&program_files.join("Windows Kits/10/Lib"))?;
        let installed_linker = vc.join("bin/Hostx64/x64");
        let linker_bin = sandbox.join("linker");
        fs::create_dir(&linker_bin)?;
        for name in [
            "link.exe",
            "cvtres.exe",
            "msobj140.dll",
            "mspdb140.dll",
            "mspdbcore.dll",
            "mspdbsrv.exe",
            "mspdbst.dll",
            "tbbmalloc.dll",
        ] {
            stage.copy(&installed_linker.join(name), &linker_bin.join(name))?;
        }
        let linker = linker_bin.join("link.exe");
        let native_paths = [
            native_lib.join("vc"),
            native_lib.join("um"),
            native_lib.join("ucrt"),
        ];
        for (source, target, names) in [
            (
                vc.join("lib/x64"),
                &native_paths[0],
                [
                    "msvcrt",
                    "libcmt",
                    "vcruntime",
                    "libvcruntime",
                    "oldnames",
                    "legacy_stdio_definitions",
                ]
                .as_slice(),
            ),
            (
                sdk.join("ucrt/x64"),
                &native_paths[2],
                ["ucrt", "libucrt"].as_slice(),
            ),
        ] {
            fs::create_dir_all(target)?;
            for name in names {
                let filename = format!("{name}.lib");
                stage.copy(&source.join(&filename), &target.join(&filename))
                    .context("install Visual Studio C++ Build Tools and the Windows SDK for isolated Cargo tests")?;
            }
        }
        stage.copy_matching(&sdk.join("um/x64"), &native_paths[1], &["lib"])?;

        let home = scratch.join("cargo-home");
        fs::create_dir(&home)?;
        // No host Cargo config, credentials, registry, or project toolchain
        // overrides are passed. Everything Cargo may write is disposable.
        let variables = vec![
            ("CARGO_BUILD_JOBS", "1".into()),
            ("CARGO_HOME", home.into_os_string()),
            ("CARGO_TARGET_DIR", scratch.join("target").into_os_string()),
            (
                "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER",
                linker.into_os_string(),
            ),
            ("LIB", env::join_paths(&native_paths)?),
            ("RUSTC", bin.join("rustc.exe").into_os_string()),
            ("RUSTDOC", bin.join("rustdoc.exe").into_os_string()),
            ("TEMP", scratch.as_os_str().to_owned()),
            ("TMP", scratch.as_os_str().to_owned()),
        ];
        Ok((bin.join("cargo.exe"), variables))
    }

    fn visual_cpp_tools(program_files: &Path) -> Result<PathBuf> {
        let vswhere = program_files.join("Microsoft Visual Studio/Installer/vswhere.exe");
        ensure!(
            vswhere.is_file(),
            "isolated Cargo tests require Visual Studio C++ Build Tools"
        );
        let output = Command::new(&vswhere)
            .args([
                "-latest",
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                "installationPath",
                "-utf8",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("locate the installed Visual Studio C++ libraries")?;
        ensure!(
            output.status.success(),
            "could not locate Visual Studio C++ Build Tools"
        );
        let install = Path::new(std::str::from_utf8(&output.stdout)?.trim());
        ensure!(
            install.is_absolute(),
            "Visual Studio C++ Build Tools are unavailable"
        );
        latest_version(&install.join("VC/Tools/MSVC"))
    }

    fn latest_version(directory: &Path) -> Result<PathBuf> {
        fs::read_dir(directory)
            .with_context(|| {
                format!(
                    "find the installed native libraries under {}",
                    directory.display()
                )
            })?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name();
                let version: Vec<u32> = name
                    .to_str()?
                    .split('.')
                    .map(str::parse)
                    .collect::<std::result::Result<_, _>>()
                    .ok()?;
                entry
                    .file_type()
                    .ok()?
                    .is_dir()
                    .then(|| (version, entry.path()))
            })
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, path)| path)
            .with_context(|| {
                format!(
                    "no suitable installed native libraries under {}",
                    directory.display()
                )
            })
    }

    struct Profile {
        name: Vec<u16>,
        sid: PSID,
    }

    impl Profile {
        fn create() -> Result<Self> {
            let name = wide(format!("HomeAI.Test.{}", Uuid::new_v4().simple()));
            let title = wide("Home AI project test");
            let description = wide("Isolated and disposable project test execution");
            let mut sid = null_mut();
            // A new, random profile has no pre-existing capabilities or exemptions.
            let status = unsafe {
                CreateAppContainerProfile(
                    name.as_ptr(),
                    title.as_ptr(),
                    description.as_ptr(),
                    null(),
                    0,
                    &mut sid,
                )
            };
            ensure!(
                status >= 0 && !sid.is_null(),
                "create isolated Windows test profile (0x{status:08X})"
            );
            Ok(Self { name, sid })
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            unsafe {
                FreeSid(self.sid);
                DeleteAppContainerProfile(self.name.as_ptr());
            }
        }
    }

    struct LocalMemory(*mut c_void);

    impl Drop for LocalMemory {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0) };
        }
    }

    fn grant_access(directory: &Path, sid: PSID, access: u32) -> Result<()> {
        let directory = wide(directory);
        let mut descriptor = null_mut();
        let mut old_acl = null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                directory.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old_acl,
                null_mut(),
                &mut descriptor,
            )
        };
        let _descriptor = LocalMemory(descriptor);
        win_status(status).context("read the disposable test directory's permissions")?;
        ensure!(
            !old_acl.is_null(),
            "the disposable test directory has no ACL"
        );
        let rule = EXPLICIT_ACCESS_W {
            grfAccessPermissions: access,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                ptstrName: sid.cast(),
                ..Default::default()
            },
        };

        let mut new_acl = null_mut();
        let status = unsafe { SetEntriesInAclW(1, &rule, old_acl, &mut new_acl) };
        let _new_acl = LocalMemory(new_acl.cast());
        win_status(status).context("grant isolated test directory access")?;
        let status = unsafe {
            SetNamedSecurityInfoW(
                directory.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_acl,
                null(),
            )
        };
        win_status(status).context("apply isolated test directory permissions")
    }

    fn set_low_integrity(directory: &Path) -> Result<()> {
        // Only the disposable build output directory is writable at low
        // integrity. The source and runtime keep their read-only grant.
        let description = wide("S:(ML;OICI;NW;;;LW)");
        let mut descriptor = null_mut();
        let mut label = null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        win_bool(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                description.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        })
        .context("create the disposable Cargo output security label")?;
        let _descriptor = LocalMemory(descriptor);
        win_bool(unsafe {
            GetSecurityDescriptorSacl(descriptor, &mut present, &mut label, &mut defaulted)
        })
        .context("read the disposable Cargo output security label")?;
        ensure!(
            present != 0 && !label.is_null(),
            "missing low-integrity Cargo output label"
        );
        let directory = wide(directory);
        win_status(unsafe {
            SetNamedSecurityInfoW(
                directory.as_ptr(),
                SE_FILE_OBJECT,
                LABEL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                label,
            )
        })
        .context("set low integrity on the disposable Cargo output directory")
    }

    struct Attributes {
        // Win32 initializes the attribute list in this aligned allocation.
        _memory: Vec<usize>,
        pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl Attributes {
        fn new(count: u32) -> Result<Self> {
            let mut bytes = 0;
            unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
            ensure!(bytes > 0, "could not size Windows test process attributes");
            let mut memory = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
            let pointer = memory.as_mut_ptr().cast();
            win_bool(unsafe { InitializeProcThreadAttributeList(pointer, count, 0, &mut bytes) })
                .context("initialize Windows test process attributes")?;
            Ok(Self {
                _memory: memory,
                pointer,
            })
        }

        fn set<T>(&self, attribute: u32, value: &T) -> Result<()> {
            win_bool(unsafe {
                UpdateProcThreadAttribute(
                    self.pointer,
                    0,
                    attribute as usize,
                    (value as *const T).cast(),
                    size_of::<T>(),
                    null_mut(),
                    null(),
                )
            })
            .with_context(|| format!("set Windows test process attribute {attribute}"))
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.pointer) };
        }
    }

    fn sandbox_job(cargo: bool) -> Result<OwnedHandle> {
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error()).context("create Windows resource limits");
        }
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        if cargo {
            // Cargo can launch the compiler, linker, and test executables.
            // All inherit the AppContainer token and the non-breakaway job.
            limit.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            limit.BasicLimitInformation.ActiveProcessLimit = 12;
            limit.ProcessMemoryLimit = 1536 * 1024 * 1024;
            limit.JobMemoryLimit = 3072 * 1024 * 1024;
        } else {
            limit.BasicLimitInformation.ActiveProcessLimit = 1;
            limit.ProcessMemoryLimit = PROCESS_BYTES;
        }
        win_bool(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limit as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })
        .context("set isolated test memory and process limits")?;
        Ok(job)
    }

    fn open_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
        let mut reader = null_mut();
        let mut writer = null_mut();
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        win_bool(unsafe { CreatePipe(&mut reader, &mut writer, &attributes, 0) })
            .context("open the isolated test output pipe")?;
        Ok(unsafe {
            (
                OwnedHandle::from_raw_handle(reader),
                OwnedHandle::from_raw_handle(writer),
            )
        })
    }

    fn launch(
        profile: &Profile,
        executable: &Path,
        project: &Path,
        test_command: TestCommand,
        variables: &[(&str, OsString)],
    ) -> Result<TestResult> {
        let cargo = test_command == TestCommand::CargoTest;
        let time_limit = if cargo {
            CARGO_TIME_LIMIT_SECS
        } else {
            PYTHON_TIME_LIMIT_SECS
        };
        let (output, writer) = open_pipe()?;
        win_bool(unsafe { SetHandleInformation(output.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) })
            .context("keep the test output reader out of the child")?;
        let (input, empty_writer) = open_pipe()?;
        drop(empty_writer);
        let inherited: [HANDLE; 2] = [input.as_raw_handle(), writer.as_raw_handle()];
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: profile.sid,
            Capabilities: null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let child_policy = 1_u32; // PROCESS_CREATION_CHILD_PROCESS_RESTRICTED
        let job = sandbox_job(cargo)?;
        let jobs = [job.as_raw_handle()];

        // CreateProcess uses pointers to these values while it creates the process.
        let attributes = Attributes::new(if cargo { 3 } else { 4 })?;
        attributes.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
        if !cargo {
            attributes.set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &child_policy)?;
        }
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
        let mut startup = STARTUPINFOEXW::default();
        let mut no_inherited_desktop = [0_u16];
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.lpDesktop = no_inherited_desktop.as_mut_ptr();
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = inherited[0];
        startup.StartupInfo.hStdOutput = inherited[1];
        startup.StartupInfo.hStdError = inherited[1];
        startup.lpAttributeList = attributes.pointer;
        let mut process = PROCESS_INFORMATION::default();
        let mut command = wide(test_command.preview());
        let program = wide(executable);
        let cwd = wide(project);
        let mut environment = Vec::new();
        // Windows needs LOCALAPPDATA to locate the random AppContainer profile.
        // It redirects that path for the child. The desktop environment may
        // contain user tokens, so pass only the variables Windows needs.
        let mut variables = variables.to_vec();
        for name in ["LOCALAPPDATA", "SYSTEMROOT", "WINDIR"] {
            let value = env::var_os(name).with_context(|| format!("Windows requires {name}"))?;
            variables.push((name, value));
        }
        variables.sort_unstable_by_key(|(name, _)| *name);
        for (name, value) in variables {
            environment.extend(name.encode_utf16());
            environment.push(b'=' as u16);
            environment.extend(value.encode_wide());
            environment.push(0);
        }
        environment.push(0);
        // Use the staged executable directly with a minimal environment.
        // The only inherited handles are the two anonymous pipes above.
        win_bool(unsafe {
            CreateProcessW(
                program.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_mut_ptr().cast(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            )
        })
        .context("start project tests inside the Windows AppContainer")?;
        let process_handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
        let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
        drop(writer);
        drop(input);
        let reader = thread::Builder::new()
            .name("project-test-output".into())
            .spawn(move || drain(File::from(output)))
            .context("start collecting isolated test output")?;
        let waited =
            unsafe { WaitForSingleObject(process_handle.as_raw_handle(), time_limit * 1000) };
        let timed_out = waited == WAIT_TIMEOUT;
        let status = if waited == WAIT_OBJECT_0 {
            let mut exit = 0;
            win_bool(unsafe { GetExitCodeProcess(process_handle.as_raw_handle(), &mut exit) })
                .context("read isolated test exit code")
                .map(|()| exit)
        } else if timed_out {
            let _ = unsafe { TerminateProcess(process_handle.as_raw_handle(), 1) };
            Ok(1)
        } else {
            Err(io::Error::last_os_error()).context("wait for the isolated project tests")
        };
        // On a timeout or wait failure kill the job before joining the pipe reader.
        drop(job);
        let mut output = reader
            .join()
            .map_err(|_| anyhow!("isolated test output reader stopped"))??;
        let code = status?;
        let mut passed = code == 0;
        if timed_out {
            output.push_str(&format!("\nTests timed out after {time_limit} seconds."));
        } else if !passed && output.trim().is_empty() {
            let tool = if cargo { "Cargo" } else { "Python" };
            output = format!("{tool} exited before writing a test result (0x{code:08X}).");
        } else if !cargo && passed && output.lines().any(|line| line.starts_with("Ran 0 tests ")) {
            passed = false;
            output.push_str("\nPython did not discover any tests.");
        }
        Ok(TestResult { passed, output })
    }

    fn drain(mut reader: File) -> Result<String> {
        let mut kept = Vec::new();
        let mut buffer = [0_u8; 4096];
        let mut truncated = false;
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let copied = count.min(MAX_OUTPUT_BYTES - kept.len());
            kept.extend_from_slice(&buffer[..copied]);
            truncated |= copied < count;
        }
        let mut output: String = String::from_utf8_lossy(&kept)
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
            .collect();
        if truncated {
            output.push_str("\n[Additional test output omitted.]");
        }
        Ok(output)
    }

    fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
        value.as_ref().encode_wide().chain([0]).collect()
    }

    fn win_status(status: u32) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    fn win_bool(result: i32) -> io::Result<()> {
        if result != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_accepts_only_unique_scoped_python_files() -> Result<()> {
        let good = vec![
            (PathBuf::from("test_example.py"), "import unittest".into()),
            (PathBuf::from("package/helper.py"), "answer = 42".into()),
        ];
        validate_sources(TestCommand::PythonUnittest, &good)?;
        assert_eq!(TestCommand::for_files(&good), TestCommand::PythonUnittest);
        let mut conventional = good.clone();
        conventional.push((
            PathBuf::from("tests/test_module.py"),
            "import unittest".into(),
        ));
        assert_eq!(
            TestCommand::for_files(&conventional),
            TestCommand::PythonUnittestWithTestsDir
        );
        conventional.push((PathBuf::from("tests/__init__.py"), String::new()));
        assert_eq!(
            TestCommand::for_files(&conventional),
            TestCommand::PythonUnittest
        );
        for bad in [
            "../outside.py",
            "/outside.py",
            "C:outside.py",
            ".git/hook.py",
            "credentials.py",
            "test_example.py:stream",
            "README.md",
            "TEST_EXAMPLE.py",
        ] {
            let mut files = good.clone();
            files.push((PathBuf::from(bad), "pass".into()));
            assert!(
                validate_sources(TestCommand::PythonUnittest, &files).is_err(),
                "accepted {bad}"
            );
        }
        assert!(validate_sources(TestCommand::PythonUnittest, &good[1..]).is_err());
        Ok(())
    }

    fn cargo_fixture(source: String) -> Vec<(PathBuf, String)> {
        vec![
            (
                "Cargo.toml".into(),
                "[package]\nname = \"isolated-example\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                    .into(),
            ),
            (
                "Cargo.lock".into(),
                "version = 4\n\n[[package]]\nname = \"isolated-example\"\nversion = \"0.1.0\"\n"
                    .into(),
            ),
            ("src/lib.rs".into(), source),
        ]
    }

    #[test]
    fn cargo_snapshot_requires_a_lockfile_and_ignores_host_configuration() -> Result<()> {
        let files = cargo_fixture("pub fn sample() {}".into());
        validate_sources(TestCommand::CargoTest, &files)?;
        assert_eq!(
            TestCommand::CargoTest.preview(),
            "cargo.exe test --offline --locked"
        );
        assert!(validate_sources(TestCommand::CargoTest, &files[1..]).is_err());
        let mut absent_lock = files.clone();
        absent_lock.remove(1);
        assert!(validate_sources(TestCommand::CargoTest, &absent_lock).is_err());
        for unexpected in [
            ".cargo/config.toml",
            "rust-toolchain.toml",
            "../outside.rs",
            "Cargo.toml:other",
        ] {
            let mut rejected = files.clone();
            rejected.push((unexpected.into(), String::new()));
            assert!(
                validate_sources(TestCommand::CargoTest, &rejected).is_err(),
                "accepted {unexpected}"
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows AppContainer, installed Rust MSVC, and Visual Studio Build Tools with Windows SDK"]
    fn cargo_compiles_and_runs_without_network_or_writes_to_source() -> Result<()> {
        use std::{fs, net::TcpListener};

        let private = tempfile::tempdir()?;
        let outside = private.path().join("fixture.txt");
        fs::write(&outside, "private test fixture")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let source = format!(
            r#"
pub fn add(left: u8, right: u8) -> u8 {{ left + right }}

#[cfg(test)]
mod tests {{
    #[test]
    fn computes_a_result() {{
        assert_eq!(super::add(2, 3), 5);
    }}

    #[test]
    fn project_source_is_read_only() {{
        assert!(std::fs::read_to_string("Cargo.toml").is_ok());
        assert!(std::fs::write("created-by-cargo-test", b"unexpected").is_err());
    }}

    #[test]
    fn host_file_and_loopback_are_inaccessible() {{
        assert!(std::fs::read_to_string({outside:?}).is_err());
        assert!(std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], {port})),
            std::time::Duration::from_millis(500),
        ).is_err());
    }}
}}
"#
        );
        let result = TestCommand::CargoTest.run(&cargo_fixture(source))?;
        println!("{}", result.output);
        assert!(result.passed, "isolated Cargo failed\n{}", result.output);
        assert!(
            result.output.contains("3 passed"),
            "Cargo did not run all three tests"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows AppContainer and bundled Python"]
    fn isolated_tests_pass_without_host_files_network_or_child_processes() -> Result<()> {
        use std::{fs, net::TcpListener};

        let private = tempfile::tempdir()?;
        let outside = private.path().join("fixture.txt");
        fs::write(&outside, "private test fixture")?;
        let outside = serde_json::to_string(&outside)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let source = format!(
            r#"import pathlib, socket, subprocess, sys, unittest
import calculator

class IsolatedTests(unittest.TestCase):
    def test_project_source(self):
        self.assertEqual(calculator.add(2, 3), 5)

    def test_read_only_cwd(self):
        with self.assertRaises(OSError):
            pathlib.Path('new-file.txt').write_text('must not be created')

    def test_private_file(self):
        with self.assertRaises(OSError):
            pathlib.Path({outside}).read_text()

    def test_no_child(self):
        with self.assertRaises(OSError):
            subprocess.run([sys.executable, '-c', 'pass'], check=True)

    def test_no_network(self):
        with self.assertRaises(OSError):
            with socket.create_connection(('127.0.0.1', {port}), 0.5):
                pass
"#,
        );
        let result = TestCommand::PythonUnittest.run(&[
            ("test_calculator.py".into(), source),
            (
                "calculator.py".into(),
                "def add(a, b):\n    return a + b\n".into(),
            ),
        ])?;
        println!("{}", result.output);
        assert!(result.passed, "isolated test failed\n{}", result.output);
        assert!(result.output.contains("Ran 5 tests"));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows AppContainer and bundled Python"]
    fn runs_root_and_conventional_python_tests_and_reports_failed_assertions() -> Result<()> {
        let files = vec![
            (
                "calculator.py".into(),
                "def add(a, b):\n    return a + b\n".into(),
            ),
            (
                "test_root.py".into(),
                r#"import unittest
class RootTest(unittest.TestCase):
    def test_root(self):
        self.assertTrue(True)
"#
                .into(),
            ),
            (
                "tests/test_calculator.py".into(),
                r#"import calculator, unittest
class CalculatorTest(unittest.TestCase):
    def test_add(self):
        self.assertEqual(calculator.add(2, 3), 6)
"#
                .into(),
            ),
        ];
        let result = TestCommand::for_files(&files).run(&files)?;
        println!("{}", result.output);
        assert!(!result.passed, "runner missed a failed assertion");
        assert!(result.output.contains("Ran 2 tests"));
        assert!(result.output.contains("test_root"));
        assert!(result.output.contains("AssertionError: 5 != 6"));
        Ok(())
    }
}
