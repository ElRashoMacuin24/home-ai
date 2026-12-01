use super::agents::NamedAgents;
use crate::{
    agent_plan::AgentPlan,
    agent_profiles::Profile,
    cargo_repair,
    config::{ModelPreset, SwarmRoster},
    permission_commands::Command as PermissionCommand,
    project_permissions::{
        CiRepairSource, CiUpdateReceipt, Permissions, ProjectResult, PublicationKind,
        PublicationReceipt, ReviewedAction, TestSuite,
    },
    project_pull_request::{actions::CiRunStatus, LifecycleKind, LifecycleReceipt},
    swarm::{self, Progress, SwarmArgs},
    swarm_edits,
};
use anyhow::{ensure, Context, Result};
use home_face::SwarmProject;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fmt::Write,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::JoinHandle};

const FIRST_UPDATE: Duration = Duration::from_secs(3);
const UPDATE_INTERVAL: Duration = Duration::from_secs(6);
const SUMMARY_WORDS: usize = 40;
const PAGE_WORDS: usize = 110;
const SPECIALIST_WORDS: usize = 16;
const MAX_ANNOUNCEMENTS: usize = swarm::MAX_WORKERS * 2 + 3;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AnnouncementAgent {
    pub id: String,
    pub name: String,
    pub voice_reference: Option<PathBuf>,
}

impl From<&Profile> for AnnouncementAgent {
    fn from(profile: &Profile) -> Self {
        Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            voice_reference: profile.voice_reference.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AnnouncementKind {
    SwarmProgress,
    ManagerProgress,
    WorkerProgress,
    WorkerResult,
    WorkerFailure,
    ManagerSynthesis,
}

impl AnnouncementKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::SwarmProgress => "swarm_progress",
            Self::ManagerProgress => "manager_progress",
            Self::WorkerProgress => "worker_progress",
            Self::WorkerResult => "worker_result",
            Self::WorkerFailure => "worker_failure",
            Self::ManagerSynthesis => "manager_synthesis",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Announcement {
    pub project_id: u64,
    pub agent: Option<AnnouncementAgent>,
    pub text: String,
    pub kind: AnnouncementKind,
    sequence: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    Start(String),
    Status,
    Cancel,
    Report,
    ContinueReport,
    ReadAgentReport(String),
}

pub(super) fn recognize(transcript: &str) -> Option<Command> {
    let mut original = transcript.trim();
    let lower = original.to_ascii_lowercase();
    let mut command = lower.as_str();
    if let Some(rest) = command.strip_prefix("please ") {
        original = &original[command.len() - rest.len()..];
        command = rest;
    }
    let control = command.trim_end_matches(['.', '?', '!']);
    let control = control.strip_suffix(", please").unwrap_or(control);
    match control {
        "swarm status"
        | "what is the swarm status"
        | "how is the swarm doing"
        | "how is my swarm project going" => return Some(Command::Status),
        "cancel the swarm" | "cancel the swarm project" | "cancel my swarm project" => {
            return Some(Command::Cancel);
        }
        "read the swarm report" | "read my swarm report" | "swarm report" | "swarm results" => {
            return Some(Command::Report);
        }
        "continue the swarm report" | "continue reading the swarm report" => {
            return Some(Command::ContinueReport);
        }
        _ => {}
    }
    if let Some(name) = control
        .strip_prefix("read agent ")
        .or_else(|| control.strip_prefix("play agent "))
        .and_then(|text| text.strip_suffix(" report"))
    {
        let name = name.trim();
        if !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control) {
            return Some(Command::ReadAgentReport(name.to_owned()));
        }
    }
    for (prefix, takes_space) in [
        ("start a swarm project to", true),
        // The recognizer can merge "project to" into a single word.
        ("start a swarm projected", true),
        ("start a swarm project about", true),
        ("start a swarm project", false),
        ("start the swarm project to", true),
        ("start the swarm project", false),
        ("ask the project manager to", true),
    ] {
        if control == prefix {
            return Some(Command::Start(String::new()));
        }
        if let Some(rest) = command.strip_prefix(prefix) {
            if rest.trim_start().starts_with(':')
                || takes_space && rest.starts_with(char::is_whitespace)
            {
                let goal = original[prefix.len()..]
                    .trim_start_matches(|c: char| c.is_whitespace() || c == ':')
                    .trim();
                return Some(Command::Start(goal.to_owned()));
            }
        }
    }
    None
}

#[derive(Clone, PartialEq, Eq)]
enum Activity {
    Planning,
    Workers {
        total: usize,
        finished: usize,
        failed: usize,
    },
    Synthesizing,
    ProjectReview,
    AgentReview,
    CargoRepair(RepairStage, Arc<ProjectResult>),
    CommitReview(Arc<ProjectResult>),
    PublicationReview(PublicationKind, Arc<ProjectResult>),
    PullRequestReview(LifecycleKind),
    CiRepair(CiStage, Arc<ProjectResult>),
    ProjectFinished(Arc<ProjectResult>),
    Ready(Arc<Completed>),
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepairStage {
    Analyzing,
    Diff,
    Rerun,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CiStage {
    Reading,
    Diff,
    Tests,
    Commit,
    Update,
    Checking,
}

#[derive(PartialEq, Eq)]
struct Completed {
    text: String,
    outcome: serde_json::Value,
}

impl Activity {
    fn running(&self) -> bool {
        matches!(
            self,
            Self::Planning
                | Self::Workers { .. }
                | Self::Synthesizing
                | Self::ProjectReview
                | Self::AgentReview
                | Self::CargoRepair(..)
                | Self::CommitReview(_)
                | Self::PublicationReview(..)
                | Self::PullRequestReview(_)
                | Self::CiRepair(..)
        )
    }

    fn status(&self) -> String {
        match self {
            Self::Planning => "The project manager is planning the work.".into(),
            Self::Workers {
                total,
                finished: 0,
                failed: 0,
            } => {
                format!(
                    "The project manager has assigned {total} specialist {}.",
                    if *total == 1 { "task" } else { "tasks" }
                )
            }
            Self::Workers {
                total,
                finished,
                failed,
            } => {
                let settled = finished + failed;
                if *failed == 0 {
                    format!("{settled} of {total} specialist tasks are complete.")
                } else {
                    format!("{settled} of {total} specialist tasks have reported back. {failed} failed.")
                }
            }
            Self::Synthesizing => "The project manager is putting the results together.".into(),
            Self::ProjectReview => {
                "Check the Permissions panel to review and approve the project action.".into()
            }
            Self::AgentReview => "The manager proposed an agent roster. Review it in Permissions before approving.".into(),
            Self::CargoRepair(RepairStage::Analyzing, _) => {
                "Cargo tests failed. The swarm is reviewing the diagnostic.".into()
            }
            Self::CargoRepair(RepairStage::Diff, _) => {
                "The swarm prepared a Cargo fix. Review the diff in Permissions before approving it.".into()
            }
            Self::CargoRepair(RepairStage::Rerun, _) => {
                "The fix was applied. Review and approve the separate Cargo rerun in Permissions.".into()
            }
            Self::CommitReview(_) => {
                "Cargo passed. Review the final diff and commit message in Permissions, then say Approve request and the four digits.".into()
            }
            Self::PublicationReview(PublicationKind::Push, _) => {
                "Review the feature branch and GitHub destination in Permissions. The push needs its own spoken approval.".into()
            }
            Self::PublicationReview(PublicationKind::Draft, _) => {
                "Review the draft pull request details in Permissions. Opening it needs a new spoken approval.".into()
            }
            Self::PullRequestReview(LifecycleKind::Ready) => {
                "Review the checks and final diff in Permissions. Marking the pull request ready needs its own spoken approval.".into()
            }
            Self::PullRequestReview(LifecycleKind::Merge) => {
                "Review the checks and final diff in Permissions. Merging needs a new spoken approval.".into()
            }
            Self::CiRepair(stage, _) => match stage {
                CiStage::Reading => "I’m reading the failed GitHub Actions job and checking the trusted checkout.",
                CiStage::Diff => "I found a CI repair. Review the source diff in Permissions before approving it by voice.",
                CiStage::Tests => "Review the isolated Cargo command and approve the local test separately.",
                CiStage::Commit => "Local tests passed. Review the CI repair commit in Permissions.",
                CiStage::Update => "Review the feature branch and commit in Permissions. Starting new CI takes a separate spoken approval.",
                CiStage::Checking => "The repair is on GitHub. I’m checking for the new Actions run.",
            }.into(),
            Self::ProjectFinished(result) => result.summary.clone(),
            Self::Ready(_) => "The swarm report is ready.".into(),
            Self::Failed => "The swarm project ended before it could produce a report.".into(),
            Self::Cancelled => "The swarm project was cancelled.".into(),
        }
    }

    fn speech(&self) -> String {
        let mut speech = self.status();
        if let Self::Ready(report) = self {
            let (summary, _) = spoken_page(&report.text, 0, SUMMARY_WORDS);
            if !summary.is_empty() {
                speech.push(' ');
                speech.push_str(&summary);
            }
        }
        speech
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Voice,
    Text,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SpecialistPhase {
    Available,
    Assigned,
    Working,
    Finished,
    Failed,
}

impl SpecialistPhase {
    fn label(&self) -> &'static str {
        match self {
            Self::Available => "Available",
            Self::Assigned => "Assigned",
            Self::Working => "Working",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

struct Specialist {
    alias: String,
    label: String,
    announcement_agent: Option<AnnouncementAgent>,
    report: Option<(AnnouncementKind, String)>,
    phase: SpecialistPhase,
}

struct Job {
    id: u64,
    goal: String,
    origin: Origin,
    manager: String,
    manager_agent: Option<AnnouncementAgent>,
    specialists: Vec<Specialist>,
    activity: Activity,
    task: JoinHandle<()>,
    announced: Activity,
    next_progress: Instant,
    report_word: usize,
    announcements: VecDeque<Announcement>,
    replay: Option<Announcement>,
    announcement_sequence: u64,
    announcements_cancelled: bool,
}

impl Job {
    fn new(
        id: u64,
        goal: String,
        origin: Origin,
        manager: String,
        specialists: Vec<Specialist>,
        task: JoinHandle<()>,
    ) -> Self {
        Self {
            id,
            goal,
            origin,
            manager,
            manager_agent: None,
            specialists,
            activity: Activity::Planning,
            task,
            announced: Activity::Planning,
            next_progress: Instant::now() + FIRST_UPDATE,
            report_word: 0,
            announcements: VecDeque::new(),
            replay: None,
            announcement_sequence: 0,
            announcements_cancelled: false,
        }
    }

    fn progress(&mut self, progress: Progress<'_>) {
        match progress {
            Progress::Planning(_) => {
                self.activity = Activity::Planning;
                self.announce_manager(
                    AnnouncementKind::ManagerProgress,
                    "I’m planning the project.",
                );
            }
            Progress::Assigned(names) => {
                for worker in &mut self.specialists {
                    if names.contains(&worker.alias.as_str()) {
                        worker.phase = SpecialistPhase::Assigned;
                    }
                }
                self.activity = Activity::Workers {
                    total: names.len(),
                    finished: 0,
                    failed: 0,
                };
            }
            Progress::WorkerStarted { id, .. } => {
                if let Some((index, worker)) =
                    self.specialists.iter_mut().enumerate().find(|(_, worker)| {
                        worker.alias == id && worker.phase == SpecialistPhase::Assigned
                    })
                {
                    worker.phase = SpecialistPhase::Working;
                    let agent = worker.announcement_agent.clone();
                    self.announce_worker(
                        index,
                        agent,
                        AnnouncementKind::WorkerProgress,
                        "I’ve started my assignment.",
                    );
                }
            }
            Progress::WorkerDone {
                id,
                success,
                output,
                ..
            } => {
                if let Some((index, worker)) =
                    self.specialists.iter_mut().enumerate().find(|(_, worker)| {
                        worker.alias == id && worker.phase == SpecialistPhase::Working
                    })
                {
                    worker.phase = if success {
                        SpecialistPhase::Finished
                    } else {
                        SpecialistPhase::Failed
                    };
                    let agent = worker.announcement_agent.clone();
                    if let Activity::Workers {
                        finished, failed, ..
                    } = &mut self.activity
                    {
                        *finished += usize::from(success);
                        *failed += usize::from(!success);
                    }
                    if self.uses_agent_announcements() {
                        let (kind, message) = if success {
                            let excerpt =
                                announcement_excerpt(output.unwrap_or_default(), SPECIALIST_WORDS);
                            let message = if excerpt.is_empty() {
                                "I finished my assignment. My notes are in Swarm.".into()
                            } else {
                                excerpt
                            };
                            (AnnouncementKind::WorkerResult, message)
                        } else {
                            (
                                AnnouncementKind::WorkerFailure,
                                "I couldn’t finish my assignment.".into(),
                            )
                        };
                        if agent.is_some() {
                            self.specialists[index].report = Some((kind, message.clone()));
                        }
                        self.announce_worker(index, agent, kind, &message);
                    }
                }
            }
            Progress::Synthesizing(_) => {
                self.activity = Activity::Synthesizing;
                self.announce_manager(
                    AnnouncementKind::ManagerProgress,
                    "I’m putting the results together.",
                );
            }
        }
    }

    fn uses_agent_announcements(&self) -> bool {
        self.origin == Origin::Voice
            && (self.manager_agent.is_some()
                || self
                    .specialists
                    .iter()
                    .any(|worker| worker.announcement_agent.is_some()))
    }

    fn finish_text_project(&mut self, activity: Activity) {
        if self.uses_agent_announcements() {
            match &activity {
                Activity::Ready(report) => {
                    let summary = announcement_excerpt(&report.text, SUMMARY_WORDS);
                    self.announce_manager(
                        AnnouncementKind::ManagerSynthesis,
                        format!("The swarm report is ready. {summary}").trim_end(),
                    );
                }
                Activity::Failed => self.announce_manager(
                    AnnouncementKind::ManagerProgress,
                    "I couldn’t complete the report. Open Swarm for details.",
                ),
                _ => {}
            }
        }
        self.activity = activity;
    }

    fn announce_manager(&mut self, kind: AnnouncementKind, message: &str) {
        if self.uses_agent_announcements() {
            let agent = self.manager_agent.clone();
            let text = agent.as_ref().map_or_else(
                || message.to_owned(),
                |agent| format!("{} here. {message}", agent.name),
            );
            self.queue_announcement(kind, agent, text);
        }
    }

    fn announce_worker(
        &mut self,
        index: usize,
        agent: Option<AnnouncementAgent>,
        kind: AnnouncementKind,
        message: &str,
    ) {
        if self.uses_agent_announcements() {
            let text = agent.as_ref().map_or_else(
                || format!("Specialist {} here. {message}", index + 1),
                |agent| format!("{} here. {message}", agent.name),
            );
            self.queue_announcement(kind, agent, text);
        }
    }

    fn queue_announcement(
        &mut self,
        kind: AnnouncementKind,
        agent: Option<AnnouncementAgent>,
        text: String,
    ) {
        if self.announcements.len() < MAX_ANNOUNCEMENTS {
            let announcement = self.create_announcement(kind, agent, text);
            self.announcements.push_back(announcement);
        }
    }

    fn create_announcement(
        &mut self,
        kind: AnnouncementKind,
        agent: Option<AnnouncementAgent>,
        text: String,
    ) -> Announcement {
        let sequence = self.announcement_sequence;
        self.announcement_sequence += 1;
        Announcement {
            project_id: self.id,
            agent,
            text,
            kind,
            sequence,
        }
    }

    fn replay_agent_report(&mut self, name: &str) -> Option<String> {
        if self.origin != Origin::Voice || self.activity == Activity::Cancelled {
            return None;
        }
        let key = agent_name_key(name);
        let (agent, kind, text) = if let Some(agent) = self
            .manager_agent
            .as_ref()
            .filter(|agent| agent.id == name || agent_name_key(&agent.name) == key)
        {
            let Activity::Ready(report) = &self.activity else {
                return None;
            };
            let excerpt = announcement_excerpt(&report.text, SUMMARY_WORDS);
            let text = if excerpt.is_empty() {
                "The full report is in Swarm.".to_owned()
            } else {
                excerpt
            };
            (agent.clone(), AnnouncementKind::ManagerSynthesis, text)
        } else {
            let (agent, (kind, text)) = self.specialists.iter().find_map(|worker| {
                let agent = worker
                    .announcement_agent
                    .as_ref()
                    .filter(|agent| agent.id == name || agent_name_key(&agent.name) == key)?;
                Some((agent, worker.report.as_ref()?))
            })?;
            (agent.clone(), *kind, text.clone())
        };
        let reply = format!("I’ll play the report from {}.", agent.name);
        let text = format!("{} here. {text}", agent.name);
        self.announcements_cancelled = false;
        self.replay = Some(self.create_announcement(kind, Some(agent), text));
        Some(reply)
    }

    fn next_announcement(&self, now: Instant) -> Option<Announcement> {
        if self.origin != Origin::Voice
            || self.announcements_cancelled
            || self.activity == Activity::Cancelled
        {
            return None;
        }
        if let Some(announcement) = self.replay.as_ref().or_else(|| self.announcements.front()) {
            return Some(announcement.clone());
        }
        if self.activity == self.announced
            || self.activity.running() && now < self.next_progress
            || self.uses_agent_announcements()
                && matches!(
                    self.activity,
                    Activity::Planning
                        | Activity::Workers { .. }
                        | Activity::Synthesizing
                        | Activity::Ready(_)
                        | Activity::Failed
                )
        {
            return None;
        }
        Some(Announcement {
            project_id: self.id,
            agent: None,
            text: self.activity.speech(),
            kind: AnnouncementKind::SwarmProgress,
            sequence: self.announcement_sequence,
        })
    }

    fn snapshot(&self) -> SwarmProject {
        let output = match &self.activity {
            Activity::Ready(report) => report.text.clone(),
            Activity::Planning => self.team("Planning"),
            Activity::Workers { .. } => self.team("Waiting for specialists"),
            Activity::Synthesizing => self.team("Writing the report"),
            Activity::ProjectReview => "The diff or command is in the Permissions panel.".into(),
            Activity::AgentReview => {
                "The requested agents, their models, and their personalities are in Permissions."
                    .into()
            }
            Activity::CargoRepair(_, failure) => failure.output.clone(),
            Activity::CommitReview(passed) => passed.output.clone(),
            Activity::PublicationReview(_, result) => result.output.clone(),
            Activity::PullRequestReview(_) => {
                "The checks and final diff are in Permissions.".into()
            }
            Activity::CiRepair(_, result) => result.output.clone(),
            Activity::ProjectFinished(result) => result.output.clone(),
            Activity::Failed | Activity::Cancelled => String::new(),
        };
        SwarmProject {
            id: self.id,
            goal: self.goal.clone(),
            status: self.activity.status(),
            output,
            running: self.activity.running(),
            succeeded: match &self.activity {
                Activity::Ready(_) => true,
                Activity::ProjectFinished(result) => result.succeeded,
                _ => false,
            },
        }
    }

    fn team(&self, manager_phase: &str) -> String {
        let mut text = format!("Manager  ·  {}  ·  {manager_phase}", self.manager);
        for (index, worker) in self.specialists.iter().enumerate() {
            let _ = write!(
                text,
                "\nSpecialist {}  ·  {}  ·  {}",
                index + 1,
                worker.label,
                worker.phase.label()
            );
        }
        text
    }

    fn acknowledge(&mut self, now: Instant) -> String {
        let speech = self.activity.speech();
        self.announced = self.activity.clone();
        self.next_progress = now + UPDATE_INTERVAL;
        speech
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct Session {
    latest_id: u64,
    job: Option<Job>,
}

fn next_project_id(session: &Session) -> Result<u64> {
    ensure!(
        !session
            .job
            .as_ref()
            .is_some_and(|job| job.activity.running()),
        "You already have a swarm project running. You can ask for swarm status or cancel it."
    );
    session
        .latest_id
        .checked_add(1)
        .context("The swarm reached its project limit.")
}

#[derive(Default)]
struct Shared {
    session: Mutex<Session>,
    projects: watch::Sender<Option<Arc<SwarmProject>>>,
}

impl Shared {
    fn publish(&self, job: &Job) {
        let snapshot = job.snapshot();
        self.projects.send_if_modified(|current| {
            if current.as_deref() == Some(&snapshot) {
                return false;
            }
            *current = Some(Arc::new(snapshot));
            true
        });
    }

    fn update(&self, id: u64, change: impl FnOnce(&mut Job)) -> bool {
        let mut session = self.session.lock().expect("swarm project lock");
        let Some(job) = session
            .job
            .as_mut()
            .filter(|job| job.id == id && job.activity.running())
        else {
            return false;
        };
        change(job);
        self.publish(job);
        true
    }
}

struct RunningProject {
    shared: Weak<Shared>,
    id: u64,
}

impl RunningProject {
    fn update(&self, change: impl FnOnce(&mut Job)) {
        if let Some(shared) = self.shared.upgrade() {
            shared.update(self.id, change);
        }
    }
}

impl Drop for RunningProject {
    fn drop(&mut self) {
        self.update(|job| job.activity = Activity::Failed);
    }
}

/// Voice and the display share one project per assistant session. Unrelated
/// sessions have independent state. Dropping the final handle aborts its job.
#[derive(Clone, Default)]
pub(crate) struct Jobs {
    shared: Arc<Shared>,
}

async fn run_cargo_repair(
    project: &RunningProject,
    permissions: &Permissions,
    models: &[ModelPreset],
    roster: &SwarmRoster,
) -> Result<ProjectResult> {
    project.update(|job| job.activity = Activity::ProjectReview);
    let mut run = permissions.review_tests(TestSuite::Cargo).await?;
    let mut attempted = HashSet::new();
    loop {
        let ReviewedAction { mut report, cargo } = run;
        if report.succeeded {
            let repaired = !attempted.is_empty();
            if repaired {
                report.summary = "The Cargo rerun passed after the approved fix.".into();
            }
            if let Some(tested) = cargo {
                let message = if repaired {
                    "Fix failing Cargo tests"
                } else {
                    "Apply Cargo-tested swarm changes"
                };
                match permissions.review_commit(tested, message).await {
                    Ok(Some(pending)) => {
                        let passed = Arc::new(report);
                        project.update(|job| job.activity = Activity::CommitReview(passed.clone()));
                        match pending.await {
                            Ok(Ok(hash)) => {
                                let committed = commit_result(
                                    &passed,
                                    "Cargo tests passed and the approved changes were committed.",
                                    &format!("Commit {hash}\n{message}"),
                                );
                                return Ok(
                                    run_publication(project, permissions, Some(committed)).await
                                );
                            }
                            Ok(Err(error)) => {
                                return Ok(commit_result(
                                    &passed,
                                    "Cargo tests passed. The commit could not be completed.",
                                    &format!("{error:#}"),
                                ));
                            }
                            Err(_) => {
                                return Ok(commit_result(
                                    &passed,
                                    "Cargo tests passed. The commit approval ended.",
                                    "The Git approval was denied, canceled, or expired.",
                                ));
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return Ok(commit_result(
                            &report,
                            "Cargo tests passed. A commit could not be prepared.",
                            &format!("{error:#}"),
                        ));
                    }
                }
            }
            return Ok(report);
        }
        let Some(snapshot) = cargo else {
            return Ok(report);
        };
        let mut fingerprint = DefaultHasher::new();
        snapshot.files.hash(&mut fingerprint);
        if !attempted.insert(fingerprint.finish()) {
            return Ok(repair_stopped(&report, "This project snapshot already failed during this repair. Start a new Cargo run to retry it."));
        }
        let failure = Arc::new(report);
        project.update(|job| {
            job.activity = Activity::CargoRepair(RepairStage::Analyzing, failure.clone())
        });
        let continuation = async {
            let repair = cargo_repair::prepare(&snapshot.files, &failure.output)?;
            let source = permissions.capture_repair(snapshot, repair.paths).await?;
            let proposal = swarm_edits::propose_cargo_repair(
                models,
                &roster.manager,
                &roster.workers,
                source.files.clone(),
                &repair.diagnostics,
                source.guidance.as_deref(),
            )
            .await?;
            project.update(|job| {
                job.activity = Activity::CargoRepair(RepairStage::Diff, failure.clone())
            });
            let applied = permissions.review_edit(source, proposal).await?;
            let revised = applied
                .cargo
                .context("The approved fix did not produce a new Cargo snapshot.")?;
            project.update(|job| {
                job.activity = Activity::CargoRepair(RepairStage::Rerun, failure.clone())
            });
            permissions.review_cargo_rerun(revised).await
        }
        .await;
        run = match continuation {
            Ok(result) => result,
            Err(error) => return Ok(repair_stopped(&failure, &format!("{error:#}"))),
        };
    }
}

async fn run_publication(
    project: &RunningProject,
    permissions: &Permissions,
    previous: Option<ProjectResult>,
) -> ProjectResult {
    let mut report = Arc::new(previous.unwrap_or_else(|| ProjectResult {
        summary: String::new(),
        output: String::new(),
        succeeded: false,
    }));
    loop {
        let review = match permissions.review_publication().await {
            Ok(Some(review)) => review,
            Ok(None) if report.output.is_empty() => {
                return ProjectResult {
                    summary: "No eligible swarm publication is available.".into(),
                    output: "Publish a Cargo-tested swarm commit from the selected workspace with a GitHub HTTPS origin.".into(),
                    succeeded: false,
                };
            }
            Ok(None) => return Arc::unwrap_or_clone(report),
            Err(error) => return publication_stopped(&report, &format!("{error:#}")),
        };
        project
            .update(|job| job.activity = Activity::PublicationReview(review.kind, report.clone()));
        match review.result.await {
            Ok(Ok(PublicationReceipt::Pushed {
                branch,
                destination,
            })) => {
                report = Arc::new(commit_result(
                    &report,
                    "The approved feature branch was pushed.",
                    &format!("Pushed {branch} to {destination}"),
                ));
            }
            Ok(Ok(PublicationReceipt::Draft { url })) => {
                return commit_result(&report, "The draft pull request is open.", &url);
            }
            Ok(Err(error)) => return publication_stopped(&report, &format!("{error:#}")),
            Err(_) => {
                return publication_stopped(
                    &report,
                    "The publication approval was denied, canceled, or expired.",
                )
            }
        }
    }
}

fn publication_stopped(report: &ProjectResult, reason: &str) -> ProjectResult {
    ProjectResult {
        summary: "Publication stopped. The Swarm panel has the details.".into(),
        output: format!("{reason}\n\n{}", report.output),
        succeeded: false,
    }
}

async fn run_pull_request_action(
    project: &RunningProject,
    permissions: &Permissions,
    kind: LifecycleKind,
    number: u64,
) -> Result<ProjectResult> {
    let review = permissions.review_pull_request(kind, number).await?;
    project.update(|job| job.activity = Activity::PullRequestReview(kind));
    let receipt = review
        .await
        .context("The pull request approval was denied, canceled, or expired.")??;
    let (summary, output) = match receipt {
        LifecycleReceipt::Ready { url } => (
            "The pull request is ready for review.",
            format!("{url}\n\nSay Merge pull request {number} to open a separate merge review."),
        ),
        LifecycleReceipt::Merged { url, commit } => (
            "The pull request is merged.",
            format!("{url}\nMerge commit {commit}"),
        ),
    };
    Ok(ProjectResult {
        summary: summary.into(),
        output,
        succeeded: true,
    })
}

fn empty_report() -> Arc<ProjectResult> {
    Arc::new(ProjectResult {
        summary: String::new(),
        output: String::new(),
        succeeded: false,
    })
}

async fn repair_ci(
    project: &RunningProject,
    permissions: &Permissions,
    models: &[ModelPreset],
    roster: &SwarmRoster,
    number: u64,
) -> Result<ProjectResult> {
    project.update(|job| job.activity = Activity::CiRepair(CiStage::Reading, empty_report()));
    let CiRepairSource {
        source,
        diagnostics,
        failure,
    } = permissions.capture_ci_failure(number).await?;
    let evidence = Arc::new(ProjectResult {
        summary: "GitHub Actions reported a failure.".into(),
        output: format!("{}\n\n{}", failure.preview(), diagnostics),
        succeeded: false,
    });
    let result = async {
        let fix = swarm_edits::propose_cargo_repair(
            models,
            &roster.manager,
            &roster.workers,
            source.files.clone(),
            &diagnostics,
            source.guidance.as_deref(),
        )
        .await?;
        project.update(|job| job.activity = Activity::CiRepair(CiStage::Diff, evidence.clone()));
        let applied = permissions.review_edit(source, fix).await?;
        let revised = applied
            .cargo
            .context("The repair approval did not produce a Cargo snapshot.")?;
        project.update(|job| job.activity = Activity::CiRepair(CiStage::Tests, evidence.clone()));
        let tested = permissions.review_cargo_rerun(revised).await?;
        if !tested.report.succeeded {
            return Ok(ProjectResult {
                summary: "The CI repair failed local Cargo tests. The branch update stopped."
                    .into(),
                output: format!("{}\n\n{}", tested.report.output, evidence.output),
                succeeded: false,
            });
        }
        let snapshot = tested
            .cargo
            .context("The CI repair needs a passing Cargo snapshot.")?;
        let passed = Arc::new(commit_result(
            &evidence,
            "The CI repair passed local Cargo tests.",
            &tested.report.output,
        ));
        let commit = permissions
            .review_ci_commit(snapshot, failure)
            .await?
            .context("The CI repair did not produce a committable change.")?;
        project.update(|job| job.activity = Activity::CiRepair(CiStage::Commit, passed.clone()));
        let hash = commit
            .await
            .context("The CI repair commit approval ended.")??;
        let committed = Arc::new(commit_result(
            &passed,
            "The tested CI repair is committed locally.",
            &format!("Local repair commit {hash}"),
        ));
        restart_ci(project, permissions, number, committed).await
    }
    .await;
    Ok(result.unwrap_or_else(|error: anyhow::Error| ProjectResult {
        summary: "The CI repair stopped. Open Swarm for details.".into(),
        output: format!("{error:#}\n\n{}", evidence.output),
        succeeded: false,
    }))
}

async fn restart_ci(
    project: &RunningProject,
    permissions: &Permissions,
    number: u64,
    report: Arc<ProjectResult>,
) -> Result<ProjectResult> {
    let pending = permissions.review_ci_update(number).await?;
    project.update(|job| job.activity = Activity::CiRepair(CiStage::Update, report.clone()));
    let CiUpdateReceipt { failure, head } = pending.await.context("The CI update approval ended. Say Rerun checks for pull request and its number to review it again.")??;
    project.update(|job| job.activity = Activity::CiRepair(CiStage::Checking, report.clone()));
    let committed = format!("Pushed repair {head} to pull request #{number}.");
    let status = tokio::task::spawn_blocking(move || {
        failure.poll_repair_status(&head, Duration::from_secs(5))
    })
    .await;
    let (summary, detail, succeeded) = match status {
        Ok(Ok(CiRunStatus::Completed {
            url, conclusion, ..
        })) if conclusion == "success" => ("The new GitHub Actions run passed.", url, true),
        Ok(Ok(CiRunStatus::Completed {
            url, conclusion, ..
        })) => (
            "The new GitHub Actions run did not pass.",
            format!("Run conclusion {conclusion}\n{url}"),
            false,
        ),
        Ok(Ok(CiRunStatus::Running { url, .. })) => {
            ("The new GitHub Actions run is pending.", url, true)
        }
        Ok(Ok(CiRunStatus::Waiting)) => (
            "The repair was pushed. GitHub has yet to report its new CI run.",
            String::new(),
            true,
        ),
        Ok(Err(error)) => (
            "The repair was pushed. The new CI run could not be verified yet.",
            error.to_string(),
            true,
        ),
        Err(error) => (
            "The repair was pushed. The CI status reader stopped.",
            error.to_string(),
            true,
        ),
    };
    let mut result = commit_result(&report, summary, &format!("{committed}\n{detail}"));
    result.succeeded = succeeded;
    Ok(result)
}

fn commit_result(passed: &ProjectResult, summary: &str, detail: &str) -> ProjectResult {
    ProjectResult {
        summary: summary.into(),
        output: if passed.output.is_empty() {
            detail.into()
        } else {
            format!("{detail}\n\n{}", passed.output)
        },
        succeeded: true,
    }
}

fn repair_stopped(failure: &ProjectResult, reason: &str) -> ProjectResult {
    ProjectResult {
        summary: "The Cargo repair stopped. The failed test and reason are in the Swarm panel."
            .into(),
        output: format!("{}\n\nRepair stopped. {reason}", failure.output),
        succeeded: false,
    }
}

fn persona(profile: &Profile) -> swarm::Persona {
    swarm::Persona {
        name: profile.name.clone(),
        personality: profile.personality.clone(),
    }
}

type WorkerRoster = (
    Vec<Specialist>,
    Vec<String>,
    BTreeMap<String, swarm::Persona>,
);

fn worker_roster(
    models: &[ModelPreset],
    fallback: &[String],
    named: &[Profile],
) -> Result<WorkerRoster> {
    let ids: Vec<_> = if named.is_empty() {
        fallback.iter().map(String::as_str).collect()
    } else {
        named
            .iter()
            .map(|profile| profile.model_id.as_str())
            .collect()
    };
    ensure!(
        (1..=swarm::MAX_WORKERS).contains(&ids.len()),
        "Choose at least one worker for the project."
    );
    let mut specialists = Vec::with_capacity(ids.len());
    let mut specs = Vec::with_capacity(ids.len());
    let mut personas = BTreeMap::new();
    for (index, id) in ids.into_iter().enumerate() {
        let model = models
            .iter()
            .find(|model| model.id == id)
            .context("A worker model is no longer configured.")?;
        let alias = format!("specialist-{}", index + 1);
        let label = named.get(index).map_or_else(
            || model.label.clone(),
            |profile| {
                personas.insert(alias.clone(), persona(profile));
                profile.name.clone()
            },
        );
        specs.push(format!("{alias}={id}"));
        specialists.push(Specialist {
            alias,
            label,
            announcement_agent: named.get(index).map(AnnouncementAgent::from),
            report: None,
            phase: SpecialistPhase::Available,
        });
    }
    Ok((specialists, specs, personas))
}

impl Jobs {
    pub(super) fn handle(
        &self,
        command: Command,
        models: &[ModelPreset],
        manager: &str,
        workers: &[String],
        agents: NamedAgents,
    ) -> String {
        match command {
            Command::Start(goal) => {
                if goal.trim().is_empty() {
                    return "Say start a swarm project to, followed by the goal.".into();
                }
                match self.start(goal, models, manager, workers, agents, Origin::Voice) {
                    Ok(_) => {
                        "I started the swarm project. You can keep talking while it works.".into()
                    }
                    Err(error) => error.to_string(),
                }
            }
            Command::Status => {
                let mut session = self.shared.session.lock().expect("swarm project lock");
                session.job.as_mut().map_or_else(
                    || "There is no swarm project yet.".into(),
                    |job| job.acknowledge(Instant::now()),
                )
            }
            Command::Cancel => {
                if self
                    .project()
                    .is_some_and(|project| self.cancel_project(project.id))
                {
                    "I cancelled the swarm project.".into()
                } else {
                    "There is no running swarm project.".into()
                }
            }
            Command::Report => self.report(false),
            Command::ContinueReport => self.report(true),
            Command::ReadAgentReport(name) => {
                let mut session = self.shared.session.lock().expect("swarm project lock");
                session
                    .job
                    .as_mut()
                    .and_then(|job| job.replay_agent_report(&name))
                    .unwrap_or_else(|| {
                        "There is no finished report from that agent in the current swarm.".into()
                    })
            }
        }
    }

    pub(crate) fn start_text(
        &self,
        goal: String,
        models: &[ModelPreset],
        manager: &str,
        workers: &[String],
    ) -> Result<u64> {
        self.start(
            goal,
            models,
            manager,
            workers,
            NamedAgents::default(),
            Origin::Text,
        )
    }

    pub(crate) fn start_guarded(
        &self,
        command: PermissionCommand,
        models: &[ModelPreset],
        roster: SwarmRoster,
        permissions: Permissions,
        speak: bool,
    ) -> Result<u64> {
        let title = match &command {
            PermissionCommand::EditProject { targets, goal } => {
                ensure!(
                    goal.len() <= swarm::MAX_GOAL_BYTES,
                    "Describe a smaller edit."
                );
                format!("Edit {} project file(s)", targets.len())
            }
            PermissionCommand::RunProjectTests => "Run project tests".into(),
            PermissionCommand::RunCargoTests => "Run Cargo tests".into(),
            PermissionCommand::PublishSwarmChanges => "Publish swarm changes".into(),
            PermissionCommand::ReadyPullRequest(number) => {
                format!("Mark pull request #{number} ready")
            }
            PermissionCommand::MergePullRequest(number) => format!("Merge pull request #{number}"),
            PermissionCommand::RepairPullRequestCi(number) => {
                format!("Repair CI for pull request #{number}")
            }
            PermissionCommand::RerunPullRequestCi(number) => {
                format!("Rerun CI for pull request #{number}")
            }
            _ => anyhow::bail!("Choose an edit, test run, or publication action."),
        };
        let manager = models
            .iter()
            .find(|model| model.id == roster.manager)
            .context("Choose a project manager in the Swarm menu.")?
            .label
            .clone();
        let runtime =
            tokio::runtime::Handle::try_current().context("The assistant is not running.")?;
        let mut session = self.shared.session.lock().expect("swarm project lock");
        let id = next_project_id(&session)?;
        let project = RunningProject {
            shared: Arc::downgrade(&self.shared),
            id,
        };
        let models = models.to_vec();
        let task = runtime.spawn(async move {
            let result = async {
                match command {
                    PermissionCommand::EditProject { targets, goal } => {
                        let source = permissions.capture_edit(targets).await?;
                        let proposal = swarm_edits::propose(
                            &models,
                            &roster.manager,
                            &roster.workers,
                            &goal,
                            source.files.clone(),
                            source.guidance.as_deref(),
                        )
                        .await?;
                        project.update(|job| job.activity = Activity::ProjectReview);
                        Ok(permissions.review_edit(source, proposal).await?.report)
                    }
                    PermissionCommand::RunProjectTests => {
                        project.update(|job| job.activity = Activity::ProjectReview);
                        Ok(permissions.review_tests(TestSuite::Python).await?.report)
                    }
                    PermissionCommand::RunCargoTests => {
                        run_cargo_repair(&project, &permissions, &models, &roster).await
                    }
                    PermissionCommand::PublishSwarmChanges => {
                        Ok(run_publication(&project, &permissions, None).await)
                    }
                    PermissionCommand::ReadyPullRequest(number) => {
                        run_pull_request_action(
                            &project,
                            &permissions,
                            LifecycleKind::Ready,
                            number,
                        )
                        .await
                    }
                    PermissionCommand::MergePullRequest(number) => {
                        run_pull_request_action(
                            &project,
                            &permissions,
                            LifecycleKind::Merge,
                            number,
                        )
                        .await
                    }
                    PermissionCommand::RepairPullRequestCi(number) => {
                        repair_ci(&project, &permissions, &models, &roster, number).await
                    }
                    PermissionCommand::RerunPullRequestCi(number) => {
                        restart_ci(&project, &permissions, number, empty_report()).await
                    }
                    _ => unreachable!("checked project command"),
                }
            }
            .await;
            let result = result.unwrap_or_else(|error| ProjectResult {
                summary: "The project action stopped. Open the Swarm panel for details.".into(),
                output: format!("{error:#}"),
                succeeded: false,
            });
            project.update(|job| job.activity = Activity::ProjectFinished(Arc::new(result)));
        });
        let origin = if speak { Origin::Voice } else { Origin::Text };
        let job = Job::new(id, title, origin, manager, Vec::new(), task);
        self.shared.publish(&job);
        session.latest_id = id;
        session.job = Some(job);
        Ok(id)
    }

    fn start(
        &self,
        goal: String,
        models: &[ModelPreset],
        manager: &str,
        workers: &[String],
        agents: NamedAgents,
        origin: Origin,
    ) -> Result<u64> {
        let goal = goal.trim();
        ensure!(!goal.is_empty(), "Give the swarm a project goal.");
        ensure!(
            goal.len() <= swarm::MAX_GOAL_BYTES,
            "The swarm goal is too long. Try a shorter description of the project."
        );
        const ROSTER_MESSAGE: &str =
            "Choose a project manager and at least one worker in the Swarm menu.";
        let NamedAgents {
            manager: manager_profile,
            workers: named_workers,
            plan,
        } = agents;
        let manager = manager_profile
            .as_ref()
            .map_or(manager, |profile| &profile.model_id);
        let manager = models
            .iter()
            .find(|model| model.id == manager)
            .context(ROSTER_MESSAGE)?
            .clone();
        let manager_label = manager_profile
            .as_ref()
            .map_or(&manager.label, |profile| &profile.name)
            .clone();
        let manager_agent = manager_profile.as_ref().map(AnnouncementAgent::from);
        let (specialists, worker_specs, worker_personas) = if plan.is_some() {
            (Vec::new(), Vec::new(), Default::default())
        } else {
            worker_roster(models, workers, &named_workers)?
        };

        let runtime =
            tokio::runtime::Handle::try_current().context("The assistant is not running.")?;
        let mut session = self.shared.session.lock().expect("swarm project lock");
        let id = next_project_id(&session)?;
        let models = models.to_vec();
        let goal_for_job = goal.to_owned();
        let project = RunningProject {
            shared: Arc::downgrade(&self.shared),
            id,
        };
        let task = runtime.spawn(async move {
            let result = async {
                let (worker_specs, worker_personas) = if let Some((profiles, permissions)) = plan {
                    let proposed = AgentPlan::recommend(profiles, &models, &manager, manager_profile.as_ref(), &goal_for_job).await?;
                    project.update(|job| job.activity = Activity::AgentReview);
                    let roster = permissions.review_agents(proposed).await?;
                    let (specialists, specs, personas) = worker_roster(&models, &[], &roster)?;
                    project.update(move |job| job.specialists = specialists);
                    (specs, personas)
                } else {
                    (worker_specs, worker_personas)
                };
                let args = SwarmArgs {
                    goal: goal_for_job,
                    manager: manager.id,
                    worker: worker_specs,
                    report: None,
                };
                swarm::execute_with_personas(&models, args, swarm::Personas {
                    manager: manager_profile.as_ref().map(persona),
                    workers: worker_personas,
                }, |progress| project.update(|job| job.progress(progress))).await
            }.await;
            let activity = match result {
                Ok(report) => {
                    let outcome = report.outcome();
                    match report.synthesis {
                        Some(answer) => Activity::Ready(Arc::new(Completed {
                            text: answer.text,
                            outcome,
                        })),
                        None => {
                            tracing::warn!(reason = ?report.synthesis_error, "swarm synthesis failed");
                            Activity::Failed
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "swarm project failed");
                    Activity::ProjectFinished(Arc::new(ProjectResult {
                        summary: "The swarm project stopped. Open Swarm for details.".into(),
                        output: format!("{error:#}"),
                        succeeded: false,
                    }))
                }
            };
            project.update(|job| job.finish_text_project(activity));
        });
        let mut job = Job::new(
            id,
            goal.to_owned(),
            origin,
            manager_label,
            specialists,
            task,
        );
        job.manager_agent = manager_agent;
        self.shared.publish(&job);
        session.latest_id = id;
        session.job = Some(job);
        Ok(id)
    }

    /// The same immutable snapshot is returned until project content changes.
    pub(crate) fn project(&self) -> Option<Arc<SwarmProject>> {
        self.shared.projects.borrow().clone()
    }

    /// Consumers should clone the current snapshot and release the watch
    /// borrow before calling an operation that can publish another snapshot.
    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<Arc<SwarmProject>>> {
        self.shared.projects.subscribe()
    }

    pub(crate) fn cancel_project(&self, id: u64) -> bool {
        let mut session = self.shared.session.lock().expect("swarm project lock");
        let Some(job) = session.job.as_mut().filter(|job| job.id == id) else {
            return false;
        };
        if job.activity.running() {
            job.activity = Activity::Cancelled;
            job.task.abort();
        } else if job.announcements.is_empty() && job.replay.is_none() {
            return false;
        }
        job.announcements.clear();
        job.replay = None;
        job.announcements_cancelled = true;
        self.shared.publish(job);
        true
    }

    #[cfg(test)]
    fn take_announcement(&self) -> Option<Announcement> {
        self.take_announcement_at(Instant::now())
    }

    pub(super) fn peek_announcement(&self) -> Option<Announcement> {
        let session = self.shared.session.lock().expect("swarm project lock");
        session.job.as_ref()?.next_announcement(Instant::now())
    }

    pub(super) fn take_if_current(&self, expected: &Announcement) -> Option<Announcement> {
        self.consume_announcement(Instant::now(), Some(expected))
    }

    pub(super) fn announcement_project(&self) -> Option<u64> {
        let session = self.shared.session.lock().expect("swarm project lock");
        session
            .job
            .as_ref()
            .filter(|job| job.origin == Origin::Voice && !job.announcements_cancelled)
            .map(|job| job.id)
    }

    pub(super) fn is_current_project(&self, project_id: u64) -> bool {
        self.announcement_project() == Some(project_id)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.project().is_some_and(|project| project.running)
    }

    pub(super) fn completed_models(&self) -> Option<serde_json::Value> {
        self.model_outcome(None)
    }

    pub(super) fn completed_models_for(&self, project_id: u64) -> Option<serde_json::Value> {
        self.model_outcome(Some(project_id))
    }

    fn model_outcome(&self, expected: Option<u64>) -> Option<serde_json::Value> {
        let session = self.shared.session.lock().expect("swarm project lock");
        let job = session
            .job
            .as_ref()
            .filter(|job| expected.is_none_or(|id| job.id == id))?;
        match &job.activity {
            Activity::Ready(report) => Some(report.outcome.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    fn take_announcement_at(&self, now: Instant) -> Option<Announcement> {
        self.consume_announcement(now, None)
    }

    fn consume_announcement(
        &self,
        now: Instant,
        expected: Option<&Announcement>,
    ) -> Option<Announcement> {
        let mut session = self.shared.session.lock().expect("swarm project lock");
        let job = session.job.as_mut()?;
        let next = job.next_announcement(now)?;
        if expected.is_some_and(|expected| expected != &next) {
            return None;
        }
        if job.replay.take().is_none() && job.announcements.pop_front().is_none() {
            job.announced = job.activity.clone();
            job.next_progress = now + UPDATE_INTERVAL;
            job.announcement_sequence += 1;
        }
        Some(next)
    }

    fn report(&self, resume: bool) -> String {
        let mut session = self.shared.session.lock().expect("swarm project lock");
        let Some(job) = &mut session.job else {
            return "There is no swarm report to read yet.".into();
        };
        let Activity::Ready(report) = &job.activity else {
            return job.acknowledge(Instant::now());
        };
        if !resume {
            job.report_word = 0;
        }
        let (mut page, next_word) = spoken_page(&report.text, job.report_word, PAGE_WORDS);
        let more = !spoken_page(&report.text, next_word, 1).0.is_empty();
        job.report_word = next_word;
        job.announced = job.activity.clone();
        job.announcements
            .retain(|announcement| announcement.kind != AnnouncementKind::ManagerSynthesis);
        if page.is_empty() {
            return "There is no more of the swarm report to read.".into();
        }
        if more {
            page.push_str(" Say continue the swarm report for the next part.");
        }
        page
    }
}

fn agent_name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('’', "'")
        .to_lowercase()
}

/// Keep model-generated announcements brief and omit lines with links or code
/// formatting. The full report stays visible in Swarm.
fn announcement_excerpt(text: &str, limit: usize) -> String {
    const NON_PROSE_STARTS: &[&str] = &[
        "$ ", ">>> ", "fn ", "pub ", "let ", "const ", "import ", "def ", "class ", "sudo ",
        "cargo ", "git ", "pip ", "npm ", "curl ", "https:", "http:", "mailto:",
    ];
    let mut fenced = false;
    let mut lines = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if fenced
            || line.starts_with("    ")
            || line.starts_with('\t')
            || trimmed.contains(['`', '{', '}', '<', '>'])
            || trimmed.contains("](")
            || trimmed.contains("://")
            || trimmed.ends_with(';')
            || NON_PROSE_STARTS
                .iter()
                .any(|&prefix| trimmed.starts_with(prefix))
            || lower.split_whitespace().any(|word| {
                let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.');
                word.starts_with("www.")
                    || [".com", ".org", ".net", ".edu", ".gov", ".dev", ".io"]
                        .iter()
                        .any(|&suffix| word.trim_end_matches('.').ends_with(suffix))
            })
        {
            continue;
        }
        lines.push_str(trimmed);
        lines.push('\n');
    }
    spoken_page(&lines, 0, limit).0
}

/// Flatten prose and lists for speech, skipping fenced code and bare links.
/// The cursor counts spoken words, so repeated report requests can page safely.
fn spoken_page(text: &str, offset: usize, limit: usize) -> (String, usize) {
    let mut fence = false;
    let mut speech = String::new();
    let mut seen = 0;
    for line in text.lines().map(str::trim) {
        if line.starts_with("```") || line.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let line = line.trim_start_matches('#').trim_start();
        let line = ["- ", "* ", "> "]
            .iter()
            .find_map(|&marker| line.strip_prefix(marker))
            .unwrap_or(line);
        let before_line = speech.len();
        for word in line.split_whitespace() {
            let word = word.split_once("](").map_or(word, |(label, _)| label);
            let word = word.trim_matches(['*', '_', '`', '|', '[', ']']);
            if word.is_empty()
                || word.len() > 80
                || word.starts_with("https://")
                || word.starts_with("http://")
            {
                continue;
            }
            if seen >= offset {
                if seen - offset == limit {
                    return finish_page(speech, seen);
                }
                if !speech.is_empty() {
                    speech.push(' ');
                }
                speech.push_str(word);
            }
            seen += 1;
        }
        if speech.len() > before_line && !speech.ends_with(['.', '?', '!', ':', ',']) {
            speech.push('.');
        }
    }
    finish_page(speech, seen)
}

fn finish_page(mut speech: String, words: usize) -> (String, usize) {
    if !speech.is_empty() && !speech.ends_with(['.', '?', '!']) {
        speech.push('.');
    }
    (speech, words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_swarm_commands_are_routed() {
        assert_eq!(
            recognize("Please ask the project manager to Draft a Seed Plan."),
            Some(Command::Start("Draft a Seed Plan.".into()))
        );
        assert_eq!(
            recognize("Start a swarm project: read and compare two drafts"),
            Some(Command::Start("read and compare two drafts".into()))
        );
        assert_eq!(
            recognize("START A SWARM PROJECTED PLAN AN INDOOR SEED GARDEN"),
            Some(Command::Start("PLAN AN INDOOR SEED GARDEN".into()))
        );
        assert_eq!(
            recognize("Start a swarm project."),
            Some(Command::Start(String::new()))
        );
        assert_eq!(recognize("Swarm status, please?"), Some(Command::Status));
        assert_eq!(recognize("Cancel the swarm."), Some(Command::Cancel));
        assert_eq!(recognize("Read the swarm report."), Some(Command::Report));
        assert_eq!(
            recognize("Please read agent Cass report."),
            Some(Command::ReadAgentReport("cass".into()))
        );
        assert_eq!(
            recognize("Play agent number two report."),
            Some(Command::ReadAgentReport("number two".into()))
        );
        assert_eq!(
            recognize("Continue the swarm report."),
            Some(Command::ContinueReport)
        );
        assert_eq!(
            recognize("Why would a neighbor ask the project manager to leave?"),
            None
        );
        assert_eq!(
            recognize("Start a swarm project tomorrow about seedlings"),
            None
        );
        assert_eq!(recognize("Swarm statuses are different."), None);
    }

    fn fixture_job(jobs: &Jobs, origin: Origin) -> u64 {
        let mut session = jobs.shared.session.lock().unwrap();
        let id = session.latest_id + 1;
        let specialists = [(1, "qwen-fast"), (2, "inkling")]
            .into_iter()
            .map(|(index, model)| Specialist {
                alias: format!("specialist-{index}"),
                label: model.into(),
                announcement_agent: None,
                report: None,
                phase: SpecialistPhase::Available,
            })
            .collect();
        let task = tokio::spawn(std::future::pending());
        let job = Job::new(
            id,
            "Plan a seed station".into(),
            origin,
            "Inkling".into(),
            specialists,
            task,
        );
        jobs.shared.publish(&job);
        session.latest_id = id;
        session.job = Some(job);
        id
    }

    fn finish_fixture(jobs: &Jobs, id: u64) {
        assert!(jobs
            .shared
            .update(id, |job| job.finish_text_project(Activity::Ready(
                Arc::new(Completed {
                    text: "Use clean trays.".into(),
                    outcome: serde_json::json!({
                        "manager":"inkling",
                        "workers":[{"model":"qwen-fast","success":true}]
                    }),
                })
            ))));
    }

    fn voice_profile(name: &str, reference: &str) -> AnnouncementAgent {
        AnnouncementAgent::from(&Profile {
            id: format!("stored-{name}"),
            name: name.into(),
            personality: "Clear, concise prose.".into(),
            model_id: "qwen-fast".into(),
            voice_reference: Some(reference.into()),
        })
    }

    #[tokio::test]
    async fn named_team_announces_each_worker_then_the_manager_and_can_replay_one() {
        let jobs = Jobs::default();
        let id = fixture_job(&jobs, Origin::Voice);
        let manager = voice_profile("Juniper", "juniper.wav");
        let worker = voice_profile("Cass", "cass.wav");
        assert!(jobs.shared.update(id, |job| {
            job.manager_agent = Some(manager.clone());
            job.specialists[0].announcement_agent = Some(worker.clone());
            job.progress(Progress::Planning("Untrusted label"));
            job.progress(Progress::Assigned(&["specialist-1", "specialist-2"]));
            job.progress(Progress::WorkerStarted { id: "specialist-1", name: "Another label" });
            job.progress(Progress::WorkerStarted { id: "specialist-2", name: "Another label" });
            job.progress(Progress::WorkerDone {
                id: "specialist-1", name: "Another label", success: true,
                output: Some("Read https://example.com.\nUse clean trays.\n```rust\nfn hidden() {}\n```\nRun `secret()`."),
            });
            job.progress(Progress::WorkerDone {
                id: "specialist-2", name: "Another label", success: false,
                output: Some("Private diagnostic"),
            });
            job.progress(Progress::Synthesizing("Another label"));
        }));
        finish_fixture(&jobs, id);
        let first = jobs.peek_announcement().unwrap();
        assert_eq!(jobs.peek_announcement().as_ref(), Some(&first));
        assert_eq!(first.agent.as_ref(), Some(&manager));
        assert_eq!(jobs.take_if_current(&first), Some(first.clone()));
        assert!(jobs.take_if_current(&first).is_none());
        let announcements: Vec<_> = std::iter::from_fn(|| jobs.take_announcement()).collect();
        assert_eq!(
            announcements
                .iter()
                .map(|announcement| announcement.kind)
                .collect::<Vec<_>>(),
            [
                AnnouncementKind::WorkerProgress,
                AnnouncementKind::WorkerProgress,
                AnnouncementKind::WorkerResult,
                AnnouncementKind::WorkerFailure,
                AnnouncementKind::ManagerProgress,
                AnnouncementKind::ManagerSynthesis,
            ]
        );
        assert_eq!(announcements[0].agent.as_ref(), Some(&worker));
        assert!(announcements[1].agent.is_none());
        assert_eq!(announcements[2].agent.as_ref(), Some(&worker));
        assert_eq!(announcements[2].text, "Cass here. Use clean trays.");
        assert_eq!(
            announcements[3].text,
            "Specialist 2 here. I couldn’t finish my assignment."
        );
        assert_eq!(announcements[5].agent.as_ref(), Some(&manager));
        assert!(announcements[5].text.contains("Use clean trays."));
        assert!(jobs.completed_models_for(id + 1).is_none());

        assert_eq!(
            jobs.handle(
                Command::ReadAgentReport("cass".into()),
                &[],
                "",
                &[],
                NamedAgents::default()
            ),
            "I’ll play the report from Cass."
        );
        let replay = jobs.take_announcement().unwrap();
        assert_eq!(replay.agent.as_ref(), Some(&worker));
        assert_eq!(replay.text, announcements[2].text);
        assert_eq!(
            jobs.handle(
                Command::ReadAgentReport(worker.id.clone()),
                &[],
                "",
                &[],
                NamedAgents::default()
            ),
            "I’ll play the report from Cass."
        );
        let replay_by_id = jobs.take_announcement().unwrap();
        assert_eq!(replay_by_id.agent.as_ref(), Some(&worker));
        assert_eq!(replay_by_id.text, replay.text);
        assert!(jobs.take_announcement().is_none());
    }

    #[tokio::test]
    async fn cancellation_and_replacement_discard_pending_agent_announcements() {
        let jobs = Jobs::default();
        let original = fixture_job(&jobs, Origin::Voice);
        assert!(jobs.shared.update(original, |job| {
            job.manager_agent = Some(voice_profile("Juniper", "juniper.wav"));
            job.progress(Progress::Planning("Juniper"));
        }));
        let pending = jobs.peek_announcement().unwrap();
        assert_eq!(jobs.announcement_project(), Some(original));
        assert!(jobs.cancel_project(original));
        assert!(!jobs.is_current_project(original));
        assert!(jobs.take_if_current(&pending).is_none());
        assert!(jobs.take_announcement().is_none());

        let replacement = fixture_job(&jobs, Origin::Voice);
        assert!(jobs.shared.update(replacement, |job| {
            job.manager_agent = Some(voice_profile("Cass", "cass.wav"));
            job.progress(Progress::Planning("Cass"));
        }));
        assert!(jobs.take_if_current(&pending).is_none());
        let next = jobs.take_announcement().unwrap();
        assert_eq!(next.project_id, replacement);
        assert_eq!(next.agent.unwrap().name, "Cass");
    }

    #[tokio::test]
    async fn progress_coalesces_and_the_final_report_bypasses_the_rate_limit() {
        let jobs = Jobs::default();
        let id = fixture_job(&jobs, Origin::Voice);
        let after_delay = jobs
            .shared
            .session
            .lock()
            .unwrap()
            .job
            .as_ref()
            .unwrap()
            .next_progress;
        let mut observer = jobs.subscribe();
        let initial = jobs.project().unwrap();
        assert!(Arc::ptr_eq(&initial, &jobs.project().unwrap()));
        assert!(initial.output.contains("qwen-fast  ·  Available"));
        assert!(jobs.shared.update(id, |job| job
            .progress(Progress::Assigned(&["specialist-1", "specialist-2"]))));
        assert!(jobs
            .shared
            .update(id, |job| job.progress(Progress::WorkerStarted {
                id: "specialist-1",
                name: "specialist-1"
            })));
        observer.changed().await.unwrap();
        let snapshot = observer.borrow_and_update().clone().unwrap();
        assert!(snapshot.output.contains("qwen-fast  ·  Working"));
        assert!(snapshot.output.contains("inkling  ·  Assigned"));

        assert!(jobs
            .shared
            .update(id, |job| job.progress(Progress::WorkerDone {
                id: "specialist-1",
                name: "specialist-1",
                success: true,
                output: Some("A reply.")
            })));
        assert!(jobs
            .take_announcement_at(after_delay - FIRST_UPDATE)
            .is_none());
        assert_eq!(
            jobs.take_announcement_at(after_delay)
                .as_ref()
                .map(|announcement| announcement.text.as_str()),
            Some("1 of 2 specialist tasks are complete.")
        );
        assert!(jobs
            .shared
            .update(id, |job| job.progress(Progress::Synthesizing("Inkling"))));
        assert!(jobs.take_announcement_at(after_delay).is_none());
        finish_fixture(&jobs, id);
        assert_eq!(
            jobs.take_announcement_at(after_delay)
                .as_ref()
                .map(|announcement| announcement.text.as_str()),
            Some("The swarm report is ready. Use clean trays.")
        );
        assert!(jobs.take_announcement_at(after_delay).is_none());
        assert_eq!(jobs.completed_models().unwrap()["manager"], "inkling");
    }

    #[tokio::test]
    async fn clones_share_one_running_project_and_stale_cancellation_cannot_stop_a_replacement() {
        let jobs = Jobs::default();
        let copy = jobs.clone();
        let other = Jobs::default();
        let model = ModelPreset {
            id: "qwen-fast".into(),
            label: "Qwen Fast".into(),
            endpoint: "http://127.0.0.1:1".into(),
            format: crate::config::ModelFormat::ChatMl,
            weights: None,
            server: None,
        };
        let models = [model];
        let workers = ["qwen-fast".into()];
        let first = jobs
            .start_text("Plan shelves.".into(), &models, "qwen-fast", &workers)
            .unwrap();
        assert_eq!(jobs.project().unwrap().id, first);
        assert_eq!(
            copy.handle(Command::Status, &[], "", &[], NamedAgents::default()),
            "The project manager is planning the work."
        );
        assert_eq!(
            other.handle(Command::Status, &[], "", &[], NamedAgents::default()),
            "There is no swarm project yet."
        );
        assert!(copy
            .start_text("Make a list.".into(), &models, "qwen-fast", &workers)
            .is_err());
        assert!(copy.cancel_project(first));
        assert!(jobs.take_announcement().is_none());
        assert_eq!(
            jobs.handle(Command::Status, &[], "", &[], NamedAgents::default()),
            "The swarm project was cancelled."
        );
        assert!(!jobs.project().unwrap().succeeded);

        let second = copy
            .start_text("Make a list.".into(), &models, "qwen-fast", &workers)
            .unwrap();
        assert_ne!(first, second);
        assert!(!jobs.cancel_project(first));
        assert!(!jobs
            .shared
            .update(first, |job| job.activity = Activity::Failed));
        assert!(jobs.is_running());
        assert_eq!(jobs.project().unwrap().id, second);
        assert_eq!(
            jobs.handle(Command::Cancel, &[], "", &[], NamedAgents::default()),
            "I cancelled the swarm project."
        );
        assert!(!copy.is_running());
    }

    #[tokio::test]
    async fn a_typed_report_is_visible_to_voice_without_speaking_unsolicited() {
        let jobs = Jobs::default();
        let copy = jobs.clone();
        let id = fixture_job(&copy, Origin::Text);
        assert!(copy.shared.update(id, |job| job
            .progress(Progress::Assigned(&["specialist-1"]))));
        let later = Instant::now() + UPDATE_INTERVAL;
        assert!(jobs.take_announcement_at(later).is_none());
        finish_fixture(&copy, id);
        assert!(jobs.take_announcement_at(later).is_none());
        assert!(copy.project().unwrap().succeeded);
        assert_eq!(copy.project().unwrap().output, "Use clean trays.");
        assert_eq!(
            jobs.handle(Command::Report, &[], "", &[], NamedAgents::default()),
            "Use clean trays."
        );
    }

    #[test]
    fn report_paging_skips_code_and_bare_urls_without_skipping_prose() {
        let result = "### Materials\n- **Clean** trays\n```text\nignore this block\n```\nCheck [light](https://example.invalid/light) and water. https://example.invalid/";
        assert_eq!(
            spoken_page(result, 0, 3),
            ("Materials. Clean trays.".into(), 3)
        );
        assert_eq!(
            spoken_page(result, 3, 10),
            ("Check light and water.".into(), 7)
        );
    }
}
