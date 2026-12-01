use crate::{
    agent_plan::AgentPlan,
    agent_profiles::Profile,
    cargo_repair,
    desktop_control::{Access, Action as DesktopAction},
    permission_commands::{Command, EditTarget, MAX_EDIT_TARGETS, PROJECT_FILE_PAGE_SIZE},
    project_files::{
        source_components, validate_note_name, ProjectEdit, ProjectFolder, Registry, SourceQuery,
    },
    project_git::{
        self, Change as GitChange, CommitProposal, FeatureUpdateProposal, FeatureUpdateTarget,
        PublishedBranch, PushProposal, VerifiedPullCheckout,
    },
    project_pull_request::{
        self, actions::CiFailure, DraftPullRequest, LifecycleKind, LifecycleProposal,
        LifecycleReceipt,
    },
    project_test_runner::TestCommand,
    swarm_edits::{display_diff, EditBatch, EditInput, EditProposal},
};
use anyhow::{anyhow, ensure, Context, Result};
use home_face::{ApprovalView, PermissionAction, PermissionsMenu, PermissionsView};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, SyncSender},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;

const APPROVAL_WINDOW: Duration = Duration::from_secs(75);
const DIFF_REVIEW_WINDOW: Duration = Duration::from_secs(180);
const INVALID_ATTEMPTS: u8 = 3;

type Message = (Request, Option<oneshot::Sender<String>>);

#[derive(Clone)]
pub(crate) struct Permissions {
    requests: SyncSender<Message>,
    view: Arc<RwLock<PermissionsView>>,
}

enum Request {
    Voice(Command, Option<String>),
    Panel(PermissionAction),
    Desktop(DesktopAction, String),
    CaptureEdit(Vec<EditTarget>, oneshot::Sender<Result<EditSource>>),
    CaptureRepair(
        CargoSnapshot,
        Vec<PathBuf>,
        oneshot::Sender<Result<EditSource>>,
    ),
    ReviewEdit(EditSource, EditBatch, Completion),
    ReviewTests(TestSuite, Option<CargoSnapshot>, Completion),
    ReviewCommit(
        CargoSnapshot,
        &'static str,
        Option<Arc<CiFailure>>,
        oneshot::Sender<Result<Option<CommitReview>>>,
    ),
    CaptureCiFailure(u64, oneshot::Sender<Result<CiRepairSource>>),
    ReviewCiUpdate(u64, oneshot::Sender<Result<CiUpdateReview>>),
    ReviewPublication(oneshot::Sender<Result<Option<PublicationReview>>>),
    ReviewLifecycle(LifecycleKind, u64, oneshot::Sender<Result<LifecycleReview>>),
    ReviewAgents(Box<AgentPlan>, oneshot::Sender<Result<Vec<Profile>>>),
}

type Completion = oneshot::Sender<Result<ReviewedAction>>;
pub(crate) type CommitReview = oneshot::Receiver<Result<String>>;
type PublicationCompletion = oneshot::Sender<Result<PublicationReceipt>>;
pub(crate) type LifecycleReview = oneshot::Receiver<Result<LifecycleReceipt>>;
pub(crate) type CiUpdateReview = oneshot::Receiver<Result<CiUpdateReceipt>>;

pub(crate) struct CiUpdateReceipt {
    pub failure: Arc<CiFailure>,
    pub head: String,
}

pub(crate) struct CiRepairSource {
    pub source: EditSource,
    pub diagnostics: String,
    pub failure: Arc<CiFailure>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublicationKind {
    Push,
    Draft,
}

pub(crate) struct PublicationReview {
    pub kind: PublicationKind,
    pub result: oneshot::Receiver<Result<PublicationReceipt>>,
}

pub(crate) enum PublicationReceipt {
    Pushed { branch: String, destination: String },
    Draft { url: String },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProjectResult {
    pub summary: String,
    pub output: String,
    pub succeeded: bool,
}

pub(crate) struct ReviewedAction {
    pub report: ProjectResult,
    pub cargo: Option<CargoSnapshot>,
}

/// A tested or repaired snapshot can only continue in the workspace selection
/// that was approved. It carries exact bytes independently of future reads.
pub(crate) struct CargoSnapshot {
    scope: Scope,
    pub files: Vec<(PathBuf, String)>,
}

pub(crate) struct EditSource {
    scope: Scope,
    pub files: Vec<EditInput>,
    pub guidance: Option<String>,
    cargo_basis: Option<Vec<(PathBuf, String)>>,
    ci: Option<Arc<CiFailure>>,
}

#[derive(Clone, Copy)]
pub(crate) enum TestSuite {
    Python,
    Cargo,
}

impl TestSuite {
    fn snapshot(self, folder: &ProjectFolder) -> Result<Vec<(PathBuf, String)>> {
        match self {
            Self::Python => folder.snapshot_python_tests(),
            Self::Cargo => folder.snapshot_cargo_tests(),
        }
    }

    fn command(self, files: &[(PathBuf, String)]) -> TestCommand {
        match self {
            Self::Python => TestCommand::for_files(files),
            Self::Cargo => TestCommand::CargoTest,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Python => "Python unit tests",
            Self::Cargo => "Cargo tests",
        }
    }
}

struct Scope {
    folder: ProjectFolder,
    selection: u64,
}

enum Operation {
    Trust {
        name: String,
        folder: ProjectFolder,
    },
    Read {
        folder: ProjectFolder,
        file: PathBuf,
    },
    Search {
        scope: Scope,
        query: SourceQuery,
    },
    Save {
        folder: ProjectFolder,
        file: PathBuf,
        report: String,
    },
    Desktop(DesktopAction),
    Edit(EditSource, EditBatch, Completion),
    Undo(Scope, EditBatch),
    Test {
        scope: Scope,
        suite: TestSuite,
        command: TestCommand,
        files: Vec<(PathBuf, String)>,
        done: Completion,
    },
    Commit {
        tested: Arc<CargoSnapshot>,
        proposal: Box<CommitProposal>,
        ci: Option<Arc<CiFailure>>,
        done: oneshot::Sender<Result<String>>,
    },
    Push(Box<PushProposal>, PublicationCompletion),
    Draft(Box<DraftPullRequest>, PublicationCompletion),
    PullRequest {
        review: Box<PullRequestReview>,
        done: oneshot::Sender<Result<LifecycleReceipt>>,
    },
    CiUpdate {
        proposal: Box<FeatureUpdateProposal>,
        done: oneshot::Sender<Result<CiUpdateReceipt>>,
    },
    AgentRoster(Box<AgentPlan>, oneshot::Sender<Result<Vec<Profile>>>),
}

struct PullRequestReview {
    tested: Arc<CargoSnapshot>,
    checkout: VerifiedPullCheckout,
    proposal: LifecycleProposal,
}

impl Operation {
    fn voice_only(&self) -> bool {
        matches!(
            self,
            Self::Commit { .. }
                | Self::Push(..)
                | Self::Draft(..)
                | Self::PullRequest { .. }
                | Self::CiUpdate { .. }
                | Self::AgentRoster(..)
        ) || matches!(self, Self::Edit(source, ..) if source.ci.is_some())
    }
}

struct Pending {
    id: u64,
    code: String,
    instruction: String,
    action: Operation,
    expires: Instant,
    wrong_codes: u8,
}

struct State {
    registry: Result<Registry>,
    selected: Option<String>,
    selection: u64,
    catalog: Option<Vec<String>>,
    search_results: Option<String>,
    approved_edits: ApprovedEdits,
    last_edit: Option<EditBatch>,
    last_cargo_pass: Option<Arc<CargoSnapshot>>,
    publication: Option<Publication>,
    ci_repair: Option<CiRepairCommit>,
    pending: Option<Pending>,
    used_codes: HashSet<u16>,
    surface: ConsentSurface,
}

struct Publication {
    tested: Arc<CargoSnapshot>,
    hash: String,
    title: String,
    branch_id: Uuid,
    pushed: Option<PublishedBranch>,
}

struct CiRepairCommit {
    tested: Arc<CargoSnapshot>,
    failure: Arc<CiFailure>,
    hash: String,
}

#[derive(Default)]
struct ApprovedEdits {
    files: BTreeMap<String, GitChange>,
    stopped: Option<&'static str>,
}

impl ApprovedEdits {
    fn record(&mut self, batch: &EditBatch) {
        if self.stopped.is_some() {
            return;
        }
        for edit in &batch.files {
            let key = edit.path.to_ascii_lowercase();
            let before = if let Some(previous) = self.files.remove(&key) {
                if edit.before.as_deref() != Some(previous.after.as_str()) {
                    self.stopped = Some(
                        "Previously approved edits overlap with outside changes in this session.",
                    );
                    self.files.clear();
                    return;
                }
                previous.before
            } else {
                edit.before.clone()
            };
            if before.as_deref() != Some(edit.after.as_str()) {
                self.files.insert(
                    key,
                    GitChange {
                        path: edit.path.clone(),
                        before,
                        after: edit.after.clone(),
                    },
                );
            }
        }
        if self.files.len() > 96 {
            self.stopped = Some("The approved edits exceed the supported Cargo snapshot size.");
            self.files.clear();
        }
    }
}

#[derive(Clone, Copy)]
enum ConsentSurface {
    Window,
    Terminal,
    Unavailable,
}

impl Permissions {
    pub(crate) fn start(dir: &Path, headless: bool) -> Result<Self> {
        let surface = if !headless {
            ConsentSurface::Window
        } else if io::stderr().is_terminal() {
            ConsentSurface::Terminal
        } else {
            ConsentSurface::Unavailable
        };
        Self::open(dir, surface)
    }

    fn open(dir: &Path, surface: ConsentSurface) -> Result<Self> {
        let mut state = State {
            registry: Registry::load(dir),
            selected: None,
            selection: 0,
            catalog: None,
            search_results: None,
            approved_edits: ApprovedEdits::default(),
            last_edit: None,
            last_cargo_pass: None,
            publication: None,
            ci_repair: None,
            pending: None,
            used_codes: HashSet::new(),
            surface,
        };
        let view = Arc::new(RwLock::new(state.view("Project access is locked.".into())));
        let (requests, incoming) = mpsc::sync_channel::<Message>(8);
        let display = view.clone();
        std::thread::Builder::new()
            .name("project-permissions".into())
            .spawn(move || {
                // Keeping authorization and execution on this worker orders confirmations,
                // lock and revoke without doing filesystem or desktop work on the audio loop.
                loop {
                    match incoming.recv_timeout(Duration::from_millis(150)) {
                        Ok((request, reply)) => {
                            state.expire();
                            let result = state.handle(request);
                            let (status, speech) = match result {
                                Ok(outcome) => outcome,
                                Err(error) => {
                                    let explanation = error.to_string();
                                    (explanation.clone(), explanation)
                                }
                            };
                            publish(&display, &state, status);
                            if let Some(reply) = reply {
                                let _ = reply.send(speech);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) if state.expire() => {
                            publish(&display, &state, "The approval request expired.".into());
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .context("start project permissions worker")?;
        Ok(Self { requests, view })
    }

    pub(crate) fn menu(&self) -> PermissionsMenu {
        let view = self.view.clone();
        let requests = self.requests.clone();
        PermissionsMenu {
            view: Arc::new(move || view.read().expect("permissions view").clone()),
            submit: Arc::new(move |action| {
                requests
                    .try_send((Request::Panel(action), None))
                    .map_err(|_| anyhow!("Permissions are busy. Try again."))
            }),
        }
    }

    pub(crate) fn voice(
        &self,
        command: Command,
        report: Option<String>,
    ) -> Result<oneshot::Receiver<String>> {
        self.request(Request::Voice(command, report))
    }

    pub(crate) fn desktop(
        &self,
        action: DesktopAction,
        instruction: String,
    ) -> Result<oneshot::Receiver<String>> {
        self.request(Request::Desktop(action, instruction))
    }

    pub(crate) async fn capture_edit(&self, targets: Vec<EditTarget>) -> Result<EditSource> {
        let (reply, received) = oneshot::channel();
        self.send(Request::CaptureEdit(targets, reply), None)?;
        received.await.context("Project permissions closed.")?
    }

    pub(crate) async fn capture_repair(
        &self,
        failure: CargoSnapshot,
        paths: Vec<PathBuf>,
    ) -> Result<EditSource> {
        let (reply, received) = oneshot::channel();
        self.send(Request::CaptureRepair(failure, paths, reply), None)?;
        received.await.context("Project permissions closed.")?
    }

    pub(crate) async fn review_edit(
        &self,
        source: EditSource,
        proposal: EditBatch,
    ) -> Result<ReviewedAction> {
        let (complete, outcome) = oneshot::channel();
        self.send(Request::ReviewEdit(source, proposal, complete), None)?;
        review_result(outcome).await
    }

    pub(crate) async fn review_tests(&self, suite: TestSuite) -> Result<ReviewedAction> {
        let (complete, outcome) = oneshot::channel();
        self.send(Request::ReviewTests(suite, None, complete), None)?;
        review_result(outcome).await
    }

    pub(crate) async fn review_cargo_rerun(
        &self,
        snapshot: CargoSnapshot,
    ) -> Result<ReviewedAction> {
        let (complete, outcome) = oneshot::channel();
        self.send(
            Request::ReviewTests(TestSuite::Cargo, Some(snapshot), complete),
            None,
        )?;
        review_result(outcome).await
    }

    pub(crate) async fn review_commit(
        &self,
        tested: CargoSnapshot,
        message: &'static str,
    ) -> Result<Option<CommitReview>> {
        self.review_tested_commit(tested, message, None).await
    }

    pub(crate) async fn review_ci_commit(
        &self,
        tested: CargoSnapshot,
        failure: Arc<CiFailure>,
    ) -> Result<Option<CommitReview>> {
        self.review_tested_commit(tested, "Fix failed GitHub Actions check", Some(failure))
            .await
    }

    async fn review_tested_commit(
        &self,
        tested: CargoSnapshot,
        message: &'static str,
        ci: Option<Arc<CiFailure>>,
    ) -> Result<Option<CommitReview>> {
        let (reply, ready) = oneshot::channel();
        self.send(Request::ReviewCommit(tested, message, ci, reply), None)?;
        ready.await.context("Project permissions closed.")?
    }

    pub(crate) async fn capture_ci_failure(&self, number: u64) -> Result<CiRepairSource> {
        let (reply, ready) = oneshot::channel();
        self.send(Request::CaptureCiFailure(number, reply), None)?;
        ready.await.context("Project permissions closed.")?
    }

    pub(crate) async fn review_ci_update(&self, number: u64) -> Result<CiUpdateReview> {
        let (reply, ready) = oneshot::channel();
        self.send(Request::ReviewCiUpdate(number, reply), None)?;
        ready.await.context("Project permissions closed.")?
    }

    pub(crate) async fn review_publication(&self) -> Result<Option<PublicationReview>> {
        let (reply, ready) = oneshot::channel();
        self.send(Request::ReviewPublication(reply), None)?;
        ready.await.context("Project permissions closed.")?
    }

    pub(crate) async fn review_pull_request(
        &self,
        kind: LifecycleKind,
        number: u64,
    ) -> Result<LifecycleReview> {
        let (reply, ready) = oneshot::channel();
        self.send(Request::ReviewLifecycle(kind, number, reply), None)?;
        ready.await.context("Project permissions closed.")?
    }

    pub(crate) async fn review_agents(&self, plan: AgentPlan) -> Result<Vec<Profile>> {
        let (reply, outcome) = oneshot::channel();
        self.send(Request::ReviewAgents(Box::new(plan), reply), None)?;
        outcome.await.context("The agent roster approval ended.")?
    }

    fn request(&self, request: Request) -> Result<oneshot::Receiver<String>> {
        let (reply, response) = oneshot::channel();
        self.send(request, Some(reply))?;
        Ok(response)
    }

    fn send(&self, request: Request, reply: Option<oneshot::Sender<String>>) -> Result<()> {
        self.requests
            .try_send((request, reply))
            .map_err(|_| anyhow!("Permissions are busy. Try again."))
    }
}

async fn review_result(
    outcome: oneshot::Receiver<Result<ReviewedAction>>,
) -> Result<ReviewedAction> {
    outcome
        .await
        .context("The project approval was denied, canceled, or expired.")?
}

fn publish(display: &RwLock<PermissionsView>, state: &State, status: String) {
    *display.write().expect("permissions view") = state.view(status);
}

impl State {
    fn registry(&self) -> Result<&Registry> {
        self.registry
            .as_ref()
            .map_err(|error| anyhow!("Project folder storage is unavailable. {error:#}"))
    }

    fn view(&self, status: String) -> PermissionsView {
        let (selected, folders, status) = match self.registry().and_then(Registry::entries) {
            Ok(entries) => (self.selected.clone(), entries, status),
            Err(error) => (None, Vec::new(), error.to_string()),
        };
        PermissionsView {
            selected,
            folders: folders
                .into_iter()
                .map(|folder| (folder.name, folder.path.display().to_string()))
                .collect(),
            pending: self.pending.as_ref().map(|pending| ApprovalView {
                id: pending.id,
                instruction: pending.instruction.clone(),
                code: pending.code.clone(),
                voice_only: pending.action.voice_only(),
            }),
            search_results: self.search_results.clone(),
            status,
        }
    }

    fn handle(&mut self, request: Request) -> Result<(String, String)> {
        self.search_results = None;
        let text = match request {
            Request::CaptureEdit(targets, reply) => {
                let incoming = self.capture_edit(targets);
                let status = match &incoming {
                    Ok(_) => "Preparing a swarm edit.".into(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = reply.send(incoming);
                return Ok((status, String::new()));
            }
            Request::CaptureRepair(failure, paths, reply) => {
                let incoming = self.capture_repair(failure, paths);
                let status = match &incoming {
                    Ok(_) => "Preparing a repair from the failed Cargo test.".into(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = reply.send(incoming);
                return Ok((status, String::new()));
            }
            Request::ReviewCommit(tested, message, ci, reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                let review = self.stage_commit(tested, message, ci);
                let status = match &review {
                    Ok(Some(_)) => "Waiting for separate Git commit approval.".into(),
                    Ok(None) => "Cargo tests passed.".into(),
                    Err(error) => format!("Cargo tests passed. Commit unavailable. {error:#}"),
                };
                let _ = reply.send(review);
                return Ok((status, String::new()));
            }
            Request::CaptureCiFailure(number, reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                let result = self.capture_ci_repair(number);
                let status = match &result {
                    Ok(_) => "Preparing a repair from the failed GitHub Actions job.".into(),
                    Err(error) => format!("CI repair unavailable. {error:#}"),
                };
                let _ = reply.send(result);
                return Ok((status, String::new()));
            }
            Request::ReviewCiUpdate(number, reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                let result = self.stage_ci_update(number);
                let status = match &result {
                    Ok(_) => "Waiting for separate CI restart approval.".into(),
                    Err(error) => format!("The branch update is unavailable. {error:#}"),
                };
                let _ = reply.send(result);
                return Ok((status, String::new()));
            }
            Request::ReviewPublication(reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                let review = self.stage_publication();
                let status = match &review {
                    Ok(Some(_)) => "Waiting for separate publication approval.".into(),
                    Ok(None) => "No GitHub publication is available.".into(),
                    Err(error) => format!("Publication unavailable. {error:#}"),
                };
                let _ = reply.send(review);
                return Ok((status, String::new()));
            }
            Request::ReviewLifecycle(kind, number, reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                let review = self.stage_pull_request(kind, number);
                let status = match &review {
                    Ok(_) => "Waiting for separate pull request approval.".into(),
                    Err(error) => format!("Pull request action unavailable. {error:#}"),
                };
                let _ = reply.send(review);
                return Ok((status, String::new()));
            }
            Request::ReviewAgents(plan, reply) => {
                if reply.is_closed() {
                    return Ok(("The swarm project was cancelled.".into(), String::new()));
                }
                if let Err(error) = self.check_slot() {
                    let status = error.to_string();
                    let _ = reply.send(Err(error));
                    return Ok((status, String::new()));
                }
                return self.propose(plan.preview(), Operation::AgentRoster(plan, reply));
            }
            Request::ReviewEdit(source, proposal, done) => {
                let prepared = (|| {
                    self.check_slot()?;
                    self.check_edit_source(&source)?;
                    let repair = source.cargo_basis.is_some();
                    ensure!(repair || source.files.len() == proposal.files.len(),
                        "The edits do not match the captured project files.");
                    let mut seen = HashSet::new();
                    for edit in &proposal.files {
                        let original = source.files.iter().find(|original| original.path == edit.path)
                            .context("The edits do not match the captured project files.")?;
                        ensure!(seen.insert(&edit.path) && original.before == edit.before,
                            "The edits do not match the captured project files.");
                        ensure!(repair || source.scope.folder.read_source(&original.path)? == original.before,
                            "A file changed while the swarm worked. Request a fresh edit.");
                    }
                    let label = if source.ci.is_some() { "Repair GitHub Actions failure in" } else if repair { "Repair Cargo failure in" } else { "Edit" };
                    let conventions = if source.guidance.is_some() { "\nUsed project conventions from AGENTS.md" } else { "" };
                    let failed_run = source.ci.as_ref().map_or_else(String::new, |ci| format!("\n{}", ci.preview()));
                    Ok(format!("{label} {} file(s) in {}{conventions}{failed_run}\n{}", proposal.files.len(),
                        source.scope.folder.path().display(), proposal.diff()?))
                })();
                return match prepared {
                    Ok(instruction) => self.propose(instruction, Operation::Edit(source, proposal, done)),
                    Err(error) => review_error(done, error),
                };
            }
            Request::ReviewTests(suite, rerun, done) => {
                let verb = if rerun.is_some() { "Rerun" } else { "Run" };
                let prepare = (|| {
                    self.check_slot()?;
                    if let Some(snapshot) = rerun {
                        self.check_cargo_snapshot(&snapshot.scope, &snapshot.files)?;
                        return Ok((snapshot.scope, snapshot.files));
                    }
                    let scope = self.scope()?;
                    let files = suite.snapshot(&scope.folder)?;
                    ensure!(!files.is_empty(), "No test sources were found in the project.");
                    Ok((scope, files))
                })();
                return match prepare {
                    Ok((scope, files)) => {
                        let command = suite.command(&files);
                        let instruction = format!("{verb} {} for {}\n\n{}\n\nIsolated, read-only project snapshot with {} files. No network access.",
                            suite.label(), scope.folder.path().display(), command.preview(), files.len());
                        self.propose(instruction, Operation::Test { scope, suite, command, files, done })
                    }
                    Err(error) => review_error(done, error),
                };
            }
            Request::Panel(PermissionAction::Trust { name, path }) => {
                return self.trust(name, Path::new(&path));
            }
            Request::Voice(Command::Trust { name, path }, _) => {
                return self.trust(name, &path);
            }
            Request::Desktop(action, instruction) => {
                if action.requires_internet() {
                    crate::internet::permit()?;
                }
                return self.propose(instruction, Operation::Desktop(action));
            }
            Request::Voice(Command::Read(file), _) => {
                source_components(file_name(&file)?)?;
                let folder = self.project()?;
                let path = folder.path().join(&file);
                return self.propose(format!("Read {}", path.display()), Operation::Read { folder, file });
            }
            Request::Voice(Command::SaveSwarmReport(file), report) => {
                validate_note_name(file_name(&file)?)?;
                let folder = self.project()?;
                let path = folder.path().join(&file);
                let report = report.context("Finish a swarm project before saving its report.")?;
                return self.propose(
                    format!("Create new swarm report {}", path.display()),
                    Operation::Save { folder, file, report },
                );
            }
            Request::Voice(Command::ProjectFiles(page), _) => {
                return self.project_files(page);
            }
            Request::Voice(Command::UndoProjectEdit, _) => return self.stage_undo(),
            Request::Voice(Command::SearchProject(query), _) => {
                let scope = self.scope()?;
                let instruction = format!(
                    "Search source files in {}\nText {}\nRead-only search. Results show filenames and line numbers.",
                    scope.folder.path().display(), query.review()
                );
                return self.propose(instruction, Operation::Search { scope, query });
            }
            Request::Voice(Command::EditProject { .. } | Command::RunProjectTests | Command::RunCargoTests | Command::PublishSwarmChanges | Command::ReadyPullRequest(_) | Command::MergePullRequest(_) | Command::RepairPullRequestCi(_) | Command::RerunPullRequestCi(_), _) => {
                anyhow::bail!("Start project actions through the swarm.");
            }
            Request::Voice(Command::Status, _) => match &self.selected {
                Some(name) => format!("The active project folder is {name}."),
                None => "Project access is locked. Say Trust project, then a name, then at and the full folder path. You can also say Project folders or use the Permissions panel.".into(),
            },
            Request::Voice(Command::Folders, _) => {
                let folders = self.registry()?.entries()?;
                if folders.is_empty() {
                    "There are no trusted project folders.".into()
                } else {
                    let names: Vec<_> = folders.iter().take(8).map(|folder| folder.name.as_str()).collect();
                    format!("Trusted project folders include {}. Open Permissions to see the full list.", names.join(", "))
                }
            }
            Request::Panel(PermissionAction::Select(name)) | Request::Voice(Command::Use(name), _) => {
                let name = project_name(&name);
                self.registry()?.choose(&name)?;
                self.select(Some(name.clone()));
                format!("Using project folder {name}.")
            }
            Request::Panel(PermissionAction::Revoke(name))
            | Request::Voice(Command::Forget(name), _) => {
                let name = project_name(&name);
                ensure!(self.registry()?.revoke(&name)?, "No trusted folder named {name}.");
                if self.selected.as_ref().is_some_and(|selected| selected.eq_ignore_ascii_case(&name)) {
                    self.select(None);
                } else {
                    self.select(self.selected.clone());
                }
                format!("Removed trust for project folder {name}.")
            }
            Request::Panel(PermissionAction::Lock) | Request::Voice(Command::Lock, _) => {
                self.select(None);
                "Project access is locked. Pending approval was cleared.".into()
            }
            Request::Panel(PermissionAction::Approve(id)) => {
                let pending = self.pending.as_ref().filter(|request| request.id == id)
                    .context("That approval request has expired or changed.")?;
                ensure!(!pending.action.voice_only(),
                    "Say Approve request and the four digits to confirm this action.");
                return self.approve();
            }
            Request::Voice(Command::Approve(code), _) => {
                self.check_code(&code)?;
                return self.approve();
            }
            Request::Panel(PermissionAction::Deny(id)) => {
                ensure!(self.pending.as_ref().is_some_and(|request| request.id == id),
                    "That approval request has expired or changed.");
                self.deny()?
            }
            Request::Voice(Command::Deny(code), _) => {
                if let Some(code) = code {
                    self.check_code(&code)?;
                }
                self.deny()?
            }
        };
        Ok((text.clone(), text))
    }

    fn project(&self) -> Result<ProjectFolder> {
        let name = self.selected.as_deref().context(
            "Choose a trusted project folder first. Say Use project followed by its name.",
        )?;
        self.registry()?.choose(name)
    }

    fn select(&mut self, selected: Option<String>) {
        self.selection = self.selection.wrapping_add(1);
        self.pending = None;
        self.selected = selected;
        self.catalog = None;
        self.search_results = None;
        self.approved_edits = ApprovedEdits::default();
        self.last_edit = None;
        self.last_cargo_pass = None;
        self.publication = None;
        self.ci_repair = None;
    }

    fn scope(&self) -> Result<Scope> {
        Ok(Scope {
            folder: self.project()?,
            selection: self.selection,
        })
    }

    fn check_scope(&self, scope: &Scope) -> Result<()> {
        ensure!(
            scope.selection == self.selection && scope.folder.same_folder(&self.project()?)?,
            "The active project folder changed. Request the action again."
        );
        Ok(())
    }

    fn check_cargo_snapshot(&self, scope: &Scope, files: &[(PathBuf, String)]) -> Result<()> {
        self.check_scope(scope)?;
        ensure!(
            scope.folder.snapshot_cargo_tests()? == files,
            "The project changed since the reviewed Cargo snapshot. Request a new Cargo run."
        );
        Ok(())
    }

    fn stage_commit(
        &mut self,
        tested: CargoSnapshot,
        message: &str,
        ci: Option<Arc<CiFailure>>,
    ) -> Result<Option<CommitReview>> {
        self.check_scope(&tested.scope)?;
        let tested = Arc::new(tested);
        self.last_cargo_pass = Some(tested.clone());
        match std::fs::symlink_metadata(tested.scope.folder.path().join(".git")) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("Check the trusted folder's Git metadata."),
        }
        if let Some(reason) = self.approved_edits.stopped {
            anyhow::bail!("{reason}");
        }
        if self.approved_edits.files.is_empty() {
            return Ok(None);
        }
        self.check_slot()?;
        self.check_cargo_snapshot(&tested.scope, &tested.files)?;
        if let Some(failure) = &ci {
            let tip = project_git::pull_checkout_tip(tested.scope.folder.path())?
                .context("The CI repair needs its original GitHub checkout.")?;
            ensure!(
                tip.repository_slug()
                    .eq_ignore_ascii_case(failure.repository_slug())
                    && tip.head() == failure.head(),
                "The local Git checkout changed since the CI repair was reviewed."
            );
        }
        let mut changes = self
            .approved_edits
            .files
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for change in &mut changes {
            let mut matching_paths = tested.files.iter().filter_map(|(path, _)| {
                let relative = path.to_str()?.replace('\\', "/");
                relative
                    .eq_ignore_ascii_case(&change.path)
                    .then_some(relative)
            });
            if let Some(path) = matching_paths.next() {
                ensure!(
                    matching_paths.next().is_none(),
                    "The tested path is ambiguous: {}",
                    change.path
                );
                change.path = path;
            }
        }
        let proposal =
            project_git::prepare(tested.scope.folder.path(), changes, message, &tested.files)?;
        let review = format!("Git commit after Cargo passed\n{}", proposal.review());
        let (done, receipt) = oneshot::channel();
        self.propose(
            review,
            Operation::Commit {
                tested,
                proposal: Box::new(proposal),
                ci,
                done,
            },
        )?;
        Ok(Some(receipt))
    }

    fn stage_publication(&mut self) -> Result<Option<PublicationReview>> {
        let Some(publication) = &self.publication else {
            return Ok(None);
        };
        self.check_scope(&publication.tested.scope)?;
        self.check_slot()?;
        let (done, result) = oneshot::channel();
        let (kind, instruction, operation) = if let Some(branch) = &publication.pushed {
            let body = format!(
                "Verified with `cargo test --offline --locked`.\n\nReviewed commit: `{}`.",
                publication.hash
            );
            let proposal = project_pull_request::prepare(branch, publication.title.clone(), body)?;
            (
                PublicationKind::Draft,
                proposal.preview(),
                Operation::Draft(Box::new(proposal), done),
            )
        } else {
            let Some(proposal) = project_git::prepare_push(
                publication.tested.scope.folder.path(),
                &publication.hash,
                &publication.branch_id.to_string(),
            )?
            else {
                return Ok(None);
            };
            (
                PublicationKind::Push,
                proposal.review().to_owned(),
                Operation::Push(Box::new(proposal), done),
            )
        };
        self.propose(instruction, operation)?;
        Ok(Some(PublicationReview { kind, result }))
    }

    fn publication(&self, done: &PublicationCompletion) -> Result<&Publication> {
        ensure!(!done.is_closed(), "The swarm project was cancelled.");
        let publication = self
            .publication
            .as_ref()
            .context("The publication session ended.")?;
        self.check_scope(&publication.tested.scope)?;
        Ok(publication)
    }

    fn stage_pull_request(&mut self, kind: LifecycleKind, number: u64) -> Result<LifecycleReview> {
        self.check_slot()?;
        let tested = self
            .last_cargo_pass
            .clone()
            .context("Run and approve Cargo tests for the pull request checkout first.")?;
        self.check_scope(&tested.scope)?;
        let root = tested.scope.folder.path();
        let tip = project_git::pull_checkout_tip(root)?
            .context("The pull request checkout needs a GitHub HTTPS origin.")?;
        let base =
            project_pull_request::inspect_pull_base(tip.repository_slug(), number, tip.head())?;
        let checkout = project_git::verified_pull_checkout_from_base(root, &tested.files, &base)?
            .context("The pull request checkout needs a GitHub HTTPS origin.")?;
        ensure!(
            checkout.head() == tip.head() && checkout.repository_slug() == tip.repository_slug(),
            "The trusted checkout changed while the GitHub base was checked."
        );
        let proposal = project_pull_request::prepare_lifecycle(
            checkout.repository_slug(),
            number,
            checkout.head(),
            checkout.base(),
            kind,
            checkout.commit_count() > 1,
        )?;
        let instruction = proposal.preview();
        let (done, receipt) = oneshot::channel();
        self.propose(
            instruction,
            Operation::PullRequest {
                review: Box::new(PullRequestReview {
                    tested,
                    checkout,
                    proposal,
                }),
                done,
            },
        )?;
        Ok(receipt)
    }

    fn capture_ci_repair(&self, number: u64) -> Result<CiRepairSource> {
        self.check_slot()?;
        ensure!(
            self.approved_edits.files.is_empty() && self.approved_edits.stopped.is_none(),
            "Finish the existing swarm edits before starting a CI repair."
        );
        let scope = self.scope()?;
        let files = scope.folder.snapshot_cargo_tests()?;
        let root = scope.folder.path();
        let tip = project_git::pull_checkout_tip(root)?
            .context("The CI repair needs a GitHub HTTPS origin.")?;
        let failure = Arc::new(project_pull_request::actions::inspect_ci_failure(
            tip.repository_slug(),
            number,
            tip.head(),
        )?);
        let checkout = project_git::verified_pull_checkout_from_base(root, &files, failure.base())?
            .context("The CI repair needs its original GitHub checkout.")?;
        ensure!(
            checkout.head() == failure.head()
                && checkout
                    .repository_slug()
                    .eq_ignore_ascii_case(failure.repository_slug()),
            "The trusted checkout changed while the failed CI job was checked."
        );
        let repair = cargo_repair::prepare(&files, failure.diagnostics())?;
        let mut source = self.capture_repair(CargoSnapshot { scope, files }, repair.paths)?;
        source.ci = Some(failure.clone());
        Ok(CiRepairSource {
            source,
            diagnostics: repair.diagnostics,
            failure,
        })
    }

    fn stage_ci_update(&mut self, number: u64) -> Result<CiUpdateReview> {
        self.check_slot()?;
        let repair = self
            .ci_repair
            .as_ref()
            .context("Approve and commit a tested CI repair before rerunning GitHub checks.")?;
        let failure = &repair.failure;
        ensure!(
            number == failure.pull_number(),
            "The approved repair belongs to a different pull request."
        );
        self.check_cargo_snapshot(&repair.tested.scope, &repair.tested.files)?;
        failure.verify_for_update()?;
        let target = FeatureUpdateTarget {
            repository_slug: failure.repository_slug().into(),
            repository_id: failure.repository_id(),
            visibility: failure.visibility().into(),
            account: failure.account().into(),
            branch: failure.head_branch().into(),
            previous: failure.head().into(),
            base_branch: failure.base_branch().into(),
            base_commit: failure.base().into(),
        };
        let proposal = project_git::prepare_feature_update(
            repair.tested.scope.folder.path(),
            &repair.hash,
            target,
        )?;
        let instruction = format!("Push the tested repair and start fresh GitHub Actions CI for pull request #{number}\n{}\n\n{}", proposal.review(), failure.preview());
        let (done, receipt) = oneshot::channel();
        self.propose(
            instruction,
            Operation::CiUpdate {
                proposal: Box::new(proposal),
                done,
            },
        )?;
        Ok(receipt)
    }

    fn check_edit_source(&self, source: &EditSource) -> Result<()> {
        if let Some(files) = &source.cargo_basis {
            self.check_cargo_snapshot(&source.scope, files)?;
        } else {
            self.check_scope(&source.scope)?;
        }
        ensure!(
            project_guidance(&source.scope.folder)? == source.guidance,
            "The project guidance changed. Request a fresh edit."
        );
        if let Some(failure) = &source.ci {
            let tip = project_git::pull_checkout_tip(source.scope.folder.path())?
                .context("The CI repair checkout needs its GitHub origin.")?;
            ensure!(
                tip.head() == failure.head()
                    && tip
                        .repository_slug()
                        .eq_ignore_ascii_case(failure.repository_slug()),
                "The local branch or origin changed after reading the failed Actions job."
            );
            failure.verify_for_update()?;
        }
        Ok(())
    }

    fn stage_undo(&mut self) -> Result<(String, String)> {
        self.check_slot()?;
        let scope = self.scope()?;
        let last = self
            .last_edit
            .as_ref()
            .context("There is no uncommitted edit batch to undo in this session.")?;
        let files =
            last.files
                .iter()
                .map(|file| {
                    let restored = file.before.as_ref().context(
                        "The latest batch created a file. Its undo needs a manual review.",
                    )?;
                    ensure!(
                scope.folder.read_source(&file.path)?.as_deref() == Some(file.after.as_str()),
                "{} changed after the swarm edit. Review its current contents before restoring it.",
                file.path
            );
                    Ok(EditProposal {
                        path: file.path.clone(),
                        before: Some(file.after.clone()),
                        after: restored.clone(),
                        diff: display_diff(&file.path, Some(&file.after), restored)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
        let undo = EditBatch { files };
        self.propose(
            format!(
                "Undo last project edit in {}\n{}",
                scope.folder.path().display(),
                undo.diff()?
            ),
            Operation::Undo(scope, undo),
        )
    }

    fn capture_repair(&self, failed: CargoSnapshot, paths: Vec<PathBuf>) -> Result<EditSource> {
        self.check_cargo_snapshot(&failed.scope, &failed.files)?;
        ensure!(
            (1..=MAX_EDIT_TARGETS).contains(&paths.len()),
            "No reviewable Cargo repair target was identified."
        );
        let mut unique = HashSet::new();
        let files = paths
            .into_iter()
            .map(|path| {
                ensure!(
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs")),
                    "Cargo repairs require existing Rust source files."
                );
                ensure!(
                    unique.insert(path.clone()),
                    "A Cargo repair target was repeated."
                );
                let (_, text) = failed
                    .files
                    .iter()
                    .find(|(name, _)| name == &path)
                    .context("The repair target was outside the failed Cargo snapshot.")?;
                Ok(EditInput {
                    path: file_name(&path)?.replace('\\', "/"),
                    before: Some(text.clone()),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(EditSource {
            guidance: project_guidance(&failed.scope.folder)?,
            scope: failed.scope,
            files,
            cargo_basis: Some(failed.files),
            ci: None,
        })
    }

    fn project_files(&mut self, page: usize) -> Result<(String, String)> {
        let folder = self.project()?;
        if page == 1 || self.catalog.is_none() {
            self.catalog = Some(folder.source_catalog()?);
        }
        let files = self.catalog.as_ref().expect("loaded project files");
        if files.is_empty() {
            return Ok((
                "No project source files found.".into(),
                "No project source files found.".into(),
            ));
        }
        let first = page
            .checked_sub(1)
            .and_then(|p| p.checked_mul(PROJECT_FILE_PAGE_SIZE))
            .filter(|&first| first < files.len())
            .context("That page has no project files.")?;
        let entries = files
            .iter()
            .enumerate()
            .skip(first)
            .take(PROJECT_FILE_PAGE_SIZE)
            .collect::<Vec<_>>();
        let screen = entries
            .iter()
            .map(|(index, path)| format!("{}. {path}", index + 1))
            .collect::<Vec<_>>()
            .join("   ");
        let mut speech = entries
            .iter()
            .map(|(index, path)| format!("File {} is {}.", index + 1, speak_project_path(path)))
            .collect::<Vec<_>>()
            .join(" ");
        if first + PROJECT_FILE_PAGE_SIZE < files.len() {
            speech.push_str(&format!(" Say Project files page {} for more.", page + 1));
        } else {
            speech.push_str(" Say Change files followed by their numbers and your goal.");
        }
        Ok((screen, speech))
    }

    fn capture_edit(&self, targets: Vec<EditTarget>) -> Result<EditSource> {
        ensure!(
            (1..=MAX_EDIT_TARGETS).contains(&targets.len()),
            "Choose between one and {MAX_EDIT_TARGETS} project files."
        );
        let scope = self.scope()?;
        let mut names = HashSet::new();
        let files = targets
            .into_iter()
            .map(|target| {
                let path = match target {
                    EditTarget::Path(path) => path,
                    EditTarget::Catalog(index) => self
                        .catalog
                        .as_ref()
                        .context(
                            "Say Project files first so you can hear and choose the file numbers.",
                        )?
                        .get(
                            index
                                .checked_sub(1)
                                .context("Project file numbers start at one.")?,
                        )
                        .with_context(|| format!("Project file {index} is not in the catalog."))?
                        .clone(),
                }
                .replace('\\', "/");
                ensure!(
                    names.insert(path.to_ascii_lowercase()),
                    "Choose each project file once."
                );
                let before = scope.folder.read_source(&path)?;
                Ok(EditInput { path, before })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(EditSource {
            guidance: project_guidance(&scope.folder)?,
            scope,
            files,
            cargo_basis: None,
            ci: None,
        })
    }

    fn trust(&mut self, name: String, path: &Path) -> Result<(String, String)> {
        self.registry()?;
        let name = project_name(&name);
        let folder = ProjectFolder::select(path)?;
        let instruction = format!("Trust {} as project {name}", folder.path().display());
        self.propose(instruction, Operation::Trust { name, folder })
    }

    fn propose(&mut self, instruction: String, action: Operation) -> Result<(String, String)> {
        self.check_slot()?;
        let code_number = loop {
            let candidate = 1000 + (Uuid::new_v4().as_u128() % 9000) as u16;
            if self.used_codes.insert(candidate) {
                break candidate;
            }
        };
        let code = code_number.to_string();
        if matches!(self.surface, ConsentSurface::Terminal) {
            eprintln!(
                "\nApproval needed: {instruction}\nSay Approve request {code}, or Deny request."
            );
        }
        let window =
            if action.voice_only() || matches!(action, Operation::Edit(..) | Operation::Undo(..)) {
                DIFF_REVIEW_WINDOW
            } else {
                APPROVAL_WINDOW
            };
        self.pending = Some(Pending {
            id: self.used_codes.len() as u64,
            code,
            instruction,
            action,
            expires: Instant::now() + window,
            wrong_codes: 0,
        });
        let surface = match self.surface {
            ConsentSurface::Window => "the Permissions panel",
            _ => "your terminal",
        };
        Ok(("Waiting for one-time approval.".into(), format!(
            "Approval needed. Review the action in {surface}. Say Approve request and the four digits, or Deny request."
        )))
    }

    fn check_slot(&self) -> Result<()> {
        ensure!(
            self.pending.is_none(),
            "An approval is already pending. Approve or deny it first."
        );
        ensure!(!matches!(self.surface, ConsentSurface::Unavailable),
            "This action needs an approval code. Open the assistant window or use an interactive terminal.");
        ensure!(
            self.used_codes.len() < 9000,
            "Approval codes are exhausted for this session. Restart the assistant."
        );
        Ok(())
    }

    fn expire(&mut self) -> bool {
        let expired = self.pending.as_ref().is_some_and(|request| {
            Instant::now() >= request.expires
                || match &request.action {
                    Operation::Edit(_, _, done) | Operation::Test { done, .. } => done.is_closed(),
                    Operation::Commit { done, .. } => done.is_closed(),
                    Operation::PullRequest { done, .. } => done.is_closed(),
                    Operation::CiUpdate { done, .. } => done.is_closed(),
                    Operation::AgentRoster(_, done) => done.is_closed(),
                    Operation::Push(_, done) | Operation::Draft(_, done) => done.is_closed(),
                    _ => false,
                }
        });
        if expired {
            self.pending = None;
            return true;
        }
        false
    }

    fn check_code(&mut self, code: &str) -> Result<()> {
        let request = self
            .pending
            .as_mut()
            .context("There is no pending approval.")?;
        if code == request.code {
            return Ok(());
        }
        request.wrong_codes += 1;
        if request.wrong_codes >= INVALID_ATTEMPTS {
            self.pending = None;
            anyhow::bail!("Too many incorrect codes. The request was canceled.");
        }
        anyhow::bail!("That code does not match the pending request.");
    }

    fn deny(&mut self) -> Result<String> {
        self.pending
            .take()
            .context("There is no pending approval.")?;
        Ok("Request denied.".into())
    }

    fn approve(&mut self) -> Result<(String, String)> {
        let Pending { action, .. } = self
            .pending
            .take()
            .context("There is no pending approval.")?;
        let text =
            match action {
                Operation::Trust { name, folder } => {
                    self.registry()?.trust(&name, &folder)?;
                    self.select(Some(name.clone()));
                    format!("Trusted and selected project folder {name}.")
                }
                Operation::Read { folder, file } => {
                    ensure!(
                        folder.same_folder(&self.project()?)?,
                        "The trusted folder changed. Request access again."
                    );
                    let contents = folder
                        .read_source(file_name(&file)?)?
                        .context("That project file no longer exists.")?;
                    let excerpt: String = contents.trim().chars().take(400).collect();
                    let speech = if excerpt.is_empty() {
                        "The file is empty.".into()
                    } else {
                        format!("Here is the beginning of the file. {excerpt}")
                    };
                    return Ok((format!("Read {}.", file.display()), speech));
                }
                Operation::Search { scope, query } => {
                    self.check_scope(&scope)?;
                    let found = scope.folder.search_source(&query)?;
                    let mut screen = Vec::new();
                    let mut speech = Vec::new();
                    for result in found.matches {
                        screen.push(format!("{}:{}", result.path, result.line));
                        speech.push(format!(
                            "{}, line {}.",
                            speak_project_path(&result.path),
                            result.line
                        ));
                    }
                    if screen.is_empty() {
                        screen.push("No matching source lines found.".into());
                        speech.push(screen[0].clone());
                    }
                    if found.truncated {
                        screen.push("Search limit reached.".into());
                        speech.push("Search reached its limit. Try a more specific phrase.".into());
                    }
                    self.search_results = Some(screen.join("\n"));
                    return Ok(("Source search complete.".into(), speech.join(" ")));
                }
                Operation::Save {
                    folder,
                    file,
                    report,
                } => {
                    ensure!(
                        folder.same_folder(&self.project()?)?,
                        "The trusted folder changed. Request access again."
                    );
                    folder.create_note(file_name(&file)?, &report)?;
                    format!("Saved the swarm report as {}.", file.display())
                }
                Operation::Desktop(action) => {
                    let receipt = action.run(Access::Live)?;
                    receipt["summary"]
                        .as_str()
                        .context("Missing desktop action result.")?
                        .into()
                }
                Operation::AgentRoster(plan, done) => {
                    ensure!(!done.is_closed(), "The swarm project was cancelled.");
                    let result = plan.approve();
                    let text = match &result {
                        Ok(_) => "Approved the project manager's agent roster.".into(),
                        Err(error) => format!("The agent roster could not be applied. {error:#}"),
                    };
                    let _ = done.send(result);
                    text
                }
                Operation::Edit(mut source, proposal, done) => {
                    let applied =
                        (|| {
                            ensure!(!done.is_closed(), "The swarm project was cancelled.");
                            self.check_edit_source(&source)?;
                            let diff = proposal.diff()?;
                            let mut cargo = source.cargo_basis.take();
                            if let Some(snapshot) = &mut cargo {
                                for edit in &proposal.files {
                                    let (_, contents) = snapshot.iter_mut()
                                .find(|(name, _)| name == Path::new(&edit.path))
                                .context("The repair edit was outside the failed Cargo snapshot.")?;
                                    contents.clone_from(&edit.after);
                                }
                            }
                            apply_batch(&source.scope.folder, &proposal)?;
                            Ok((diff, cargo))
                        })();
                    let (diff, cargo) = match applied {
                        Ok(result) => result,
                        Err(error) => return review_error(done, error),
                    };
                    self.approved_edits.record(&proposal);
                    let summary = if proposal.files.len() == 1 {
                        "The approved edit was applied.".into()
                    } else {
                        format!(
                            "The approved edits to {} files were applied.",
                            proposal.files.len()
                        )
                    };
                    self.last_edit = Some(proposal);
                    let cargo = cargo.map(|files| CargoSnapshot {
                        scope: source.scope,
                        files,
                    });
                    let _ = done.send(Ok(ReviewedAction {
                        report: ProjectResult {
                            summary: summary.clone(),
                            output: diff,
                            succeeded: true,
                        },
                        cargo,
                    }));
                    summary
                }
                Operation::Undo(scope, undo) => {
                    self.check_scope(&scope)?;
                    apply_batch(&scope.folder, &undo)?;
                    self.approved_edits.record(&undo);
                    self.last_edit = None;
                    "Restored the previous contents of the reviewed files.".into()
                }
                Operation::Test {
                    scope,
                    suite,
                    command,
                    files,
                    done,
                } => {
                    let checks = (|| {
                        ensure!(!done.is_closed(), "The swarm project was cancelled.");
                        self.check_scope(&scope)?;
                        ensure!(
                            suite.snapshot(&scope.folder)? == files,
                            "The test files changed after review. Request a new test run."
                        );
                        Ok(())
                    })();
                    if let Err(error) = checks {
                        return review_error(done, error);
                    }
                    if matches!(suite, TestSuite::Cargo) {
                        self.last_cargo_pass = None;
                    }
                    std::thread::Builder::new()
                        .name("isolated-project-tests".into())
                        .spawn(move || {
                            if done.is_closed() {
                                return;
                            }
                            let result = command.run(&files).map(|test| {
                                let cargo = if matches!(suite, TestSuite::Cargo) {
                                    Some(CargoSnapshot { scope, files })
                                } else {
                                    None
                                };
                                ReviewedAction {
                                    report: ProjectResult {
                                        summary: if test.passed {
                                            "The isolated project tests passed."
                                        } else {
                                            "The isolated project tests failed."
                                        }
                                        .into(),
                                        output: test.output,
                                        succeeded: test.passed,
                                    },
                                    cargo,
                                }
                            });
                            let _ = done.send(result);
                        })
                        .context("Start the isolated test runner.")?;
                    "Approved. The project tests are running in isolation.".into()
                }
                Operation::Commit {
                    tested,
                    proposal,
                    ci,
                    done,
                } => {
                    let title = proposal.message().to_owned();
                    let result = (|| {
                        ensure!(!done.is_closed(), "The swarm project was cancelled.");
                        self.check_cargo_snapshot(&tested.scope, &tested.files)?;
                        project_git::commit(*proposal)
                    })();
                    let text = match &result {
                        Ok(hash) => {
                            self.approved_edits = ApprovedEdits::default();
                            self.last_edit = None;
                            if let Some(failure) = ci {
                                self.publication = None;
                                self.ci_repair = Some(CiRepairCommit {
                                    tested,
                                    failure,
                                    hash: hash.clone(),
                                });
                            } else {
                                self.ci_repair = None;
                                self.publication = Some(Publication {
                                    tested,
                                    hash: hash.clone(),
                                    title,
                                    branch_id: Uuid::new_v4(),
                                    pushed: None,
                                });
                            }
                            "Committed the Cargo-tested swarm changes.".into()
                        }
                        Err(error) => format!("The commit could not be completed. {error:#}"),
                    };
                    let _ = done.send(result);
                    text
                }
                Operation::Push(proposal, done) => {
                    let result = self.publication(&done).and_then(|publication| {
                        ensure!(
                            publication.pushed.is_none(),
                            "The feature branch was already pushed."
                        );
                        project_git::push(*proposal)
                    });
                    let result = result.map(|branch| {
                        let receipt = PublicationReceipt::Pushed {
                            branch: branch.branch().to_owned(),
                            destination: branch.repository().url().to_string(),
                        };
                        self.publication
                            .as_mut()
                            .expect("active publication")
                            .pushed = Some(branch);
                        receipt
                    });
                    publication_feedback(done, result, "Pushed the approved feature branch.")
                }
                Operation::Draft(proposal, done) => {
                    let result = self.publication(&done).and_then(|publication| {
                        let branch = publication
                            .pushed
                            .as_ref()
                            .context("Approve the feature branch push first.")?;
                        project_git::verify_destination(branch)?;
                        proposal
                            .create()
                            .map(|url| PublicationReceipt::Draft { url })
                    });
                    if result.is_ok() {
                        self.publication = None;
                    }
                    publication_feedback(done, result, "Opened the approved draft pull request.")
                }
                Operation::PullRequest { review, done } => {
                    let PullRequestReview {
                        tested,
                        checkout,
                        proposal,
                    } = *review;
                    let recheck = || {
                        ensure!(!done.is_closed(), "The swarm project was cancelled.");
                        self.check_scope(&tested.scope)?;
                        checkout.revalidate()
                    };
                    let result = if done.is_closed() {
                        Err(anyhow!("The swarm project was cancelled."))
                    } else {
                        proposal.confirm(recheck)
                    };
                    let text = match &result {
                        Ok(LifecycleReceipt::Ready { .. }) => {
                            "Marked the pull request ready for review.".into()
                        }
                        Ok(LifecycleReceipt::Merged { .. }) => {
                            "Merged the approved pull request.".into()
                        }
                        Err(error) => format!("Pull request action stopped. {error:#}"),
                    };
                    let _ = done.send(result);
                    text
                }
                Operation::CiUpdate { proposal, done } => {
                    let result = (|| {
                        ensure!(!done.is_closed(), "The swarm project was cancelled.");
                        let repair = self
                            .ci_repair
                            .as_ref()
                            .context("The approved CI repair session ended.")?;
                        let head = project_git::update_feature(*proposal, || {
                            ensure!(!done.is_closed(), "The swarm project was cancelled.");
                            repair.failure.verify_for_update()?;
                            self.check_cargo_snapshot(&repair.tested.scope, &repair.tested.files)
                        })?;
                        Ok(CiUpdateReceipt {
                            failure: repair.failure.clone(),
                            head,
                        })
                    })();
                    let text = match &result {
                        Ok(_) => {
                            self.ci_repair = None;
                            "Pushed the approved CI repair. I’m watching the new checks.".into()
                        }
                        Err(error) => format!("The CI branch update stopped. {error:#}"),
                    };
                    let _ = done.send(result);
                    text
                }
            };
        Ok((text.clone(), text))
    }
}

fn publication_feedback(
    done: PublicationCompletion,
    result: Result<PublicationReceipt>,
    success: &str,
) -> String {
    let speech = match &result {
        Ok(_) => success.into(),
        Err(error) => format!("Publication stopped. {error:#}"),
    };
    let _ = done.send(result);
    speech
}

fn apply_batch(folder: &ProjectFolder, proposal: &EditBatch) -> Result<()> {
    let edits = proposal
        .files
        .iter()
        .map(|file| ProjectEdit {
            relative: &file.path,
            before: file.before.as_deref(),
            after: &file.after,
        })
        .collect::<Vec<_>>();
    folder.apply_edits(&edits)
}

fn speak_project_path(path: &str) -> String {
    path.replace('/', " slash ")
        .replace('.', " dot ")
        .replace('_', " underscore ")
}

fn project_guidance(folder: &ProjectFolder) -> Result<Option<String>> {
    const MAX_GUIDANCE_BYTES: usize = 4 * 1024;
    let Some(mut contents) = folder
        .read_source("AGENTS.md")
        .context("Read project guidance from AGENTS.md.")?
    else {
        return Ok(None);
    };
    contents.truncate(contents.floor_char_boundary(MAX_GUIDANCE_BYTES));
    let contents = contents.trim();
    Ok((!contents.is_empty()).then(|| contents.to_owned()))
}

fn review_error(done: Completion, error: anyhow::Error) -> Result<(String, String)> {
    let text = format!("{error:#}");
    let _ = done.send(Err(error));
    Ok((text.clone(), text))
}

fn project_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn file_name(path: &Path) -> Result<&str> {
    path.to_str().context("Use a plain text project file name.")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn push_and_draft_require_distinct_spoken_codes() -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("home-ai-publish-")
            .tempdir()?;
        let mut state = State {
            registry: Registry::load(&temp.path().join("state")),
            selected: None,
            selection: 0,
            catalog: None,
            search_results: None,
            approved_edits: ApprovedEdits::default(),
            last_edit: None,
            last_cargo_pass: None,
            publication: None,
            ci_repair: None,
            pending: None,
            used_codes: HashSet::new(),
            surface: ConsentSurface::Window,
        };

        let (push_done, push_result) = oneshot::channel();
        let push = project_git::fixture_push_proposal(temp.path())?;
        state.propose(
            push.review().into(),
            Operation::Push(Box::new(push), push_done),
        )?;
        let push_view = state.view(String::new()).pending.context("push preview")?;
        assert!(push_view.voice_only);
        assert!(push_view.instruction.contains("https://github.com/"));
        assert!(state
            .handle(Request::Panel(PermissionAction::Approve(push_view.id)))
            .is_err());
        state.handle(Request::Voice(Command::Deny(None), None))?;
        assert!(push_result.blocking_recv().is_err());

        let (draft_done, draft_result) = oneshot::channel();
        let draft = project_pull_request::fixture_draft_proposal();
        state.propose(
            draft.preview(),
            Operation::Draft(Box::new(draft), draft_done),
        )?;
        let draft_view = state.view(String::new()).pending.context("draft preview")?;
        assert!(draft_view.voice_only);
        assert!(draft_view
            .instruction
            .starts_with("Open a draft pull request"));
        assert_ne!(push_view.code, draft_view.code);
        let stale = crate::permission_commands::recognize(&format!(
            "Please approve request {}",
            push_view.code
        ))
        .context("spoken stale approval")?;
        assert!(state.handle(Request::Voice(stale, None)).is_err());
        assert!(state
            .handle(Request::Panel(PermissionAction::Approve(draft_view.id)))
            .is_err());
        state.handle(Request::Voice(Command::Lock, None))?;
        assert!(draft_result.blocking_recv().is_err());
        assert!(state.pending.is_none());
        Ok(())
    }

    #[test]
    fn commit_tracking_keeps_the_first_baseline_and_rejects_outside_edits() {
        let edit = |before: &str, after: &str| EditBatch {
            files: vec![EditProposal {
                path: "src/lib.rs".into(),
                before: Some(before.into()),
                after: after.into(),
                diff: String::new(),
            }],
        };
        let mut approved = ApprovedEdits::default();
        approved.record(&edit("old", "first"));
        approved.record(&edit("first", "second"));
        let change = &approved.files["src/lib.rs"];
        assert_eq!(change.before.as_deref(), Some("old"));
        assert_eq!(change.after, "second");
        approved.record(&edit("second", "old"));
        assert!(approved.files.is_empty());
        approved.record(&edit("old", "first"));
        approved.record(&edit("external", "second"));
        assert!(approved.stopped.is_some());
        assert!(approved.files.is_empty());
    }

    fn say(permissions: &Permissions, words: &str, report: Option<&str>) -> String {
        let command = crate::permission_commands::recognize(words).expect("test voice command");
        permissions
            .voice(command, report.map(str::to_owned))
            .unwrap()
            .blocking_recv()
            .unwrap()
    }

    #[test]
    fn source_search_requires_an_approval_for_the_selected_workspace() -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("home-ai-search-")
            .tempdir()?;
        let project = temp.path().join("project");
        let metadata = temp.path().join("state");
        fs::create_dir_all(project.join("src"))?;
        fs::write(
            project.join("src/config.rs"),
            "\nconst RETRY_LIMIT: u8 = 3;\n",
        )?;
        Registry::load(&metadata)?.trust("Fixture", &ProjectFolder::select(&project)?)?;
        let permissions = Permissions::open(&metadata, ConsentSurface::Window)?;
        let menu = permissions.menu();

        let search = "Search project for retry_limit";
        assert!(say(&permissions, search, None).contains("Choose a trusted"));
        assert!(say(&permissions, "Use project Fixture", None).contains("fixture"));
        let staged = say(&permissions, search, None);
        assert!(staged.contains("Approval needed"));
        assert!(!staged.contains("config"));
        let pending = (menu.view)().pending.context("search preview")?;
        assert!(pending.instruction.contains("retry_limit"));
        assert!(!pending.instruction.contains("config"));
        say(&permissions, "Lock permissions", None);
        assert!(say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None
        )
        .contains("no pending"));

        say(&permissions, "Use project Fixture", None);
        say(&permissions, search, None);
        let pending = (menu.view)().pending.context("fresh search preview")?;
        let response = say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None,
        );
        assert!(response.contains("src slash config dot rs, line 2"));
        assert!(!response.contains("const"));
        assert_eq!(
            (menu.view)().search_results.as_deref(),
            Some("src/config.rs:2")
        );
        let read = say(
            &permissions,
            "Read project file src slash config dot rust",
            None,
        );
        assert!(read.contains("Approval needed"));
        assert!(!read.contains("RETRY_LIMIT"));
        let pending = (menu.view)().pending.context("nested file read preview")?;
        assert!(pending.instruction.contains("config.rs"));
        assert!(say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None
        )
        .contains("const RETRY_LIMIT: u8 = 3;"));
        Ok(())
    }

    #[test]
    fn voice_and_panel_share_one_time_approvals_and_restart_locked() -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("home-ai-permissions-")
            .tempdir()?;
        let project = temp.path().join("Garden");
        let metadata = temp.path().join("state");
        fs::create_dir(&project)?;
        let notes = project.join("notes.txt");
        fs::write(&notes, "Plant basil in the south bed.")?;
        let permissions = Permissions::open(&metadata, ConsentSurface::Window)?;
        let menu = permissions.menu();

        assert!(
            say(&permissions, "Read project file notes dot txt", None).contains("Choose a trusted")
        );
        (menu.submit)(PermissionAction::Trust {
            name: "Garden".into(),
            path: project.display().to_string(),
        })?;
        assert!(say(&permissions, "Permissions status", None).contains("locked"));
        let trust = (menu.view)().pending.context("pending trust on screen")?;
        assert!(trust.instruction.contains("Garden"));
        assert!(Registry::load(&metadata)?.entries()?.is_empty());

        let approval = format!("Approve request {}", trust.code);
        let incorrect = if trust.code == "1000" { "2000" } else { "1000" };
        assert!(
            say(&permissions, &format!("Approve request {incorrect}"), None)
                .contains("does not match")
        );
        assert!(say(&permissions, &approval, None).contains("Trusted and selected"));
        assert_eq!((menu.view)().selected.as_deref(), Some("garden"));
        assert!(say(&permissions, &approval, None).contains("no pending"));

        let read = say(&permissions, "Read project file notes dot txt", None);
        assert!(read.contains("Approval needed"));
        assert!(!read.contains("Plant basil"));
        let pending = (menu.view)().pending.context("pending read on screen")?;
        assert_ne!(pending.code, trust.code);
        assert!(!read.contains(&pending.code));
        (menu.submit)(PermissionAction::Approve(trust.id))?;
        assert!(say(&permissions, "Permissions status", None).contains("active project"));
        assert_eq!(
            (menu.view)().pending.context("read is still pending")?.id,
            pending.id
        );
        assert!(say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None
        )
        .contains("Plant basil"));

        let report = project.join("report.md");
        assert!(say(
            &permissions,
            "Save the swarm report as report dot md",
            Some("Denied text")
        )
        .contains("Approval needed"));
        let pending = (menu.view)().pending.context("pending save on screen")?;
        assert!(!report.exists());
        assert!(say(&permissions, "Deny request", None).contains("denied"));
        assert!(say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None
        )
        .contains("no pending"));
        assert!(!report.exists());

        say(
            &permissions,
            "Save the swarm report as report dot md",
            Some("Approved text"),
        );
        let pending = (menu.view)().pending.context("pending save on screen")?;
        (menu.submit)(PermissionAction::Approve(pending.id))?;
        say(&permissions, "Permissions status", None);
        assert_eq!(fs::read_to_string(&report)?, "Approved text");

        say(
            &permissions,
            "Save the swarm report as report dot md",
            Some("Replacement"),
        );
        let pending = (menu.view)().pending.context("pending existing report")?;
        say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None,
        );
        assert_eq!(fs::read_to_string(&report)?, "Approved text");

        say(&permissions, "Read project file notes dot txt", None);
        let pending = (menu.view)().pending.context("pending read before lock")?;
        assert!(say(&permissions, "Lock project access", None).contains("locked"));
        assert!(say(
            &permissions,
            &format!("Approve request {}", pending.code),
            None
        )
        .contains("no pending"));

        let next_session = Permissions::open(&metadata, ConsentSurface::Window)?;
        assert_eq!((next_session.menu().view)().selected, None);
        assert!(say(&next_session, "Use project GARDEN", None).contains("Using project"));
        assert!(say(&next_session, "Forget project Garden", None).contains("Removed trust"));
        assert!(Registry::load(&metadata)?.entries()?.is_empty());
        assert_eq!((next_session.menu().view)().selected, None);
        Ok(())
    }

    #[test]
    fn expiration_and_missing_local_consent_block_actions() -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("home-ai-permissions-")
            .tempdir()?;
        let mut state = State {
            registry: Registry::load(&temp.path().join("state")),
            selected: None,
            selection: 0,
            catalog: None,
            search_results: None,
            approved_edits: ApprovedEdits::default(),
            last_edit: None,
            last_cargo_pass: None,
            publication: None,
            ci_repair: None,
            pending: None,
            used_codes: HashSet::new(),
            surface: ConsentSurface::Unavailable,
        };
        let action = DesktopAction::VolumeUp;
        let label = action.approval_instruction().unwrap();
        assert!(state
            .propose(label.clone(), Operation::Desktop(action.clone()))
            .is_err());
        state.surface = ConsentSurface::Window;
        state.propose(label.clone(), Operation::Desktop(action.clone()))?;
        let pending = state.pending.as_mut().context("pending desktop request")?;
        let code = pending.code.clone();
        pending.expires = Instant::now() - Duration::from_millis(1);
        assert!(state.expire());
        assert!(state.check_code(&code).is_err());

        state.propose(label, Operation::Desktop(action))?;
        for _ in 0..INVALID_ATTEMPTS {
            assert!(state.check_code("0000").is_err());
        }
        assert!(state.pending.is_none());
        Ok(())
    }

    #[test]
    fn batch_approval_checks_every_file_before_writing_and_separates_test_review() -> Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("home-ai-swarm-review-")
            .tempdir()?;
        let project = temp.path().join("code");
        fs::create_dir(&project)?;
        let file = project.join("calc.py");
        let other_file = project.join("helper.rs");
        fs::write(&file, "result = 1\n")?;
        fs::write(&other_file, "const VALUE: u32 = 1;\n")?;
        fs::write(project.join("test_calc.py"), "import unittest\n")?;
        let permissions = Permissions::open(&temp.path().join("state"), ConsentSurface::Window)?;
        let panel = permissions.menu();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        assert!(runtime
            .block_on(permissions.capture_edit(vec![EditTarget::Path("calc.py".into())]))
            .is_err());
        (panel.submit)(PermissionAction::Trust {
            name: "code".into(),
            path: project.display().to_string(),
        })?;
        say(&permissions, "Permissions status", None);
        let trust = (panel.view)().pending.context("trust request")?;
        say(
            &permissions,
            &format!("Approve request {}", trust.code),
            None,
        );
        assert!(runtime
            .block_on(permissions.capture_edit(vec![EditTarget::Catalog(1)]))
            .is_err());
        let listing = say(&permissions, "Project files", None);
        assert!(listing.contains("File 1 is calc dot py."));
        assert!(listing.contains("File 2 is helper dot rs."));
        let instructions = project.join("AGENTS.md");
        fs::write(&instructions, "Use clear names in examples.\n")?;

        let stage = || {
            let permissions = permissions.clone();
            runtime.spawn(async move {
                let source = permissions
                    .capture_edit(vec![EditTarget::Catalog(1), EditTarget::Catalog(2)])
                    .await?;
                assert_eq!(
                    source.guidance.as_deref(),
                    Some("Use clear names in examples.")
                );
                let proposal = EditBatch {
                    files: vec![
                        EditProposal {
                            path: source.files[0].path.clone(),
                            before: source.files[0].before.clone(),
                            after: "result = 2\n".into(),
                            diff: "-result = 1\n+result = 2".into(),
                        },
                        EditProposal {
                            path: source.files[1].path.clone(),
                            before: source.files[1].before.clone(),
                            after: "const VALUE: u32 = 2;\n".into(),
                            diff: "-const VALUE: u32 = 1;\n+const VALUE: u32 = 2;".into(),
                        },
                    ],
                };
                permissions.review_edit(source, proposal).await
            })
        };
        let pending = || {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let Some(request) = (panel.view)().pending {
                            break request;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
            })
        };
        let stale = stage();
        let request = pending()?;
        assert!(request.instruction.contains("-result = 1\n+result = 2"));
        assert!(request
            .instruction
            .contains("Used project conventions from AGENTS.md"));
        assert!(request.instruction.contains("+const VALUE: u32 = 2;"));
        assert_eq!(fs::read_to_string(&file)?, "result = 1\n");
        fs::write(&other_file, "const VALUE: u32 = 3;\n")?;
        say(
            &permissions,
            &format!("Approve request {}", request.code),
            None,
        );
        assert!(runtime.block_on(stale)?.is_err());
        assert_eq!(fs::read_to_string(&file)?, "result = 1\n");
        assert_eq!(fs::read_to_string(&other_file)?, "const VALUE: u32 = 3;\n");

        fs::write(&other_file, "const VALUE: u32 = 1;\n")?;
        let stale_guidance = stage();
        let request = pending()?;
        fs::write(&instructions, "Prefer descriptive examples.\n")?;
        assert!(say(
            &permissions,
            &format!("Approve request {}", request.code),
            None
        )
        .contains("project guidance changed"));
        assert!(runtime.block_on(stale_guidance)?.is_err());
        assert_eq!(fs::read_to_string(&file)?, "result = 1\n");
        fs::write(&instructions, "Use clear names in examples.\n")?;
        let editing = stage();
        let request = pending()?;
        assert!(say(
            &permissions,
            &format!("Approve request {}", request.code),
            None
        )
        .contains("applied"));
        assert!(runtime.block_on(editing)??.report.succeeded);
        assert_eq!(fs::read_to_string(&file)?, "result = 2\n");
        assert_eq!(fs::read_to_string(&other_file)?, "const VALUE: u32 = 2;\n");

        let testing = {
            let permissions = permissions.clone();
            runtime.spawn(async move { permissions.review_tests(TestSuite::Python).await })
        };
        let request = pending()?;
        assert!(request.instruction.contains("unittest discover"));
        assert!(request.instruction.contains("read-only project snapshot"));
        assert!(say(&permissions, "Deny request", None).contains("denied"));
        assert!(runtime.block_on(testing)?.is_err());

        assert!(say(&permissions, "Undo last project edit", None).contains("Approval needed"));
        let request = pending()?;
        assert!(request.instruction.contains("Undo last project edit"));
        assert!(request.instruction.contains("- \"result = 2\\n\""));
        assert_eq!(fs::read_to_string(&file)?, "result = 2\n");
        fs::write(&other_file, "const VALUE: u32 = 3;\n")?;
        assert!(say(
            &permissions,
            &format!("Approve request {}", request.code),
            None
        )
        .contains("changed after this diff"));
        assert_eq!(fs::read_to_string(&file)?, "result = 2\n");
        assert_eq!(fs::read_to_string(&other_file)?, "const VALUE: u32 = 3;\n");
        fs::write(&other_file, "const VALUE: u32 = 2;\n")?;
        assert!(say(&permissions, "Undo last project edit", None).contains("Approval needed"));
        let request = pending()?;
        assert!(say(
            &permissions,
            &format!("Approve request {}", request.code),
            None
        )
        .contains("Restored the previous contents"));
        assert_eq!(fs::read_to_string(&file)?, "result = 1\n");
        assert_eq!(fs::read_to_string(&other_file)?, "const VALUE: u32 = 1;\n");
        Ok(())
    }

    #[test]
    fn cargo_repair_and_rerun_require_distinct_approvals_bound_to_exact_snapshots() -> Result<()> {
        let trial = tempfile::Builder::new()
            .prefix("home-ai-cargo-repair-")
            .tempdir()?;
        let project = trial.path().join("project");
        fs::create_dir_all(project.join("src"))?;
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n",
        )?;
        fs::write(project.join("Cargo.lock"), "version = 4\n")?;
        let path = PathBuf::from("src/lib.rs");
        let code = project.join(&path);
        fs::write(&code, "pub const ANSWER: i32 = 4;\n")?;
        let registry = Registry::load(&trial.path().join("state"))?;
        registry.trust("fixture", &ProjectFolder::select(&project)?)?;
        let mut state = State {
            registry: Ok(registry),
            selected: Some("fixture".into()),
            selection: 1,
            catalog: None,
            search_results: None,
            approved_edits: ApprovedEdits::default(),
            last_edit: None,
            last_cargo_pass: None,
            publication: None,
            ci_repair: None,
            pending: None,
            used_codes: HashSet::new(),
            surface: ConsentSurface::Window,
        };
        let failed_snapshot = || -> Result<CargoSnapshot> {
            let scope = state.scope()?;
            let files = scope.folder.snapshot_cargo_tests()?;
            Ok(CargoSnapshot { scope, files })
        };
        let stale = failed_snapshot()?;
        let failed = failed_snapshot()?;
        let lock = project.join("Cargo.lock");
        fs::write(&lock, "version = 4\n# changed\n")?;
        assert!(state.capture_repair(stale, vec![path.clone()]).is_err());
        fs::write(&lock, "version = 4\n")?;
        let source = state.capture_repair(failed, vec![path])?;
        let proposal = EditBatch {
            files: vec![EditProposal {
                path: source.files[0].path.clone(),
                before: source.files[0].before.clone(),
                after: "pub const ANSWER: i32 = 5;\n".into(),
                diff: "-pub const ANSWER: i32 = 4;\n+pub const ANSWER: i32 = 5;".into(),
            }],
        };
        let (edited, edit_result) = oneshot::channel();
        state.handle(Request::ReviewEdit(source, proposal, edited))?;
        let preview = state.pending.as_ref().context("repair diff")?;
        assert!(preview.instruction.contains("Repair Cargo failure"));
        assert_eq!(fs::read_to_string(&code)?, "pub const ANSWER: i32 = 4;\n");
        let repair_code = preview.code.clone();
        state.handle(Request::Voice(Command::Approve(repair_code.clone()), None))?;
        let revised = edit_result
            .blocking_recv()??
            .cargo
            .context("approved repair snapshot")?;
        assert_eq!(fs::read_to_string(&code)?, "pub const ANSWER: i32 = 5;\n");
        assert!(state.pending.is_none());

        let (reran, run_result) = oneshot::channel();
        state.handle(Request::ReviewTests(TestSuite::Cargo, Some(revised), reran))?;
        let preview = state.pending.as_ref().context("separate Cargo rerun")?;
        assert!(preview.instruction.starts_with("Rerun Cargo tests"));
        assert!(preview
            .instruction
            .contains("cargo.exe test --offline --locked"));
        let test_code = preview.code.clone();
        assert_ne!(repair_code, test_code);
        assert!(state
            .handle(Request::Voice(Command::Approve(repair_code), None))
            .is_err());
        fs::write(&lock, "version = 4\n# changed after fix\n")?;
        state.handle(Request::Voice(Command::Approve(test_code), None))?;
        assert!(run_result.blocking_recv()?.is_err());
        Ok(())
    }
}
