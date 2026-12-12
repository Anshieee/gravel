//! Touch-first `eframe`/`egui` UI.
//!
//! One portable screen flow drives every platform:
//! Connection/Profile → Projects → Threads (per project, or all) → Thread
//! transcript, with a New-task draft (project / environment / branch
//! pickers, provider+model, prompt) reachable from Projects/Threads.
//! Layout is a single column with large touch targets; there is no
//! hover-only or keyboard-only path to any action.
//!
//! # Concurrency / backpressure
//!
//! The egui thread only renders and collects intents. All network work
//! runs on a Tokio runtime owned by the app and reports back over a
//! *bounded* [`std::sync::mpsc::sync_channel`] (capacity 32). Every
//! request kind is single-flight via a pending-key set, polling is
//! interval-gated, and a generation counter discards results from a
//! superseded connection. A slow server therefore cannot pile up
//! duplicate work, and the UI thread never waits on the network.

use std::{
    collections::HashSet,
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText};
use reqwest::{Client, Url};

use crate::{
    AddedProject, AgentActivityAggregateView, ApiError, AwarenessDeliveryView, AwarenessDeviceRecord,
    BranchDestination, BrowseEntry, CommentsPageView, CreatedNewProject,
    DeviceListingView, EpubChapterView, HostResourcesView, ProcessDiagnosticsView,
    CreatedIssueView, CreatedTask, FileEntryView, ForgeInfoView, IssueCommentView, IssueDetailView,
    IssuePageView,
    IssueSummaryView, ListsData, MobileConfig, NewThreadRequest, PairResponse, Project, RunDiffView,
    ProjectBranches, ProviderInfo, PullRequestView, RepositoryLookup, ServerConfigSummary,
    KeybindingView, PrActivityView, PrLabelCandidateView, PrReviewerCandidateView,
    PullRequestDetailView, ShortcutView,
    PullRequestRefView, ScheduleView, SessionStore, Snapshot, SourceProviderInfo,
    TerminalCommand,
    TelemetryHistoryView, TerminalSessionView, TerminalStreamEvent, Thread, ThreadFilesView,
    ThreadGitView, TrackerAvailability, TrackerProbe, WorkflowDefinitionsView, ZipEntryView,
    WorkflowQuestionView, WorkflowRunDetailView, WorkflowRunSummaryView,
    access_allows_mutation, add_local_project, agent_awareness_device_id, browse_directory_path,
    browse_filter_for_path, build_agent_awareness_registration, build_new_thread_request,
    cancel_thread, clean_issue_scope, clean_new_project_name, comment_issue, create_issue,
    remove_queued_prompt, send_prompt_with_text_attachments, start_queued_prompt,
    validate_text_attachment,
    set_issue_state, split_issue_list_field, update_issue,
    close_device, decode_image_rgba, decode_png_rgba, device_action, device_screenshot,
    extract_zip_entry, fetch_devices, fetch_file_bytes, image_kind_for_path, is_epub_path,
    is_zip_path, key_payload, parse_epub, parse_zip_entries, unsupported_preview_note,
    open_device, tap_payload, text_payload, update_thread_settings,
    clone_and_register_project, clone_destination_path, create_new_project, create_task,
    decide_approval, discover_source_control, fetch_archived_threads, fetch_folder_browse,
    fetch_agent_awareness_activity, fetch_agent_awareness_deliveries, fetch_agent_awareness_devices,
    fetch_host_resources, fetch_issue_detail, fetch_issue_trackers, fetch_keybindings, fetch_lists,
    fetch_resource_telemetry_history,
    fetch_new_projects_root, fetch_process_diagnostics,
    fetch_older_issue_comments, fetch_project_branches, fetch_scope_issues,
    fetch_server_config_summary, fetch_snapshot, fetch_thread_files, fetch_thread_forge,
    fetch_run_diff, fetch_schedules, fetch_terminal_session_for, fetch_terminal_sessions,
    fetch_pull_request_activity, fetch_pull_request_detail, fetch_pull_request_label_candidates,
    fetch_pull_request_reviewer_candidates, fetch_thread_git_with_whitespace, fetch_thread_image,
    fetch_thread_pull_requests, fetch_threads, fetch_tracker_probe, post_pull_request_comment,
    pr_repository_from_url,
    reply_pull_request_thread, request_pull_request_reviewers, set_pull_request_labels,
    split_unified_diff, submit_pull_request_review, update_pull_request_comment,
    stream_terminal_events, terminal_display_lines,
    answer_workflow_question, cancel_workflow_run, fetch_workflow_definitions, fetch_workflow_questions,
    fetch_workflow_run, fetch_workflow_runs, filter_branches, filter_projects, get_clone_directory_name,
    resume_workflow_run, start_workflow_run,
    issue_state_filter_label, lookup_repository, models_for_provider, new_project_slug,
    normalize_clone_url, normalize_terminal_input, path_parent, redeem_pairing,
    register_agent_awareness_device, resolve_add_project_path, restore_run_checkpoint,
    send_prompt, set_thread_archived, stop_schedule, terminal_action_for, terminal_can_operate,
    terminal_status_label, thread_id_from_deep_link, tracker_label,
    unregister_agent_awareness_device, usage_counts,
    validate_branch_name, validate_prompt, validate_repository_input, validate_server_url,
    update_language_setting, visible_folder_entries,
};

const CHANNEL_CAPACITY: usize = 32;
const POLL_RUNNING: Duration = Duration::from_secs(2);
const POLL_IDLE: Duration = Duration::from_secs(5);
const POLL_THREADS: Duration = Duration::from_secs(10);
const POLL_TERMINAL_RUNNING: Duration = Duration::from_secs(1);
const POLL_TERMINAL_IDLE: Duration = Duration::from_secs(2);

/// Which PR mutation a `Msg::PrMutation` answers (draft clearing +
/// notice wording on success).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrMutationKind {
    CommentPost,
    CommentUpdate,
    ThreadReply,
    SubmitReview,
    SetLabel,
    RequestReviewer,
}

/// Which issue mutation a `Msg::IssueMutated` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueMutationKind {
    Comment,
    Update,
    SetState,
}

/// Which candidate picker (labels / reviewers) the PR detail shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrPicker {
    Labels,
    Reviewers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Connection,
    Projects,
    Threads(Option<i64>), // None = all projects
    Thread(i64),
    // New-task flow (upstream `NewTaskRouteScreen` +
    // `NewTaskContextPickerScreens`): draft compose, then the project and
    // branch pickers pushed from it, plus the (single-environment) picker.
    NewTask,
    NewTaskProjects,
    NewTaskBranches,
    NewTaskEnvironment,
    // Add-project flow (upstream `AddProject*` screens): source chooser,
    // then new-project / local-folder / repository / clone-destination.
    AddProject,
    AddProjectNew,
    AddProjectLocal,
    AddProjectRepository,
    AddProjectDestination,
    // Issues inbox/detail (upstream `IssuesScreen` + `IssueRouteScreen`):
    // tracker/scope discovery, one scope's listing, then a read-only
    // issue. The selected kind/scope/key live on the app (see below) so
    // this enum stays `Copy` like every other screen.
    Issues,
    IssueList,
    IssueDetail,
    IssueCreate,
    // Archived threads / usage / workflows / settings root (upstream
    // archive, usage and workflow screens + the settings stack's
    // reachable subset on this client).
    ArchivedThreads,
    Usage,
    Workflows,
    WorkflowRun,
    ScheduledTasks,
    MobileSettings,
    Appearance,
    KeyboardShortcuts,
    ClientStorage,
    // Per-thread auxiliary screens reached from the thread header:
    // diff review, file browser, one-shot terminal, pull requests.
    ThreadDiff(i64),
    ThreadFiles(i64),
    ThreadTerminal(i64),
    ThreadPullRequests(i64),
    PullRequestDetail(i64),
    ThreadDevices(i64),
    ThreadSettings(i64),
    ThreadRunDiff { thread_id: i64, run_id: i64 },
    Diagnostics,
    AgentAwareness,
    // Dev-only upstream `ComponentCatalogScreen`: a showcase of this
    // client's own widgets (no server state).
    ComponentCatalog,
}

/// What one agent-awareness command should do before reloading the
/// screen state (upstream mobile registers/unregisters its device with
/// the relay; here the local server inbox plays that role).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwarenessAction {
    Load,
    Register,
    Unregister,
}

struct AwarenessLoad {
    devices: Vec<AwarenessDeviceRecord>,
    deliveries: Vec<AwarenessDeliveryView>,
    activity: Option<AgentActivityAggregateView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenOrigin {
    /// Token loaded from app-private storage at startup.
    Saved,
    /// Token typed/pasted into the password field this session.
    Manual,
    /// Token minted by redeeming a pairing code.
    Paired,
}

enum Command {
    Connect {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Pair {
        origin: Url,
        code: String,
        access_request: Option<String>,
        generation: u64,
    },
    RefreshLists {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Threads {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Snapshot {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    Send {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        prompt: String,
        generation: u64,
    },
    QueueRemove {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        prompt_id: i64,
        generation: u64,
    },
    QueueStart {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    SendWithAttachments {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        prompt: String,
        attachments: Vec<(String, String)>,
        generation: u64,
    },
    Cancel {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    Approval {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        request_id: String,
        approved: bool,
        generation: u64,
    },
    CreateTask {
        origin: Url,
        token: Option<String>,
        request: NewThreadRequest,
        prompt: Option<String>,
        generation: u64,
    },
    Branches {
        origin: Url,
        token: Option<String>,
        project_id: i64,
        project_path: String,
        fallback_thread_id: Option<i64>,
        generation: u64,
    },
    AddLocalProject {
        origin: Url,
        token: Option<String>,
        raw_path: String,
        known_projects: Vec<Project>,
        generation: u64,
    },
    CreateNewProject {
        origin: Url,
        token: Option<String>,
        name: String,
        generation: u64,
    },
    CloneProject {
        origin: Url,
        token: Option<String>,
        remote_url: String,
        destination: String,
        known_projects: Vec<Project>,
        generation: u64,
    },
    LookupRepository {
        origin: Url,
        token: Option<String>,
        provider: String,
        repository: String,
        generation: u64,
    },
    DiscoverProviders {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    NewProjectsRoot {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    BrowseFolders {
        origin: Url,
        token: Option<String>,
        partial_path: String,
        generation: u64,
    },
    IssueTrackers {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    TrackerProbe {
        origin: Url,
        token: Option<String>,
        kind: String,
        generation: u64,
    },
    ScopeIssues {
        origin: Url,
        token: Option<String>,
        kind: String,
        scope: String,
        state: String,
        query: Option<String>,
        cursor: Option<String>,
        append: bool,
        generation: u64,
    },
    IssueDetail {
        origin: Url,
        token: Option<String>,
        kind: String,
        key: String,
        generation: u64,
    },
    IssueCreate {
        origin: Url,
        token: Option<String>,
        kind: String,
        scope: String,
        title: String,
        body: String,
        labels: Vec<String>,
        assignees: Vec<String>,
        generation: u64,
    },
    IssueComment {
        origin: Url,
        token: Option<String>,
        kind: String,
        scope: String,
        key: String,
        body: String,
        generation: u64,
    },
    IssueUpdate {
        origin: Url,
        token: Option<String>,
        kind: String,
        scope: String,
        key: String,
        title: Option<String>,
        body: Option<String>,
        labels: Option<Vec<String>>,
        assignees: Option<Vec<String>>,
        generation: u64,
    },
    IssueSetState {
        origin: Url,
        token: Option<String>,
        kind: String,
        scope: String,
        key: String,
        state: String,
        generation: u64,
    },
    OlderIssueComments {
        origin: Url,
        token: Option<String>,
        kind: String,
        key: String,
        cursor: String,
        generation: u64,
    },
    ArchivedThreads {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    RestoreThread {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        archived: bool,
        generation: u64,
    },
    ThreadGit {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        ignore_whitespace: bool,
        generation: u64,
    },
    ThreadFiles {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        path: String,
        file: bool,
        generation: u64,
    },
    ThreadImage {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        path: String,
        generation: u64,
    },
    ThreadFileBytes {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        path: String,
        generation: u64,
    },
    WorkflowDefinitions {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    WorkflowRuns {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    WorkflowQuestions {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    WorkflowRunDetail {
        origin: Url,
        token: Option<String>,
        run_id: String,
        generation: u64,
    },
    WorkflowRunStart {
        origin: Url,
        token: Option<String>,
        workflow: String,
        input: Option<serde_json::Value>,
        generation: u64,
    },
    WorkflowRunAnswer {
        origin: Url,
        token: Option<String>,
        run_id: String,
        name: String,
        choice: String,
        reason: Option<String>,
        generation: u64,
    },
    WorkflowRunResume {
        origin: Url,
        token: Option<String>,
        run_id: String,
        generation: u64,
    },
    WorkflowRunCancel {
        origin: Url,
        token: Option<String>,
        run_id: String,
        generation: u64,
    },
    UsageSummary {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Schedules {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    StopSchedule {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        schedule_id: i64,
        generation: u64,
    },
    TerminalSession {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        terminal_id: String,
        generation: u64,
    },
    TerminalSessions {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    TerminalAction {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        terminal_id: String,
        command: TerminalCommand,
        generation: u64,
    },
    TerminalStream {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        terminal_id: String,
        generation: u64,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    ThreadPullRequests {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        generation: u64,
    },
    PrDetailFetch {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        generation: u64,
    },
    PrActivityFetch {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        generation: u64,
    },
    PrCommentPost {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        body: String,
        generation: u64,
    },
    PrCommentUpdate {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        comment_id: String,
        kind: String,
        body: String,
        generation: u64,
    },
    PrThreadReply {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        thread_id: String,
        body: String,
        generation: u64,
    },
    PrSubmitReview {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        verdict: String,
        body: String,
        generation: u64,
    },
    PrLabelCandidates {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        generation: u64,
    },
    PrSetLabel {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        label: String,
        applied: bool,
        generation: u64,
    },
    PrReviewerCandidates {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        generation: u64,
    },
    PrRequestReviewer {
        origin: Url,
        token: Option<String>,
        reference: PullRequestRefView,
        reviewer_id: String,
        requested: bool,
        generation: u64,
    },
    Devices {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    DeviceOpen {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        device_id: String,
        platform: String,
        generation: u64,
    },
    DeviceClose {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        device_id: Option<String>,
        generation: u64,
    },
    DeviceAction {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        device_id: String,
        action: serde_json::Value,
        generation: u64,
    },
    DeviceFrame {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        device_id: String,
        generation: u64,
    },
    ThreadSettingsSave {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        title: String,
        provider: String,
        model: String,
        writable: bool,
        generation: u64,
    },
    RunDiff {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        run_id: i64,
        generation: u64,
    },
    RestoreRun {
        origin: Url,
        token: Option<String>,
        thread_id: i64,
        run_id: i64,
        generation: u64,
    },
    ServerConfig {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    RuntimeLimits {
        origin: Url,
        token: Option<String>,
        instance_id: String,
        generation: u64,
    },
    ThreadSearch {
        origin: Url,
        token: Option<String>,
        query: String,
        generation: u64,
    },
    UpdateLanguage {
        origin: Url,
        token: Option<String>,
        language: String,
        generation: u64,
    },
    Keybindings {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    TelemetryHistory {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    Diagnostics {
        origin: Url,
        token: Option<String>,
        generation: u64,
    },
    AgentAwareness {
        origin: Url,
        token: Option<String>,
        action: AwarenessAction,
        generation: u64,
    },
}

enum Msg {
    Connect {
        origin: Url,
        token: Option<String>,
        generation: u64,
        result: Result<ListsData, ApiError>,
    },
    Pair {
        origin: Url,
        generation: u64,
        /// `Some` once the code was redeemed (even if the follow-up list
        /// fetch failed — the minted token is still valid).
        paired: Option<PairResponse>,
        result: Result<ListsData, ApiError>,
    },
    Lists {
        generation: u64,
        result: Result<ListsData, ApiError>,
    },
    Threads {
        generation: u64,
        result: Result<Vec<Thread>, ApiError>,
    },
    Snapshot {
        thread_id: i64,
        generation: u64,
        result: Result<Snapshot, ApiError>,
    },
    Send {
        thread_id: i64,
        generation: u64,
        had_attachments: bool,
        result: Result<crate::AcceptedRun, ApiError>,
    },
    QueueRemoved {
        thread_id: i64,
        generation: u64,
        result: Result<(), ApiError>,
    },
    QueueStarted {
        thread_id: i64,
        generation: u64,
        result: Result<crate::AcceptedRun, ApiError>,
    },
    Cancel {
        thread_id: i64,
        generation: u64,
        result: Result<(), ApiError>,
    },
    Approval {
        thread_id: i64,
        request_id: String,
        generation: u64,
        result: Result<(), ApiError>,
    },
    CreateTask {
        generation: u64,
        result: Result<CreatedTask, ApiError>,
    },
    Branches {
        project_id: i64,
        generation: u64,
        result: Result<ProjectBranches, ApiError>,
    },
    AddLocalProject {
        generation: u64,
        result: Result<AddedProject, ApiError>,
    },
    CreateNewProject {
        generation: u64,
        result: Result<CreatedNewProject, ApiError>,
    },
    CloneProject {
        generation: u64,
        result: Result<Project, ApiError>,
    },
    LookupRepository {
        generation: u64,
        result: Result<RepositoryLookup, ApiError>,
    },
    DiscoverProviders {
        generation: u64,
        result: Result<Vec<SourceProviderInfo>, ApiError>,
    },
    NewProjectsRoot {
        generation: u64,
        result: Result<Option<String>, ApiError>,
    },
    BrowseFolders {
        partial_path: String,
        generation: u64,
        result: Result<crate::FolderBrowse, ApiError>,
    },
    IssueTrackers {
        generation: u64,
        result: Result<Vec<TrackerAvailability>, ApiError>,
    },
    TrackerProbe {
        kind: String,
        generation: u64,
        result: Result<TrackerProbe, ApiError>,
    },
    ScopeIssues {
        kind: String,
        scope: String,
        state: String,
        append: bool,
        generation: u64,
        result: Result<IssuePageView, ApiError>,
    },
    IssueDetail {
        kind: String,
        key: String,
        generation: u64,
        result: Result<IssueDetailView, ApiError>,
    },
    IssueCreated {
        generation: u64,
        result: Result<CreatedIssueView, ApiError>,
    },
    IssueMutated {
        kind: IssueMutationKind,
        generation: u64,
        result: Result<(), ApiError>,
    },
    OlderIssueComments {
        kind: String,
        key: String,
        generation: u64,
        result: Result<CommentsPageView, ApiError>,
    },
    ArchivedThreads {
        generation: u64,
        result: Result<Vec<Thread>, ApiError>,
    },
    RestoreThread {
        thread_id: i64,
        archived: bool,
        generation: u64,
        result: Result<Thread, ApiError>,
    },
    ThreadGit {
        thread_id: i64,
        ignore_whitespace: bool,
        generation: u64,
        result: Result<ThreadGitView, ApiError>,
    },
    ThreadFiles {
        thread_id: i64,
        path: String,
        file: bool,
        generation: u64,
        result: Result<ThreadFilesView, ApiError>,
    },
    ThreadImage {
        thread_id: i64,
        path: String,
        generation: u64,
        result: Result<(usize, usize, Vec<u8>), ApiError>,
    },
    ThreadFileBytes {
        thread_id: i64,
        path: String,
        generation: u64,
        result: Result<Vec<u8>, ApiError>,
    },
    WorkflowDefinitions {
        generation: u64,
        result: Result<WorkflowDefinitionsView, ApiError>,
    },
    WorkflowRuns {
        generation: u64,
        result: Result<Vec<WorkflowRunSummaryView>, ApiError>,
    },
    WorkflowQuestions {
        generation: u64,
        result: Result<Vec<WorkflowQuestionView>, ApiError>,
    },
    WorkflowRunDetail {
        run_id: String,
        generation: u64,
        result: Result<WorkflowRunDetailView, ApiError>,
    },
    WorkflowRunStarted {
        generation: u64,
        result: Result<String, ApiError>,
    },
    WorkflowRunAction {
        run_id: String,
        generation: u64,
        result: Result<(), ApiError>,
    },
    UsageSummary {
        generation: u64,
        result: Result<crate::UsageTotals, ApiError>,
    },
    Schedules {
        generation: u64,
        result: Result<Vec<ScheduleView>, ApiError>,
    },
    ScheduleStopped {
        generation: u64,
        result: Result<(), ApiError>,
    },
    TerminalSession {
        thread_id: i64,
        terminal_id: String,
        generation: u64,
        result: Result<Option<TerminalSessionView>, ApiError>,
    },
    TerminalSessions {
        thread_id: i64,
        generation: u64,
        result: Result<Vec<TerminalSessionView>, ApiError>,
    },
    TerminalAction {
        thread_id: i64,
        terminal_id: String,
        generation: u64,
        command: TerminalCommand,
        /// The exact draft text sent for an `Input` command, so a success
        /// only clears the input box when the user has not typed past it.
        sent_input: Option<String>,
        result: Result<Option<TerminalSessionView>, ApiError>,
    },
    TerminalStreamEvent {
        thread_id: i64,
        terminal_id: String,
        generation: u64,
        event: TerminalStreamEvent,
    },
    TerminalStreamEnded {
        thread_id: i64,
        terminal_id: String,
        generation: u64,
        error: Option<ApiError>,
    },
    ThreadPullRequests {
        thread_id: i64,
        generation: u64,
        forge: Option<ForgeInfoView>,
        result: Result<Vec<PullRequestView>, ApiError>,
    },
    PrDetailFetch {
        number: i64,
        generation: u64,
        result: Result<PullRequestDetailView, ApiError>,
    },
    PrActivityFetch {
        number: i64,
        generation: u64,
        result: Result<PrActivityView, ApiError>,
    },
    PrMutation {
        number: i64,
        kind: PrMutationKind,
        /// Review-thread id for `ThreadReply` results (draft clearing).
        thread_id: Option<String>,
        generation: u64,
        result: Result<(), ApiError>,
    },
    PrLabelCandidates {
        number: i64,
        generation: u64,
        result: Result<Vec<PrLabelCandidateView>, ApiError>,
    },
    PrReviewerCandidates {
        number: i64,
        generation: u64,
        result: Result<Vec<PrReviewerCandidateView>, ApiError>,
    },
    Devices {
        generation: u64,
        result: Result<DeviceListingView, ApiError>,
    },
    DeviceSession {
        thread_id: i64,
        generation: u64,
        notice: String,
        result: Result<serde_json::Value, ApiError>,
    },
    DeviceAction {
        thread_id: i64,
        generation: u64,
        result: Result<serde_json::Value, ApiError>,
    },
    DeviceFrame {
        thread_id: i64,
        device_id: String,
        generation: u64,
        result: Result<(usize, usize, Vec<u8>), ApiError>,
    },
    ThreadSettingsSaved {
        thread_id: i64,
        generation: u64,
        result: Result<Thread, ApiError>,
    },
    RunDiff {
        thread_id: i64,
        run_id: i64,
        generation: u64,
        result: Result<RunDiffView, ApiError>,
    },
    RestoreRun {
        thread_id: i64,
        run_id: i64,
        generation: u64,
        result: Result<serde_json::Value, ApiError>,
    },
    ServerConfig {
        generation: u64,
        result: Result<ServerConfigSummary, ApiError>,
    },
    RuntimeLimits {
        generation: u64,
        result: Result<Vec<crate::RuntimeModeLimit>, ApiError>,
    },
    ThreadSearch {
        generation: u64,
        result: Result<Vec<i64>, ApiError>,
    },
    LanguageSaved {
        generation: u64,
        result: Result<serde_json::Value, ApiError>,
    },
    Keybindings {
        generation: u64,
        result: Result<Vec<KeybindingView>, ApiError>,
    },
    TelemetryHistory {
        generation: u64,
        result: Result<TelemetryHistoryView, ApiError>,
    },
    Diagnostics {
        generation: u64,
        result: Result<(ProcessDiagnosticsView, Option<HostResourcesView>), ApiError>,
    },
    AgentAwareness {
        generation: u64,
        action: AwarenessAction,
        result: Result<AwarenessLoad, ApiError>,
    },
}

/// Run one command on the background runtime; wake the UI on completion.
fn spawn_command(
    handle: &tokio::runtime::Handle,
    client: Client,
    tx: SyncSender<Msg>,
    ctx: egui::Context,
    command: Command,
) {
    handle.spawn(async move {
        let msg = match command {
            Command::Connect {
                origin,
                token,
                generation,
            } => {
                let result = fetch_lists(&client, &origin, token.as_deref()).await;
                Msg::Connect {
                    origin,
                    token,
                    generation,
                    result,
                }
            }
            Command::Pair {
                origin,
                code,
                access_request,
                generation,
            } => match redeem_pairing(&client, &origin, &code, access_request.as_deref()).await {
                Ok(paired) => {
                    let result = fetch_lists(&client, &origin, Some(&paired.token)).await;
                    Msg::Pair {
                        origin,
                        generation,
                        paired: Some(paired),
                        result,
                    }
                }
                Err(error) => Msg::Pair {
                    origin,
                    generation,
                    paired: None,
                    result: Err(error),
                },
            },
            Command::RefreshLists {
                origin,
                token,
                generation,
            } => {
                let result = fetch_lists(&client, &origin, token.as_deref()).await;
                Msg::Lists { generation, result }
            }
            Command::Threads {
                origin,
                token,
                generation,
            } => {
                let result = fetch_threads(&client, &origin, token.as_deref()).await;
                Msg::Threads { generation, result }
            }
            Command::Snapshot {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result = fetch_snapshot(&client, &origin, token.as_deref(), thread_id).await;
                Msg::Snapshot {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Send {
                origin,
                token,
                thread_id,
                prompt,
                generation,
            } => {
                let result =
                    send_prompt(&client, &origin, token.as_deref(), thread_id, &prompt).await;
                Msg::Send {
                    thread_id,
                    generation,
                    had_attachments: false,
                    result,
                }
            }
            Command::SendWithAttachments {
                origin,
                token,
                thread_id,
                prompt,
                attachments,
                generation,
            } => {
                let result = send_prompt_with_text_attachments(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &prompt,
                    &attachments,
                )
                .await;
                Msg::Send {
                    thread_id,
                    generation,
                    had_attachments: true,
                    result,
                }
            }
            Command::QueueRemove {
                origin,
                token,
                thread_id,
                prompt_id,
                generation,
            } => {
                let result = remove_queued_prompt(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    prompt_id,
                )
                .await;
                Msg::QueueRemoved {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::QueueStart {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result =
                    start_queued_prompt(&client, &origin, token.as_deref(), thread_id).await;
                Msg::QueueStarted {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Cancel {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result = cancel_thread(&client, &origin, token.as_deref(), thread_id).await;
                Msg::Cancel {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::Approval {
                origin,
                token,
                thread_id,
                request_id,
                approved,
                generation,
            } => {
                let result = decide_approval(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &request_id,
                    approved,
                )
                .await;
                Msg::Approval {
                    thread_id,
                    request_id,
                    generation,
                    result,
                }
            }
            Command::CreateTask {
                origin,
                token,
                request,
                prompt,
                generation,
            } => {
                let result = create_task(
                    &client,
                    &origin,
                    token.as_deref(),
                    &request,
                    prompt.as_deref(),
                )
                .await;
                Msg::CreateTask { generation, result }
            }
            Command::Branches {
                origin,
                token,
                project_id,
                project_path,
                fallback_thread_id,
                generation,
            } => {
                let result = fetch_project_branches(
                    &client,
                    &origin,
                    token.as_deref(),
                    &project_path,
                    fallback_thread_id,
                )
                .await;
                Msg::Branches {
                    project_id,
                    generation,
                    result,
                }
            }
            Command::AddLocalProject {
                origin,
                token,
                raw_path,
                known_projects,
                generation,
            } => {
                let result = add_local_project(
                    &client,
                    &origin,
                    token.as_deref(),
                    &raw_path,
                    &known_projects,
                )
                .await;
                Msg::AddLocalProject { generation, result }
            }
            Command::CreateNewProject {
                origin,
                token,
                name,
                generation,
            } => {
                let result = create_new_project(&origin, token.as_deref(), &name).await;
                Msg::CreateNewProject { generation, result }
            }
            Command::CloneProject {
                origin,
                token,
                remote_url,
                destination,
                known_projects,
                generation,
            } => {
                let result = clone_and_register_project(
                    &client,
                    &origin,
                    token.as_deref(),
                    &remote_url,
                    &destination,
                    &known_projects,
                )
                .await;
                Msg::CloneProject { generation, result }
            }
            Command::LookupRepository {
                origin,
                token,
                provider,
                repository,
                generation,
            } => {
                let result =
                    lookup_repository(&origin, token.as_deref(), &provider, &repository).await;
                Msg::LookupRepository { generation, result }
            }
            Command::DiscoverProviders {
                origin,
                token,
                generation,
            } => {
                let result = discover_source_control(&origin, token.as_deref()).await;
                Msg::DiscoverProviders { generation, result }
            }
            Command::NewProjectsRoot {
                origin,
                token,
                generation,
            } => {
                let result = fetch_new_projects_root(&origin, token.as_deref()).await;
                Msg::NewProjectsRoot { generation, result }
            }
            Command::BrowseFolders {
                origin,
                token,
                partial_path,
                generation,
            } => {
                let result = fetch_folder_browse(&origin, token.as_deref(), &partial_path).await;
                Msg::BrowseFolders {
                    partial_path,
                    generation,
                    result,
                }
            }
            Command::IssueTrackers {
                origin,
                token,
                generation,
            } => {
                let result = fetch_issue_trackers(&client, &origin, token.as_deref()).await;
                Msg::IssueTrackers { generation, result }
            }
            Command::TrackerProbe {
                origin,
                token,
                kind,
                generation,
            } => {
                let result = fetch_tracker_probe(&client, &origin, token.as_deref(), &kind).await;
                Msg::TrackerProbe {
                    kind,
                    generation,
                    result,
                }
            }
            Command::ScopeIssues {
                origin,
                token,
                kind,
                scope,
                state,
                query,
                cursor,
                append,
                generation,
            } => {
                let result = fetch_scope_issues(
                    &client,
                    &origin,
                    token.as_deref(),
                    &kind,
                    &scope,
                    &state,
                    query.as_deref(),
                    cursor.as_deref(),
                )
                .await;
                Msg::ScopeIssues {
                    kind,
                    scope,
                    state,
                    append,
                    generation,
                    result,
                }
            }
            Command::IssueDetail {
                origin,
                token,
                kind,
                key,
                generation,
            } => {
                let result =
                    fetch_issue_detail(&client, &origin, token.as_deref(), &kind, &key).await;
                Msg::IssueDetail {
                    kind,
                    key,
                    generation,
                    result,
                }
            }
            Command::IssueCreate {
                origin,
                token,
                kind,
                scope,
                title,
                body,
                labels,
                assignees,
                generation,
            } => {
                let result = create_issue(
                    &origin,
                    token.as_deref(),
                    &kind,
                    &scope,
                    &title,
                    &body,
                    &labels,
                    &assignees,
                )
                .await;
                Msg::IssueCreated { generation, result }
            }
            Command::IssueComment {
                origin,
                token,
                kind,
                scope,
                key,
                body,
                generation,
            } => {
                let result =
                    comment_issue(&origin, token.as_deref(), &kind, &scope, &key, &body).await;
                Msg::IssueMutated {
                    kind: IssueMutationKind::Comment,
                    generation,
                    result,
                }
            }
            Command::IssueUpdate {
                origin,
                token,
                kind,
                scope,
                key,
                title,
                body,
                labels,
                assignees,
                generation,
            } => {
                let result = update_issue(
                    &origin,
                    token.as_deref(),
                    &kind,
                    &scope,
                    &key,
                    title.as_deref(),
                    body.as_deref(),
                    labels.as_deref(),
                    assignees.as_deref(),
                )
                .await;
                Msg::IssueMutated {
                    kind: IssueMutationKind::Update,
                    generation,
                    result,
                }
            }
            Command::IssueSetState {
                origin,
                token,
                kind,
                scope,
                key,
                state,
                generation,
            } => {
                let result =
                    set_issue_state(&origin, token.as_deref(), &kind, &scope, &key, &state).await;
                Msg::IssueMutated {
                    kind: IssueMutationKind::SetState,
                    generation,
                    result,
                }
            }
            Command::OlderIssueComments {
                origin,
                token,
                kind,
                key,
                cursor,
                generation,
            } => {
                let result = fetch_older_issue_comments(
                    &client,
                    &origin,
                    token.as_deref(),
                    &kind,
                    &key,
                    &cursor,
                )
                .await;
                Msg::OlderIssueComments {
                    kind,
                    key,
                    generation,
                    result,
                }
            }
            Command::ArchivedThreads {
                origin,
                token,
                generation,
            } => {
                let result = fetch_archived_threads(&client, &origin, token.as_deref()).await;
                Msg::ArchivedThreads { generation, result }
            }
            Command::RestoreThread {
                origin,
                token,
                thread_id,
                archived,
                generation,
            } => {
                let result =
                    set_thread_archived(&client, &origin, token.as_deref(), thread_id, archived)
                        .await;
                Msg::RestoreThread {
                    thread_id,
                    archived,
                    generation,
                    result,
                }
            }
            Command::ThreadGit {
                origin,
                token,
                thread_id,
                ignore_whitespace,
                generation,
            } => {
                let result = fetch_thread_git_with_whitespace(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    ignore_whitespace,
                )
                .await;
                Msg::ThreadGit {
                    thread_id,
                    ignore_whitespace,
                    generation,
                    result,
                }
            }
            Command::ThreadFiles {
                origin,
                token,
                thread_id,
                path,
                file,
                generation,
            } => {
                let result = fetch_thread_files(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &path,
                    file,
                )
                .await;
                Msg::ThreadFiles {
                    thread_id,
                    path,
                    file,
                    generation,
                    result,
                }
            }
            Command::ThreadImage {
                origin,
                token,
                thread_id,
                path,
                generation,
            } => {
                let result =
                    fetch_thread_image(&client, &origin, token.as_deref(), thread_id, &path).await;
                Msg::ThreadImage {
                    thread_id,
                    path,
                    generation,
                    result,
                }
            }
            Command::ThreadFileBytes {
                origin,
                token,
                thread_id,
                path,
                generation,
            } => {
                let result =
                    fetch_file_bytes(&client, &origin, token.as_deref(), thread_id, &path).await;
                Msg::ThreadFileBytes {
                    thread_id,
                    path,
                    generation,
                    result,
                }
            }
            Command::WorkflowDefinitions {
                origin,
                token,
                generation,
            } => {
                let result = fetch_workflow_definitions(&client, &origin, token.as_deref()).await;
                Msg::WorkflowDefinitions { generation, result }
            }
            Command::WorkflowRuns {
                origin,
                token,
                generation,
            } => {
                let result = fetch_workflow_runs(&client, &origin, token.as_deref()).await;
                Msg::WorkflowRuns { generation, result }
            }
            Command::WorkflowQuestions {
                origin,
                token,
                generation,
            } => {
                let result = fetch_workflow_questions(&client, &origin, token.as_deref()).await;
                Msg::WorkflowQuestions { generation, result }
            }
            Command::WorkflowRunDetail {
                origin,
                token,
                run_id,
                generation,
            } => {
                let result =
                    fetch_workflow_run(&client, &origin, token.as_deref(), &run_id).await;
                Msg::WorkflowRunDetail {
                    run_id,
                    generation,
                    result,
                }
            }
            Command::WorkflowRunStart {
                origin,
                token,
                workflow,
                input,
                generation,
            } => {
                let result =
                    start_workflow_run(&client, &origin, token.as_deref(), &workflow, input).await;
                Msg::WorkflowRunStarted { generation, result }
            }
            Command::WorkflowRunAnswer {
                origin,
                token,
                run_id,
                name,
                choice,
                reason,
                generation,
            } => {
                let result = answer_workflow_question(
                    &client,
                    &origin,
                    token.as_deref(),
                    &run_id,
                    &name,
                    &choice,
                    reason.as_deref(),
                )
                .await;
                Msg::WorkflowRunAction {
                    run_id,
                    generation,
                    result,
                }
            }
            Command::WorkflowRunResume {
                origin,
                token,
                run_id,
                generation,
            } => {
                let result = resume_workflow_run(&client, &origin, token.as_deref(), &run_id).await;
                Msg::WorkflowRunAction {
                    run_id,
                    generation,
                    result,
                }
            }
            Command::WorkflowRunCancel {
                origin,
                token,
                run_id,
                generation,
            } => {
                let result = cancel_workflow_run(&client, &origin, token.as_deref(), &run_id).await;
                Msg::WorkflowRunAction {
                    run_id,
                    generation,
                    result,
                }
            }
            Command::UsageSummary {
                origin,
                token,
                generation,
            } => {
                let result = crate::fetch_usage_summary(&origin, token.as_deref()).await;
                Msg::UsageSummary { generation, result }
            }
            Command::Schedules {
                origin,
                token,
                generation,
            } => {
                let result = fetch_schedules(&client, &origin, token.as_deref()).await;
                Msg::Schedules { generation, result }
            }
            Command::StopSchedule {
                origin,
                token,
                thread_id,
                schedule_id,
                generation,
            } => {
                let result =
                    stop_schedule(&client, &origin, token.as_deref(), thread_id, schedule_id).await;
                Msg::ScheduleStopped { generation, result }
            }
            Command::TerminalSession {
                origin,
                token,
                thread_id,
                terminal_id,
                generation,
            } => {
                let result = fetch_terminal_session_for(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    Some(&terminal_id),
                )
                .await;
                Msg::TerminalSession {
                    thread_id,
                    terminal_id,
                    generation,
                    result,
                }
            }
            Command::TerminalSessions {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let result =
                    fetch_terminal_sessions(&client, &origin, token.as_deref(), thread_id).await;
                Msg::TerminalSessions {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::TerminalAction {
                origin,
                token,
                thread_id,
                terminal_id,
                command,
                generation,
            } => {
                let sent_input = match &command {
                    TerminalCommand::Input(text) => Some(text.clone()),
                    _ => None,
                };
                let result = terminal_action_for(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    Some(&terminal_id),
                    &command,
                )
                .await;
                Msg::TerminalAction {
                    thread_id,
                    terminal_id,
                    generation,
                    command,
                    sent_input,
                    result,
                }
            }
            Command::TerminalStream {
                origin,
                token,
                thread_id,
                terminal_id,
                generation,
                cancel,
            } => {
                let event_tx = tx.clone();
                let event_thread = thread_id;
                let event_terminal = terminal_id.clone();
                let event_generation = generation;
                let result = stream_terminal_events(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    Some(&terminal_id),
                    &cancel,
                    move |event| {
                        let _ = event_tx.send(Msg::TerminalStreamEvent {
                            thread_id: event_thread,
                            terminal_id: event_terminal.clone(),
                            generation: event_generation,
                            event,
                        });
                    },
                )
                .await;
                Msg::TerminalStreamEnded {
                    thread_id,
                    terminal_id,
                    generation,
                    error: result.err(),
                }
            }
            Command::ThreadPullRequests {
                origin,
                token,
                thread_id,
                generation,
            } => {
                let forge = fetch_thread_forge(&client, &origin, token.as_deref(), thread_id)
                    .await
                    .ok();
                let result =
                    fetch_thread_pull_requests(&client, &origin, token.as_deref(), thread_id)
                        .await;
                Msg::ThreadPullRequests {
                    thread_id,
                    generation,
                    forge,
                    result,
                }
            }
            Command::PrDetailFetch {
                origin,
                token,
                reference,
                generation,
            } => {
                let number = reference.number;
                let result =
                    fetch_pull_request_detail(&origin, token.as_deref(), &reference).await;
                Msg::PrDetailFetch {
                    number,
                    generation,
                    result,
                }
            }
            Command::PrActivityFetch {
                origin,
                token,
                reference,
                generation,
            } => {
                let number = reference.number;
                let result =
                    fetch_pull_request_activity(&origin, token.as_deref(), &reference).await;
                Msg::PrActivityFetch {
                    number,
                    generation,
                    result,
                }
            }
            Command::PrCommentPost {
                origin,
                token,
                reference,
                body,
                generation,
            } => {
                let number = reference.number;
                let result =
                    post_pull_request_comment(&origin, token.as_deref(), &reference, &body).await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::CommentPost,
                    thread_id: None,
                    generation,
                    result,
                }
            }
            Command::PrCommentUpdate {
                origin,
                token,
                reference,
                comment_id,
                kind,
                body,
                generation,
            } => {
                let number = reference.number;
                let result = update_pull_request_comment(
                    &origin,
                    token.as_deref(),
                    &reference,
                    &comment_id,
                    &kind,
                    &body,
                )
                .await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::CommentUpdate,
                    thread_id: None,
                    generation,
                    result,
                }
            }
            Command::PrThreadReply {
                origin,
                token,
                reference,
                thread_id,
                body,
                generation,
            } => {
                let number = reference.number;
                let result = reply_pull_request_thread(
                    &origin,
                    token.as_deref(),
                    &reference,
                    &thread_id,
                    &body,
                )
                .await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::ThreadReply,
                    thread_id: Some(thread_id),
                    generation,
                    result,
                }
            }
            Command::PrSubmitReview {
                origin,
                token,
                reference,
                verdict,
                body,
                generation,
            } => {
                let number = reference.number;
                let result = submit_pull_request_review(
                    &origin,
                    token.as_deref(),
                    &reference,
                    &verdict,
                    &body,
                )
                .await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::SubmitReview,
                    thread_id: None,
                    generation,
                    result,
                }
            }
            Command::PrLabelCandidates {
                origin,
                token,
                reference,
                generation,
            } => {
                let number = reference.number;
                let result =
                    fetch_pull_request_label_candidates(&origin, token.as_deref(), &reference)
                        .await;
                Msg::PrLabelCandidates {
                    number,
                    generation,
                    result,
                }
            }
            Command::PrSetLabel {
                origin,
                token,
                reference,
                label,
                applied,
                generation,
            } => {
                let number = reference.number;
                let result = set_pull_request_labels(
                    &origin,
                    token.as_deref(),
                    &reference,
                    std::slice::from_ref(&label),
                    applied,
                )
                .await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::SetLabel,
                    thread_id: None,
                    generation,
                    result,
                }
            }
            Command::PrReviewerCandidates {
                origin,
                token,
                reference,
                generation,
            } => {
                let number = reference.number;
                let result = fetch_pull_request_reviewer_candidates(
                    &origin,
                    token.as_deref(),
                    &reference,
                )
                .await;
                Msg::PrReviewerCandidates {
                    number,
                    generation,
                    result,
                }
            }
            Command::PrRequestReviewer {
                origin,
                token,
                reference,
                reviewer_id,
                requested,
                generation,
            } => {
                let number = reference.number;
                let result = request_pull_request_reviewers(
                    &origin,
                    token.as_deref(),
                    &reference,
                    std::slice::from_ref(&reviewer_id),
                    requested,
                )
                .await;
                Msg::PrMutation {
                    number,
                    kind: PrMutationKind::RequestReviewer,
                    thread_id: None,
                    generation,
                    result,
                }
            }
            Command::Devices {
                origin,
                token,
                generation,
            } => {
                let result = fetch_devices(&origin, token.as_deref()).await;
                Msg::Devices { generation, result }
            }
            Command::DeviceOpen {
                origin,
                token,
                thread_id,
                device_id,
                platform,
                generation,
            } => {
                let result = open_device(
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &device_id,
                    &platform,
                )
                .await;
                Msg::DeviceSession {
                    thread_id,
                    generation,
                    notice: format!("Opened {device_id}."),
                    result,
                }
            }
            Command::DeviceClose {
                origin,
                token,
                thread_id,
                device_id,
                generation,
            } => {
                let result = close_device(
                    &origin,
                    token.as_deref(),
                    thread_id,
                    device_id.as_deref(),
                )
                .await;
                Msg::DeviceSession {
                    thread_id,
                    generation,
                    notice: "Disconnected the device.".into(),
                    result,
                }
            }
            Command::DeviceAction {
                origin,
                token,
                thread_id,
                device_id,
                action,
                generation,
            } => {
                let result = device_action(
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &device_id,
                    action,
                )
                .await;
                Msg::DeviceAction {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::DeviceFrame {
                origin,
                token,
                thread_id,
                device_id,
                generation,
            } => {
                let result = match device_screenshot(
                    &client,
                    &origin,
                    token.as_deref(),
                    &device_id,
                )
                .await
                {
                    Ok(bytes) => decode_png_rgba(&bytes),
                    Err(error) => Err(error),
                };
                Msg::DeviceFrame {
                    thread_id,
                    device_id,
                    generation,
                    result,
                }
            }
            Command::ThreadSettingsSave {
                origin,
                token,
                thread_id,
                title,
                provider,
                model,
                writable,
                generation,
            } => {
                let result = update_thread_settings(
                    &client,
                    &origin,
                    token.as_deref(),
                    thread_id,
                    &title,
                    &provider,
                    &model,
                    writable,
                )
                .await;
                Msg::ThreadSettingsSaved {
                    thread_id,
                    generation,
                    result,
                }
            }
            Command::RunDiff {
                origin,
                token,
                thread_id,
                run_id,
                generation,
            } => {
                let result =
                    fetch_run_diff(&client, &origin, token.as_deref(), thread_id, run_id).await;
                Msg::RunDiff {
                    thread_id,
                    run_id,
                    generation,
                    result,
                }
            }
            Command::RestoreRun {
                origin,
                token,
                thread_id,
                run_id,
                generation,
            } => {
                let result =
                    restore_run_checkpoint(&client, &origin, token.as_deref(), thread_id, run_id)
                        .await;
                Msg::RestoreRun {
                    thread_id,
                    run_id,
                    generation,
                    result,
                }
            }
            Command::ServerConfig {
                origin,
                token,
                generation,
            } => {
                let result = fetch_server_config_summary(&origin, token.as_deref()).await;
                Msg::ServerConfig { generation, result }
            }
            Command::RuntimeLimits {
                origin,
                token,
                instance_id,
                generation,
            } => {
                let result =
                    crate::fetch_runtime_mode_limits(&origin, token.as_deref(), &instance_id).await;
                Msg::RuntimeLimits { generation, result }
            }
            Command::ThreadSearch {
                origin,
                token,
                query,
                generation,
            } => {
                let result =
                    crate::search_thread_ids(&client, &origin, token.as_deref(), &query).await;
                Msg::ThreadSearch { generation, result }
            }
            Command::UpdateLanguage {
                origin,
                token,
                language,
                generation,
            } => {
                let result = update_language_setting(&origin, token.as_deref(), &language).await;
                Msg::LanguageSaved { generation, result }
            }
            Command::Keybindings {
                origin,
                token,
                generation,
            } => {
                let result = fetch_keybindings(&client, &origin, token.as_deref()).await;
                Msg::Keybindings { generation, result }
            }
            Command::TelemetryHistory {
                origin,
                token,
                generation,
            } => {
                let result =
                    fetch_resource_telemetry_history(&origin, token.as_deref(), 300_000, 15_000)
                        .await;
                Msg::TelemetryHistory { generation, result }
            }
            Command::Diagnostics {
                origin,
                token,
                generation,
            } => {
                let result = match fetch_process_diagnostics(&origin, token.as_deref()).await {
                    Ok(processes) => {
                        let host = fetch_host_resources(&origin, token.as_deref()).await.ok();
                        Ok((processes, host))
                    }
                    Err(error) => Err(error),
                };
                Msg::Diagnostics { generation, result }
            }
            Command::AgentAwareness {
                origin,
                token,
                action,
                generation,
            } => {
                let token_ref = token.as_deref();
                let result = async {
                    match action {
                        AwarenessAction::Register => {
                            let device_id = agent_awareness_device_id(&origin);
                            let registration = build_agent_awareness_registration(
                                &device_id,
                                "Workbench mobile",
                                None,
                            );
                            register_agent_awareness_device(
                                &client,
                                &origin,
                                token_ref,
                                &registration,
                            )
                            .await?;
                        }
                        AwarenessAction::Unregister => {
                            let device_id = agent_awareness_device_id(&origin);
                            unregister_agent_awareness_device(
                                &client,
                                &origin,
                                token_ref,
                                &device_id,
                            )
                            .await?;
                        }
                        AwarenessAction::Load => {}
                    }
                    let devices = fetch_agent_awareness_devices(&client, &origin, token_ref).await?;
                    let deliveries =
                        fetch_agent_awareness_deliveries(&client, &origin, token_ref, 50).await?;
                    let activity =
                        fetch_agent_awareness_activity(&client, &origin, token_ref).await?;
                    Ok::<_, ApiError>(AwarenessLoad {
                        devices,
                        deliveries,
                        activity,
                    })
                }
                .await;
                Msg::AgentAwareness {
                    generation,
                    action,
                    result,
                }
            }
        };
        let _ = tx.send(msg);
        ctx.request_repaint();
    });
}

/// Open ZIP archive in the Files browser: the fetched bytes (kept for
/// entry extraction), its listing, and the selected entry's preview.
struct FilesArchiveState {
    entries: Vec<ZipEntryView>,
    bytes: std::sync::Arc<Vec<u8>>,
    selected: Option<String>,
    preview_text: Option<String>,
    preview_image: Option<egui::TextureHandle>,
    preview_error: Option<String>,
}

/// Open EPUB in the Files browser: parsed chapters + the open chapter.
struct FilesEpubState {
    chapters: Vec<EpubChapterView>,
    open: Option<usize>,
}

pub struct MobileApp {
    /// Kept alive for the app's lifetime; dropping it aborts background tasks.
    _runtime: tokio::runtime::Runtime,
    handle: tokio::runtime::Handle,
    client: Client,
    ctx: egui::Context,
    tx: SyncSender<Msg>,
    rx: Receiver<Msg>,
    store: Box<dyn SessionStore>,

    screen: Screen,
    pending: HashSet<String>,
    generation: u64,
    pending_origin: Option<TokenOrigin>,
    error: Option<String>,
    notice: Option<String>,

    // Connection/profile form.
    server_url_input: String,
    label_input: String,
    /// Device-local language setting (`system` or a supported locale) and
    /// the catalog locale resolved from it (see `crate::i18n`).
    language_setting: String,
    theme_setting: String,
    locale: &'static str,
    token_input: String,
    pair_code_input: String,
    request_read_only: bool,

    // Established connection.
    origin: Option<Url>,
    token: Option<String>,
    token_origin: Option<TokenOrigin>,
    device_id: Option<i64>,
    access: Option<String>,
    connected: bool,

    // Server data.
    providers: Vec<ProviderInfo>,
    projects: Vec<Project>,
    threads: Vec<Thread>,
    snapshot: Option<Snapshot>,
    composer: String,
    /// Staged text attachments for the next send ((filename, text)).
    composer_attachments: Vec<(String, String)>,
    composer_attach_path: String,
    pending_send_text: Option<String>,
    last_snapshot_at: Option<Instant>,
    last_threads_at: Option<Instant>,
    style_applied: bool,
    forget_armed: bool,

    // New-task draft (in-memory only; upstream persists drafts to disk —
    // closing the app loses this, which the New-task screen does not hide).
    new_task_return: Screen,
    new_task_project_id: Option<i64>,
    new_task_provider_id: Option<String>,
    new_task_model: String,
    new_task_title: String,
    new_task_prompt: String,
    new_task_writable: bool,
    new_task_branch: BranchDestination,
    new_task_project_query: String,
    new_task_branch_query: String,
    new_task_branch_name_input: String,
    branches: Vec<crate::BranchRef>,
    branches_project_id: Option<i64>,
    branches_is_repo: Option<bool>,
    branches_current: Option<String>,
    branches_note: Option<String>,

    // Add-project flow state (upstream `AddProject*` screens). Typed paths
    // and names are session-local like the new-task draft; host-derived
    // data (browse listings, provider discovery) is dropped on disconnect.
    add_project_return: Screen,
    add_source: String,
    add_repo_input: String,
    add_remote_url: String,
    add_repo_title: String,
    add_local_path: String,
    add_clone_path: String,
    add_new_name: String,
    source_providers: Vec<SourceProviderInfo>,
    source_providers_loaded: bool,
    source_providers_note: Option<String>,
    new_projects_root: Option<String>,
    new_projects_root_loaded: bool,
    browse_entries: Vec<BrowseEntry>,
    browse_partial: String,
    browse_loaded_partial: String,
    browse_note: Option<String>,

    // Issues inbox/detail state (upstream `IssuesScreen`/`IssueRouteScreen`,
    // read-only edition). Host-derived data (tracker discovery, probes,
    // listings, the open detail) is dropped on disconnect; the search text
    // is kept like other draft text.
    issue_trackers: Vec<TrackerAvailability>,
    issue_trackers_loaded: bool,
    issue_trackers_note: Option<String>,
    issue_probes: Vec<TrackerProbe>,
    issue_probe_notes: Vec<(String, String)>,
    issue_scope_inputs: std::collections::HashMap<String, String>,
    issue_kind: Option<String>,
    issue_scope: String,
    issue_state_filter: String,
    issue_search: String,
    issue_applied_search: String,
    issue_items: Vec<IssueSummaryView>,
    issue_next_cursor: Option<String>,
    issue_list_loaded_for: Option<String>,
    issue_list_error: Option<String>,
    issue_key: Option<String>,
    issue_detail: Option<IssueDetailView>,
    issue_detail_for: Option<String>,
    issue_detail_error: Option<String>,
    issue_older_comments: Vec<IssueCommentView>,
    issue_older_cursor: Option<String>,
    issue_older_error: Option<String>,
    // Issue mutations (comment compose / edit form / create form).
    issue_comment_draft: String,
    /// Edit-form prefills, initialized per issue key on first open.
    issue_edit_for: Option<String>,
    issue_edit_title: String,
    issue_edit_body: String,
    issue_edit_labels: String,
    issue_edit_assignees: String,
    issue_create_scope: String,
    issue_create_title: String,
    issue_create_body: String,
    issue_create_labels: String,
    issue_create_assignees: String,
    issue_create_error: Option<String>,

    // Archived threads / usage / workflows / settings + per-thread aux
    // screens (diff, files, terminal, pull requests). Host-derived data
    // is dropped on disconnect like the issues state above; typed draft
    // text (terminal input, file path) is kept.
    archived_threads: Vec<Thread>,
    archived_loaded: bool,
    archived_error: Option<String>,
    thread_diff: Option<ThreadGitView>,
    thread_diff_for: Option<i64>,
    thread_diff_error: Option<String>,
    /// Diffs whitespace toggle (host default: ignore, via cookie).
    thread_diff_ignore_ws: bool,
    run_diff: Option<RunDiffView>,
    run_diff_for: Option<(i64, i64)>,
    run_diff_error: Option<String>,
    files_path: String,
    files_entries: Vec<FileEntryView>,
    files_text: Option<String>,
    files_error: Option<String>,
    files_loaded_for: Option<i64>,
    files_image: Option<egui::TextureHandle>,
    files_image_path: Option<String>,
    files_archive: Option<FilesArchiveState>,
    files_epub: Option<FilesEpubState>,
    files_note: Option<String>,
    /// Per-terminal composer drafts (keyed by terminal id).
    terminal_inputs: std::collections::HashMap<String, String>,
    terminal_for: Option<i64>,
    /// The selected terminal's latest snapshot (list entries are meta).
    terminal_session: Option<TerminalSessionView>,
    /// Every open terminal on `terminal_for` (tab strip source).
    terminal_list: Vec<TerminalSessionView>,
    terminal_selected: Option<String>,
    terminal_loaded_for: Option<i64>,
    last_terminal_at: Option<Instant>,
    /// Live SSE stream: its cancel flag and (thread, terminal) identity.
    terminal_stream_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    terminal_stream_for: Option<(i64, String)>,
    /// Last grid size actually sent per terminal (resize throttle).
    terminal_last_resize: Option<(String, u16, u16)>,
    terminal_last_resize_at: Option<Instant>,
    terminal_error: Option<String>,
    pr_forge: Option<ForgeInfoView>,
    pr_items: Vec<PullRequestView>,
    pr_error: Option<String>,
    pr_loaded_for: Option<i64>,
    // Pull-request detail screen state (one PR at a time).
    pr_detail_ref: Option<PullRequestRefView>,
    pr_detail: Option<PullRequestDetailView>,
    pr_activity: Option<PrActivityView>,
    pr_detail_error: Option<String>,
    pr_compose: String,
    pr_review_body: String,
    pr_reply_drafts: std::collections::HashMap<String, String>,
    /// (comment_id, update kind) being edited inline, if any.
    pr_edit: Option<(String, String)>,
    pr_edit_draft: String,
    pr_label_candidates: Option<Vec<PrLabelCandidateView>>,
    pr_reviewer_candidates: Option<Vec<PrReviewerCandidateView>>,
    pr_picker: Option<PrPicker>,
    // Devices: host listing/sessions, the selected open device, its live
    // texture and the typed-text field for `device.action`.
    devices: Option<DeviceListingView>,
    devices_error: Option<String>,
    device_for: Option<i64>,
    device_selected: Option<String>,
    device_frame: Option<egui::TextureHandle>,
    device_frame_at: Option<Instant>,
    device_frame_error: Option<String>,
    last_devices_at: Option<Instant>,
    device_text: String,
    // Thread settings editor (title/provider/model/writable).
    settings_title: String,
    settings_provider: String,
    settings_model: String,
    settings_writable: bool,
    settings_runtime_mode: String,
    runtime_limits: Vec<crate::RuntimeModeLimit>,
    runtime_limits_error: Option<String>,
    runtime_limits_for: Option<String>,
    workflow_definitions: Option<WorkflowDefinitionsView>,
    workflows_loaded: bool,
    usage_totals: Option<crate::UsageTotals>,
    workflows_error: Option<String>,
    workflow_runs: Option<Vec<WorkflowRunSummaryView>>,
    workflow_runs_loaded: bool,
    workflow_runs_error: Option<String>,
    workflow_questions: Vec<WorkflowQuestionView>,
    workflow_questions_loaded: bool,
    selected_workflow_run: Option<String>,
    workflow_run_detail: Option<WorkflowRunDetailView>,
    workflow_run_error: Option<String>,
    workflow_run_notice: Option<String>,
    workflow_answer_reason: String,
    workflow_run_input: String,
    thread_undo: Option<(i64, bool, String, std::time::Instant)>,
    archived_search: String,
    archived_newest_first: bool,
    // Threads-list filters + saved views (device-local presets).
    threads_search: String,
    threads_status: String,
    threads_newest_first: bool,
    saved_views: Vec<crate::SavedThreadView>,
    view_name_input: String,
    /// Persisted Threads-list project scope (upstream's saved
    /// `{environmentId, projectKey}` scope, single-environment edition).
    threads_scope_project: Option<i64>,
    search_hits: std::collections::HashSet<i64>,
    search_hits_for: String,
    row_drag_active: bool,
    schedules: Vec<ScheduleView>,
    schedules_loaded: bool,
    schedules_error: Option<String>,
    server_config: Option<ServerConfigSummary>,
    server_config_loaded: bool,
    server_config_error: Option<String>,
    keybindings: Vec<KeybindingView>,
    keybindings_loaded: bool,
    diag_processes: Option<ProcessDiagnosticsView>,
    diag_history: Option<TelemetryHistoryView>,
    diag_history_error: Option<String>,
    diag_host: Option<HostResourcesView>,
    diag_error: Option<String>,
    diag_loaded: bool,
    // Hardware-keyboard command palette (upstream `features/keyboard/*`).
    palette_open: bool,
    palette_query: String,
    // Component catalog (dev) widget state.
    catalog_toggle: bool,
    catalog_slider: f32,
    catalog_text: String,
    catalog_clicks: u32,
    awareness_devices: Vec<AwarenessDeviceRecord>,
    awareness_deliveries: Vec<AwarenessDeliveryView>,
    awareness_activity: Option<AgentActivityAggregateView>,
    awareness_error: Option<String>,
    awareness_notice: Option<String>,
    awareness_loaded: bool,
}

impl MobileApp {
    pub fn new(
        config: MobileConfig,
        runtime: tokio::runtime::Runtime,
        client: Client,
        ctx: egui::Context,
    ) -> Self {
        let handle = runtime.handle().clone();
        let (tx, rx) = sync_channel(CHANNEL_CAPACITY);
        let store: Box<dyn SessionStore> =
            Box::new(crate::FileSessionStore::load(config.session_dir.clone()));

        let language_setting = store
            .profile()
            .map(|profile| profile.language.clone())
            .filter(|language| !language.trim().is_empty())
            .unwrap_or_else(|| crate::i18n::SYSTEM_LANGUAGE.to_string());
        let theme_setting = store
            .profile()
            .map(|profile| profile.theme.clone())
            .filter(|theme| matches!(theme.as_str(), "system" | "light" | "dark"))
            .unwrap_or_else(|| "system".to_string());
        let locale = crate::resolve_mobile_locale(&language_setting);
        let mut server_url_input = config
            .initial_url
            .clone()
            .unwrap_or_else(|| crate::DEFAULT_SERVER_URL.to_owned());
        let mut label_input = String::new();
        let saved_token = store.token().map(str::to_owned);
        let mut saved_views: Vec<crate::SavedThreadView> = Vec::new();
        let mut threads_scope_project: Option<i64> = None;
        if let Some(profile) = store.profile() {
            server_url_input.clone_from(&profile.server_url);
            label_input.clone_from(&profile.label);
            saved_views.clone_from(&profile.saved_views);
            threads_scope_project = profile.threads_scope_project_id;
        }

        let mut app = Self {
            _runtime: runtime,
            handle,
            client,
            ctx,
            tx,
            rx,
            store,
            screen: Screen::Connection,
            pending: HashSet::new(),
            generation: 0,
            pending_origin: None,
            error: None,
            notice: None,
            server_url_input,
            label_input,
            language_setting,
            theme_setting,
            locale,
            token_input: String::new(),
            pair_code_input: String::new(),
            request_read_only: false,
            origin: None,
            token: None,
            token_origin: None,
            device_id: None,
            access: None,
            connected: false,
            providers: Vec::new(),
            projects: Vec::new(),
            threads: Vec::new(),
            snapshot: None,
            composer: String::new(),
            composer_attachments: Vec::new(),
            composer_attach_path: String::new(),
            pending_send_text: None,
            last_snapshot_at: None,
            last_threads_at: None,
            style_applied: false,
            forget_armed: false,
            new_task_return: Screen::Projects,
            new_task_project_id: None,
            new_task_provider_id: None,
            new_task_model: String::new(),
            new_task_title: String::new(),
            new_task_prompt: String::new(),
            new_task_writable: false,
            new_task_branch: BranchDestination::ProjectFolder,
            new_task_project_query: String::new(),
            new_task_branch_query: String::new(),
            new_task_branch_name_input: String::new(),
            branches: Vec::new(),
            branches_project_id: None,
            branches_is_repo: None,
            branches_current: None,
            branches_note: None,
            add_project_return: Screen::Projects,
            add_source: "url".to_owned(),
            add_repo_input: String::new(),
            add_remote_url: String::new(),
            add_repo_title: String::new(),
            add_local_path: String::new(),
            add_clone_path: String::new(),
            add_new_name: String::new(),
            source_providers: Vec::new(),
            source_providers_loaded: false,
            source_providers_note: None,
            new_projects_root: None,
            new_projects_root_loaded: false,
            browse_entries: Vec::new(),
            browse_partial: String::new(),
            browse_loaded_partial: String::new(),
            browse_note: None,
            issue_trackers: Vec::new(),
            issue_trackers_loaded: false,
            issue_trackers_note: None,
            issue_probes: Vec::new(),
            issue_probe_notes: Vec::new(),
            issue_scope_inputs: std::collections::HashMap::new(),
            issue_kind: None,
            issue_scope: String::new(),
            issue_state_filter: "open".to_owned(),
            issue_search: String::new(),
            issue_applied_search: String::new(),
            issue_items: Vec::new(),
            issue_next_cursor: None,
            issue_list_loaded_for: None,
            issue_list_error: None,
            issue_key: None,
            issue_detail: None,
            issue_detail_for: None,
            issue_detail_error: None,
            issue_older_comments: Vec::new(),
            issue_older_cursor: None,
            issue_older_error: None,
            issue_comment_draft: String::new(),
            issue_edit_for: None,
            issue_edit_title: String::new(),
            issue_edit_body: String::new(),
            issue_edit_labels: String::new(),
            issue_edit_assignees: String::new(),
            issue_create_scope: String::new(),
            issue_create_title: String::new(),
            issue_create_body: String::new(),
            issue_create_labels: String::new(),
            issue_create_assignees: String::new(),
            issue_create_error: None,
            archived_threads: Vec::new(),
            archived_loaded: false,
            archived_error: None,
            thread_diff: None,
            thread_diff_for: None,
            thread_diff_error: None,
            thread_diff_ignore_ws: true,
            run_diff: None,
            run_diff_for: None,
            run_diff_error: None,
            files_path: String::new(),
            files_entries: Vec::new(),
            files_text: None,
            files_error: None,
            files_loaded_for: None,
            files_image: None,
            files_image_path: None,
            files_archive: None,
            files_epub: None,
            files_note: None,
            terminal_inputs: std::collections::HashMap::new(),
            terminal_for: None,
            terminal_session: None,
            terminal_list: Vec::new(),
            terminal_selected: None,
            terminal_loaded_for: None,
            terminal_stream_cancel: None,
            terminal_stream_for: None,
            terminal_last_resize: None,
            terminal_last_resize_at: None,
            last_terminal_at: None,
            terminal_error: None,
            pr_forge: None,
            pr_items: Vec::new(),
            pr_error: None,
            pr_loaded_for: None,
            pr_detail_ref: None,
            pr_detail: None,
            pr_activity: None,
            pr_detail_error: None,
            pr_compose: String::new(),
            pr_review_body: String::new(),
            pr_reply_drafts: std::collections::HashMap::new(),
            pr_edit: None,
            pr_edit_draft: String::new(),
            pr_label_candidates: None,
            pr_reviewer_candidates: None,
            pr_picker: None,
            devices: None,
            devices_error: None,
            device_for: None,
            device_selected: None,
            device_frame: None,
            device_frame_at: None,
            device_frame_error: None,
            last_devices_at: None,
            device_text: String::new(),
            settings_title: String::new(),
            settings_provider: String::new(),
            settings_model: String::new(),
            settings_writable: false,
            settings_runtime_mode: String::new(),
            runtime_limits: Vec::new(),
            runtime_limits_error: None,
            runtime_limits_for: None,
            workflow_definitions: None,
            workflows_loaded: false,
            usage_totals: None,
            workflows_error: None,
            workflow_runs: None,
            workflow_runs_loaded: false,
            workflow_runs_error: None,
            workflow_questions: Vec::new(),
            workflow_questions_loaded: false,
            selected_workflow_run: None,
            workflow_run_detail: None,
            workflow_run_error: None,
            workflow_run_notice: None,
            workflow_answer_reason: String::new(),
            workflow_run_input: String::new(),
            thread_undo: None,
            archived_search: String::new(),
            archived_newest_first: true,
            threads_search: String::new(),
            threads_status: String::new(),
            threads_newest_first: true,
            saved_views,
            view_name_input: String::new(),
            threads_scope_project,
            search_hits: std::collections::HashSet::new(),
            search_hits_for: String::new(),
            row_drag_active: false,
            schedules: Vec::new(),
            schedules_loaded: false,
            schedules_error: None,
            server_config: None,
            server_config_loaded: false,
            keybindings: Vec::new(),
            keybindings_loaded: false,
            server_config_error: None,
            diag_processes: None,
            diag_history: None,
            diag_history_error: None,
            diag_host: None,
            diag_error: None,
            diag_loaded: false,
            palette_open: false,
            palette_query: String::new(),
            catalog_toggle: false,
            catalog_slider: 25.0,
            catalog_text: String::new(),
            catalog_clicks: 0,
            awareness_devices: Vec::new(),
            awareness_deliveries: Vec::new(),
            awareness_activity: None,
            awareness_error: None,
            awareness_notice: None,
            awareness_loaded: false,
        };

        // Reconnect a previously paired/entry session when one is saved.
        // Failures land on the Connection screen with the reason shown
        // (and a rejected saved token is cleared — see drain_messages).
        if let Some(token) = saved_token {
            app.start_connect(Some(token), TokenOrigin::Saved);
        }
        app
    }

    // -- plumbing -----------------------------------------------------------

    fn busy(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    fn ready(&self) -> bool {
        self.origin.is_some() && self.connected
    }

    fn set_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
        self.notice = None;
    }

    fn spawn(&self, command: Command) {
        spawn_command(
            &self.handle,
            self.client.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            command,
        );
    }

    fn read_only(&self) -> bool {
        !access_allows_mutation(self.access.as_deref())
    }

    fn apply_touch_style(&mut self) {
        if self.style_applied {
            return;
        }
        self.style_applied = true;
        let mut style = egui::Style::default();
        style.spacing.button_padding = egui::vec2(16.0, 12.0);
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.interact_size.y = 44.0;
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(26.0));
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(19.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(19.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(15.0));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(15.0));
        self.ctx.set_style(style);
    }

    // -- connection lifecycle ----------------------------------------------

    fn start_connect(&mut self, token: Option<String>, kind: TokenOrigin) {
        if self.busy("connect") || self.busy("pair") {
            return;
        }
        match validate_server_url(&self.server_url_input) {
            Err(message) => {
                self.connected = false;
                self.set_error(message);
            }
            Ok(origin) => {
                self.generation = self.generation.wrapping_add(1);
                self.pending.clear();
                self.origin = Some(origin.clone());
                self.token = None;
                self.token_origin = None;
                self.device_id = None;
                self.access = None;
                self.connected = false;
                self.error = None;
                self.notice = None;
                self.pending_origin = Some(kind);
                let generation = self.generation;
                self.pending.insert("connect".into());
                self.spawn(Command::Connect {
                    origin,
                    token,
                    generation,
                });
            }
        }
    }

    fn start_pair(&mut self) {
        if self.busy("connect") || self.busy("pair") {
            return;
        }
        let code = match crate::clean_pair_code(&self.pair_code_input) {
            Ok(code) => code,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        match validate_server_url(&self.server_url_input) {
            Err(message) => {
                self.connected = false;
                self.set_error(message);
            }
            Ok(origin) => {
                self.generation = self.generation.wrapping_add(1);
                self.pending.clear();
                self.connected = false;
                self.error = None;
                self.notice = None;
                self.pending_origin = Some(TokenOrigin::Paired);
                let generation = self.generation;
                self.pending.insert("pair".into());
                self.spawn(Command::Pair {
                    origin,
                    code,
                    access_request: self.request_read_only.then(|| "read-only".to_owned()),
                    generation,
                });
            }
        }
    }

    fn try_connect_with_typed_token(&mut self) {
        let typed = self.token_input.trim().to_owned();
        let token = if typed.is_empty() {
            // No typed token: fall back to the saved session if there is one.
            match self.store.token() {
                Some(saved) => Some(saved.to_owned()),
                None => None,
            }
        } else {
            match crate::clean_credential(&typed, "Access token") {
                Ok(clean) => Some(clean),
                Err(message) => {
                    self.set_error(message);
                    return;
                }
            }
        };
        let kind = if typed.is_empty() && self.store.token().is_some() {
            TokenOrigin::Saved
        } else {
            TokenOrigin::Manual
        };
        self.start_connect(token, kind);
    }

    fn persist(&mut self) {
        let Some(origin) = &self.origin else { return };
        let profile = crate::StoredProfile {
            language: self.language_setting.clone(),
            theme: self.theme_setting.clone(),
            server_url: origin.to_string(),
            label: self.label_input.trim().to_owned(),
            device_id: self.device_id,
            access: self.access.clone(),
            saved_views: self.saved_views.clone(),
            threads_scope_project_id: self.threads_scope_project,
        };
        if let Err(error) = self.store.save(profile, self.token.as_deref()) {
            let message =
                format!("Connected, but the session could not be saved on this device: {error}");
            self.error = Some(message);
        }
    }

    /// Localized message for the active catalog locale.
    fn tr(&self, id: &str) -> String {
        crate::i18n::t(self.locale, id)
    }

    /// Apply a language choice: switch the UI immediately, persist it
    /// device-locally in the profile, and mirror it into the shared
    /// server-settings store (`server.updateSettings`) when connected.
    fn apply_language(&mut self, language: String) {
        self.language_setting = language.clone();
        self.locale = crate::resolve_mobile_locale(&language);
        if self.origin.is_some() {
            self.persist();
        }
        if self.ready() && !self.busy("language") {
            let generation = self.generation;
            self.pending.insert("language".into());
            self.spawn(Command::UpdateLanguage {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                language,
                generation,
            });
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context, theme: String) {
        self.theme_setting = theme;
        if self.origin.is_some() {
            self.persist();
        }
        match self.theme_setting.as_str() {
            "light" => ctx.set_visuals(egui::Visuals::light()),
            _ => ctx.set_visuals(egui::Visuals::dark()),
        }
    }

    /// Memory-only disconnect: the saved token (if any) stays for reconnect.
    fn disconnect(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.pending_origin = None;
        self.token = None;
        self.token_origin = None;
        self.device_id = None;
        self.access = None;
        self.connected = false;
        self.snapshot = None;
        self.reset_new_task_destination();
        self.reset_add_project_state();
        self.reset_issues_state();
        self.reset_aux_state();
        self.screen = Screen::Connection;
        self.notice = Some("Disconnected. Tap “Reconnect saved session” to reconnect.".into());
        self.error = None;
    }

    /// Forget the saved session entirely (files + memory).
    fn forget(&mut self) {
        self.forget_armed = false;
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.pending_origin = None;
        let _ = self.store.clear_all();
        self.token = None;
        self.token_input.clear();
        self.pair_code_input.clear();
        self.token_origin = None;
        self.device_id = None;
        self.access = None;
        self.connected = false;
        self.snapshot = None;
        self.reset_new_task_destination();
        self.reset_add_project_state();
        self.reset_issues_state();
        self.reset_aux_state();
        self.screen = Screen::Connection;
        self.notice = Some("Saved session forgotten on this device.".into());
        self.error = None;
    }

    fn on_unauthorized(&mut self, error: ApiError) {
        let kind = self.pending_origin.take().or(self.token_origin);
        self.connected = false;
        self.reset_new_task_destination();
        self.reset_add_project_state();
        self.reset_issues_state();
        self.reset_aux_state();
        self.screen = Screen::Connection;
        let mut message = error.message;
        if kind == Some(TokenOrigin::Saved) {
            // Expired (30-day inactivity) or revoked: drop the dead token
            // so the next launch does not retry it, keep the URL profile.
            let _ = self.store.clear_token();
            message.push_str(". The saved token was cleared — pair again or enter a token.");
        }
        self.token = None;
        self.set_error(message);
    }

    fn apply_lists(&mut self, data: ListsData) {
        self.providers = data.providers;
        self.projects = data.projects;
        self.threads = data.threads;
        self.last_threads_at = Some(Instant::now());
    }

    fn refresh_lists(&mut self) {
        if self.busy("lists") || self.busy("connect") || self.busy("pair") {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("lists".into());
        self.spawn(Command::RefreshLists {
            origin,
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_threads(&mut self) {
        if self.busy("threads") || self.busy("lists") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let generation = self.generation;
        self.last_threads_at = Some(Instant::now());
        self.pending.insert("threads".into());
        self.spawn(Command::Threads {
            origin,
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_snapshot(&mut self, thread_id: i64) {
        if self.busy("snapshot") || !self.ready() {
            return;
        }
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let generation = self.generation;
        self.last_snapshot_at = Some(Instant::now());
        self.pending.insert("snapshot".into());
        self.spawn(Command::Snapshot {
            origin,
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn select_thread(&mut self, thread_id: i64) {
        if self.screen == Screen::Thread(thread_id) {
            return;
        }
        self.snapshot = None;
        self.last_snapshot_at = None;
        // A draft written for one thread must never be sent to another.
        self.composer.clear();
        self.composer_attachments.clear();
        self.composer_attach_path.clear();
        self.pending_send_text = None;
        self.screen = Screen::Thread(thread_id);
        self.fetch_snapshot(thread_id);
    }

    fn thread_project_id(&self, thread_id: i64) -> Option<i64> {
        if let Some(snapshot) = &self.snapshot
            && snapshot.thread.id == thread_id
        {
            return Some(snapshot.thread.project_id);
        }
        self.threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.project_id)
    }

    fn fetch_diagnostics(&mut self) {
        if self.diag_loaded || self.busy("diagnostics") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("diagnostics".into());
        self.spawn(Command::Diagnostics {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
        self.fetch_telemetry_history();
    }

    /// Bucketed resource history over the host's 1s sampler ring
    /// (started on first use host-side; 5-minute window, 15s buckets).
    fn fetch_telemetry_history(&mut self) {
        if self.busy("diag-history") || !self.ready() {
            return;
        }
        self.pending.insert("diag-history".into());
        self.spawn(Command::TelemetryHistory {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation: self.generation,
        });
    }

    fn refresh_diagnostics(&mut self) {
        self.diag_loaded = false;
        self.fetch_diagnostics();
    }

    fn fetch_agent_awareness(&mut self, action: AwarenessAction) {
        if self.busy("agent-awareness") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("agent-awareness".into());
        self.spawn(Command::AgentAwareness {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            action,
            generation,
        });
    }

    fn refresh_agent_awareness(&mut self) {
        self.awareness_loaded = false;
        self.fetch_agent_awareness(AwarenessAction::Load);
    }

    /// Whether this device is currently registered for alerts.
    fn awareness_registered(&self) -> bool {
        let Some(origin) = &self.origin else {
            return false;
        };
        let device_id = agent_awareness_device_id(origin);
        self.awareness_devices
            .iter()
            .any(|device| device.device_id == device_id && device.notifications.enabled)
    }

    // -- new-task draft -----------------------------------------------------

    fn clear_branch_list(&mut self) {
        self.branches.clear();
        self.branches_project_id = None;
        self.branches_is_repo = None;
        self.branches_current = None;
        self.branches_note = None;
    }

    /// Project ids are only meaningful on the server that issued them, so a
    /// disconnect/forget drops the chosen destination (draft text is kept).
    fn reset_new_task_destination(&mut self) {
        self.new_task_project_id = None;
        self.new_task_branch = BranchDestination::ProjectFolder;
        self.clear_branch_list();
    }

    /// Host-derived Add-project data (browse listings, provider discovery,
    /// the looked-up clone target) belongs to the connected server, so a
    /// disconnect/forget drops it; typed paths/names are kept like draft
    /// text.
    fn reset_add_project_state(&mut self) {
        self.add_remote_url.clear();
        self.add_repo_title.clear();
        self.source_providers.clear();
        self.source_providers_loaded = false;
        self.source_providers_note = None;
        self.new_projects_root = None;
        self.new_projects_root_loaded = false;
        self.browse_entries.clear();
        self.browse_partial.clear();
        self.browse_loaded_partial.clear();
        self.browse_note = None;
    }

    /// Host-derived issue data (tracker discovery, probes, listings, the
    /// open detail) belongs to the connected server, so a disconnect /
    /// forget / rejected session drops it; the search text is kept.
    fn reset_issues_state(&mut self) {
        self.issue_trackers.clear();
        self.issue_trackers_loaded = false;
        self.issue_trackers_note = None;
        self.issue_probes.clear();
        self.issue_probe_notes.clear();
        self.issue_scope_inputs.clear();
        self.issue_kind = None;
        self.issue_scope.clear();
        self.issue_items.clear();
        self.issue_next_cursor = None;
        self.issue_list_loaded_for = None;
        self.issue_list_error = None;
        self.issue_key = None;
        self.issue_detail = None;
        self.issue_detail_for = None;
        self.issue_detail_error = None;
        self.issue_older_comments.clear();
        self.issue_older_cursor = None;
        self.issue_older_error = None;
        self.issue_edit_for = None;
        self.issue_create_error = None;
    }

    /// Host-derived aux-screen data (archived list, diff/files/terminal/
    /// PR views, workflow definitions, server config summary) belongs to
    /// the connected server, so disconnect/forget/unauthorized drops it;
    /// typed draft text (terminal input, files path) is kept.
    fn reset_aux_state(&mut self) {
        self.archived_threads.clear();
        self.archived_loaded = false;
        self.archived_error = None;
        self.thread_diff = None;
        self.thread_diff_for = None;
        self.thread_diff_error = None;
        self.run_diff = None;
        self.run_diff_for = None;
        self.run_diff_error = None;
        self.files_entries.clear();
        self.files_text = None;
        self.files_error = None;
        self.files_loaded_for = None;
        self.files_image = None;
        self.files_image_path = None;
        self.files_archive = None;
        self.files_epub = None;
        self.files_note = None;
        self.reset_terminal_state();
        self.pr_forge = None;
        self.pr_items.clear();
        self.pr_error = None;
        self.pr_loaded_for = None;
        self.pr_detail_ref = None;
        self.pr_detail = None;
        self.pr_activity = None;
        self.pr_detail_error = None;
        self.pr_label_candidates = None;
        self.pr_reviewer_candidates = None;
        self.pr_picker = None;
        self.pr_edit = None;
        self.reset_devices_state();
        self.workflow_definitions = None;
        self.workflows_loaded = false;
        self.workflows_error = None;
        self.workflow_runs = None;
        self.workflow_runs_loaded = false;
        self.workflow_runs_error = None;
        self.workflow_questions.clear();
        self.workflow_questions_loaded = false;
        self.selected_workflow_run = None;
        self.workflow_run_detail = None;
        self.workflow_run_error = None;
        self.workflow_run_notice = None;
        self.thread_undo = None;
        self.schedules.clear();
        self.schedules_loaded = false;
        self.schedules_error = None;
        self.server_config = None;
        self.server_config_loaded = false;
        self.server_config_error = None;
        self.keybindings.clear();
        self.keybindings_loaded = false;
        self.diag_processes = None;
        self.diag_history = None;
        self.diag_history_error = None;
        self.diag_host = None;
        self.diag_error = None;
        self.diag_loaded = false;
        self.palette_open = false;
        self.palette_query.clear();
        self.awareness_devices.clear();
        self.awareness_deliveries.clear();
        self.awareness_activity = None;
        self.awareness_error = None;
        self.awareness_notice = None;
        self.awareness_loaded = false;
    }

    fn fetch_archived_threads(&mut self) {
        if self.busy("archived") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("archived".into());
        self.spawn(Command::ArchivedThreads {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    fn restore_thread(&mut self, thread_id: i64) {
        self.set_thread_archived_now(thread_id, false);
    }

    fn archive_thread(&mut self, thread_id: i64) {
        self.set_thread_archived_now(thread_id, true);
    }

    fn set_thread_archived_now(&mut self, thread_id: i64, archived: bool) {
        let key = format!("restore:{thread_id}");
        if self.busy(&key) || self.read_only() || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert(key);
        self.spawn(Command::RestoreThread {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            archived,
            generation,
        });
    }

    /// Cumulative horizontal swipe distance for a row drag: egui's
    /// per-frame `drag_delta` is too small to threshold reliably, so
    /// the press origin is remembered in egui temp data.
    fn row_swipe_delta(&mut self, ui: &egui::Ui, id: i64, response: &egui::Response) -> f32 {
        let key = egui::Id::new(("row-swipe-origin", id));
        if response.drag_started() {
            let origin = ui
                .input(|input| input.pointer.interact_pos())
                .map(|pos| pos.x)
                .unwrap_or(0.0);
            ui.ctx().data_mut(|data| data.insert_temp(key, origin));
        }
        if response.drag_stopped() {
            let origin: Option<f32> = ui.ctx().data_mut(|data| data.get_temp(key));
            ui.ctx().data_mut(|data| data.remove::<f32>(key));
            let current = ui
                .input(|input| input.pointer.interact_pos())
                .map(|pos| pos.x)
                .unwrap_or(0.0);
            return origin.map(|origin| current - origin).unwrap_or(0.0);
        }
        0.0
    }

    /// Archive/restore undo bar (upstream thread undo): shown for a
    /// few seconds after an archive or restore from a list.
    fn show_thread_undo(&mut self, ui: &mut egui::Ui) {
        let Some((thread_id, archived, title, at)) = self.thread_undo.clone() else {
            return;
        };
        if at.elapsed() > std::time::Duration::from_secs(8) {
            self.thread_undo = None;
            return;
        }
        let verb = if archived { "Archived" } else { "Restored" };
        let mut undo = false;
        let mut dismiss = false;
        ui.horizontal(|ui| {
            ui.label(format!("{verb} \u{201c}{title}\u{201d}"));
            if big_button(ui, "Undo", true) {
                undo = true;
            }
            if ui.small_button("×").clicked() {
                dismiss = true;
            }
        });
        if dismiss {
            self.thread_undo = None;
        } else if undo {
            self.thread_undo = None;
            self.set_thread_archived_now(thread_id, !archived);
        }
    }

    fn fetch_thread_diff(&mut self, thread_id: i64) {
        if self.busy("thread-git") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("thread-git".into());
        self.spawn(Command::ThreadGit {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            ignore_whitespace: self.thread_diff_ignore_ws,
            generation,
        });
    }

    fn open_run_diff(&mut self, thread_id: i64, run_id: i64) {
        self.run_diff = None;
        self.run_diff_error = None;
        self.run_diff_for = Some((thread_id, run_id));
        self.screen = Screen::ThreadRunDiff { thread_id, run_id };
        self.fetch_run_diff_now(thread_id, run_id);
    }

    fn fetch_run_diff_now(&mut self, thread_id: i64, run_id: i64) {
        if self.busy("run-diff") || !self.ready() {
            return;
        }
        self.pending.insert("run-diff".into());
        self.spawn(Command::RunDiff {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            run_id,
            generation: self.generation,
        });
    }

    fn restore_run(&mut self, thread_id: i64, run_id: i64) {
        if self.busy("restore-run") || self.read_only() || !self.ready() {
            return;
        }
        self.pending.insert("restore-run".into());
        self.spawn(Command::RestoreRun {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            run_id,
            generation: self.generation,
        });
    }

    /// Close any open file preview (text / image / archive / EPUB / note).
    fn clear_file_preview(&mut self) {
        self.files_text = None;
        self.files_image = None;
        self.files_image_path = None;
        self.files_archive = None;
        self.files_epub = None;
        self.files_note = None;
    }

    fn fetch_thread_files(&mut self, thread_id: i64, path: String, file: bool) {
        if self.busy("thread-files") || !self.ready() {
            return;
        }
        if file && image_kind_for_path(&path).is_some() {
            if self.busy("thread-image") {
                return;
            }
            self.files_path = path.clone();
            self.clear_file_preview();
            self.files_image_path = Some(path.clone());
            self.files_error = None;
            self.pending.insert("thread-image".into());
            self.spawn(Command::ThreadImage {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                thread_id,
                path,
                generation: self.generation,
            });
            return;
        }
        if file && (is_zip_path(&path) || is_epub_path(&path)) {
            if self.busy("thread-file-bytes") {
                return;
            }
            self.files_path = path.clone();
            self.clear_file_preview();
            self.files_error = None;
            self.pending.insert("thread-file-bytes".into());
            self.spawn(Command::ThreadFileBytes {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                thread_id,
                path,
                generation: self.generation,
            });
            return;
        }
        if file {
            if let Some(note) = unsupported_preview_note(&path) {
                self.files_path = path;
                self.clear_file_preview();
                self.files_note = Some(note.to_string());
                self.files_error = None;
                return;
            }
        }
        let generation = self.generation;
        self.pending.insert("thread-files".into());
        self.files_path = path.clone();
        self.spawn(Command::ThreadFiles {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            path,
            file,
            generation,
        });
    }

    fn fetch_workflows(&mut self) {
        if !self.ready() {
            return;
        }
        let generation = self.generation;
        if !self.workflows_loaded && !self.busy("workflows") {
            self.pending.insert("workflows".into());
            self.spawn(Command::WorkflowDefinitions {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                generation,
            });
        }
        if !self.workflow_runs_loaded && !self.busy("workflow-runs") {
            self.pending.insert("workflow-runs".into());
            self.spawn(Command::WorkflowRuns {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                generation,
            });
        }
        if !self.workflow_questions_loaded && !self.busy("workflow-questions") {
            self.pending.insert("workflow-questions".into());
            self.spawn(Command::WorkflowQuestions {
                origin: self.origin.clone().expect("ready implies origin"),
                token: self.token.clone(),
                generation,
            });
        }
    }

    fn fetch_workflow_run_detail(&mut self, run_id: &str) {
        if self.busy("workflow-run") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("workflow-run".into());
        self.spawn(Command::WorkflowRunDetail {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            run_id: run_id.to_string(),
            generation,
        });
    }

    fn open_workflow_run(&mut self, run_id: &str) {
        self.selected_workflow_run = Some(run_id.to_string());
        self.workflow_run_detail = None;
        self.workflow_run_error = None;
        self.workflow_run_notice = None;
        self.workflow_answer_reason.clear();
        self.screen = Screen::WorkflowRun;
        self.fetch_workflow_run_detail(run_id);
    }

    fn fetch_schedules_now(&mut self) {
        if self.busy("schedules") || !self.ready() {
            return;
        }
        self.schedules_loaded = true;
        self.pending.insert("schedules".into());
        self.spawn(Command::Schedules {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation: self.generation,
        });
    }

    fn refresh_schedules(&mut self) {
        self.schedules_loaded = false;
        self.fetch_schedules_now();
    }

    fn stop_schedule_now(&mut self, thread_id: i64, schedule_id: i64) {
        if self.busy("schedule-stop") || self.read_only() || !self.ready() {
            return;
        }
        self.pending.insert("schedule-stop".into());
        self.spawn(Command::StopSchedule {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            schedule_id,
            generation: self.generation,
        });
    }

    fn refresh_workflows(&mut self) {
        self.workflows_loaded = false;
        self.workflow_runs_loaded = false;
        self.workflow_questions_loaded = false;
        self.fetch_workflows();
    }

    fn fetch_usage(&mut self) {
        if self.busy("usage") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("usage".into());
        self.spawn(Command::UsageSummary {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    /// Host-derived terminal data belongs to the connected server/thread,
    /// so a disconnect/forget/rejected session drops the snapshot; the
    /// typed command draft is kept like the composer text.
    fn reset_terminal_state(&mut self) {
        self.stop_terminal_stream();
        self.terminal_for = None;
        self.terminal_session = None;
        self.terminal_list.clear();
        self.terminal_selected = None;
        self.terminal_inputs.clear();
        self.terminal_loaded_for = None;
        self.terminal_error = None;
        self.last_terminal_at = None;
        self.terminal_last_resize = None;
        self.terminal_last_resize_at = None;
    }

    /// Signal the live terminal stream (if any) to wind down.
    fn stop_terminal_stream(&mut self) {
        if let Some(cancel) = &self.terminal_stream_cancel {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.terminal_stream_cancel = None;
        self.terminal_stream_for = None;
    }

    /// The terminal the pane is showing (default terminal when the list
    /// has not resolved a selection yet).
    fn terminal_selected_id(&self) -> String {
        self.terminal_selected
            .clone()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| "default".to_string())
    }

    /// Upsert one session view into the tab list (matched by id).
    fn upsert_terminal_list(&mut self, view: &TerminalSessionView) {
        let id = view.id_or_default();
        match self
            .terminal_list
            .iter_mut()
            .find(|existing| existing.id_or_default() == id)
        {
            Some(existing) => *existing = view.clone(),
            None => self.terminal_list.push(view.clone()),
        }
    }

    /// First unused `term-N` id for a new terminal on this thread.
    fn next_terminal_id(&self) -> String {
        let existing: HashSet<String> = self
            .terminal_list
            .iter()
            .map(|view| view.id_or_default())
            .collect();
        let mut n = 2;
        loop {
            let candidate = format!("term-{n}");
            if !existing.contains(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Load the current thread values into the settings editor.
    fn open_thread_settings(&mut self, thread_id: i64) {
        let thread = self
            .snapshot
            .as_ref()
            .filter(|snapshot| snapshot.thread.id == thread_id)
            .map(|snapshot| snapshot.thread.clone())
            .or_else(|| {
                self.threads
                    .iter()
                    .find(|thread| thread.id == thread_id)
                    .cloned()
            });
        if let Some(thread) = thread {
            self.settings_runtime_mode = thread.runtime_mode().to_string();
            self.settings_title = thread.title;
            self.settings_provider = thread.provider;
            self.settings_model = thread.model.unwrap_or_default();
            self.settings_writable = thread.writable;
            self.runtime_limits = Vec::new();
            self.runtime_limits_error = None;
            self.runtime_limits_for = None;
        }
        self.error = None;
        self.notice = None;
        self.screen = Screen::ThreadSettings(thread_id);
    }

    fn save_thread_settings(&mut self) {
        let Screen::ThreadSettings(thread_id) = self.screen else {
            return;
        };
        if self.busy("thread-settings") || self.read_only() || !self.ready() {
            return;
        }
        if self.settings_title.trim().is_empty() {
            self.error = Some("Thread title is required.".into());
            return;
        }
        if self.settings_provider.trim().is_empty() {
            self.error = Some("Choose a provider.".into());
            return;
        }
        self.pending.insert("thread-settings".into());
        self.spawn(Command::ThreadSettingsSave {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            title: self.settings_title.trim().to_string(),
            provider: self.settings_provider.clone(),
            model: self.settings_model.trim().to_string(),
            writable: self.settings_writable,
            generation: self.generation,
        });
    }

    fn reset_devices_state(&mut self) {
        self.devices = None;
        self.devices_error = None;
        self.device_for = None;
        self.device_selected = None;
        self.device_frame = None;
        self.device_frame_at = None;
        self.device_frame_error = None;
        self.last_devices_at = None;
        self.device_text.clear();
    }

    /// Enter the Devices screen for a thread (upstream opens the device
    /// panel from the thread header). `device.list` never boots anything.
    fn open_devices(&mut self, thread_id: i64) {
        if self.device_for != Some(thread_id) {
            self.reset_devices_state();
        }
        self.device_for = Some(thread_id);
        self.screen = Screen::ThreadDevices(thread_id);
        self.error = None;
        self.notice = None;
        self.refresh_devices();
    }

    fn refresh_devices(&mut self) {
        if self.busy("devices") || !self.ready() {
            return;
        }
        self.pending.insert("devices".into());
        self.last_devices_at = Some(Instant::now());
        self.spawn(Command::Devices {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation: self.generation,
        });
    }

    fn begin_device(&mut self, device_id: String, platform: String) {
        let Some(thread_id) = self.device_for else {
            return;
        };
        if self.busy("device-session") || self.read_only() || !self.ready() {
            return;
        }
        self.pending.insert("device-session".into());
        self.spawn(Command::DeviceOpen {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            device_id,
            platform,
            generation: self.generation,
        });
    }

    fn end_device(&mut self, device_id: Option<String>) {
        let Some(thread_id) = self.device_for else {
            return;
        };
        if self.busy("device-session") || self.read_only() || !self.ready() {
            return;
        }
        self.pending.insert("device-session".into());
        self.spawn(Command::DeviceClose {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            device_id,
            generation: self.generation,
        });
    }

    fn send_device_action(&mut self, action: serde_json::Value) {
        let (Some(thread_id), Some(device_id)) =
            (self.device_for, self.device_selected.clone())
        else {
            return;
        };
        if self.busy("device-action") || self.read_only() || !self.ready() {
            return;
        }
        self.pending.insert("device-action".into());
        self.spawn(Command::DeviceAction {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            device_id,
            action,
            generation: self.generation,
        });
    }

    /// Whether this thread is archived (host refuses terminal operations
    /// except close). Read from the snapshot when present, else the list.
    fn thread_archived(&self, thread_id: i64) -> bool {
        if let Some(snapshot) = &self.snapshot
            && snapshot.thread.id == thread_id
        {
            return snapshot.thread.archived;
        }
        self.threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|t| t.archived)
    }

    fn thread_cwd(&self, thread_id: i64) -> Option<String> {
        if let Some(snapshot) = &self.snapshot
            && snapshot.thread.id == thread_id
        {
            return Some(snapshot.thread.cwd.clone());
        }
        self.threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.cwd.clone())
    }

    /// Enter the terminal for a thread (upstream pushes the terminal
    /// route from the thread screen's menu). Switching threads drops the
    /// previous snapshot and draft, exactly like `select_thread`.
    fn open_terminal(&mut self, thread_id: i64) {
        if self.terminal_for != Some(thread_id) {
            self.reset_terminal_state();
        }
        self.terminal_for = Some(thread_id);
        self.error = None;
        self.notice = None;
        self.terminal_error = None;
        self.screen = Screen::ThreadTerminal(thread_id);
        self.fetch_terminal_sessions_now(thread_id);
    }

    fn fetch_terminal_sessions_now(&mut self, thread_id: i64) {
        if self.busy("terminal-sessions") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("terminal-sessions".into());
        self.spawn(Command::TerminalSessions {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn fetch_terminal_session_now(&mut self, thread_id: i64) {
        if self.busy("terminal-session") || self.busy("terminal-action") || !self.ready() {
            return;
        }
        let generation = self.generation;
        let terminal_id = self.terminal_selected_id();
        self.last_terminal_at = Some(Instant::now());
        self.pending.insert("terminal-session".into());
        self.spawn(Command::TerminalSession {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            terminal_id,
            generation,
        });
    }

    /// (Re)start the SSE stream for the selected terminal when the
    /// running stream does not already cover it. Called every frame the
    /// terminal screen renders; no-ops while a matching stream lives.
    fn ensure_terminal_stream(&mut self, thread_id: i64) {
        if !self.ready() || self.screen != Screen::ThreadTerminal(thread_id) {
            return;
        }
        let terminal_id = self.terminal_selected_id();
        if self.terminal_stream_for == Some((thread_id, terminal_id.clone())) {
            return;
        }
        self.stop_terminal_stream();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.terminal_stream_cancel = Some(cancel.clone());
        self.terminal_stream_for = Some((thread_id, terminal_id.clone()));
        self.spawn(Command::TerminalStream {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            terminal_id,
            generation: self.generation,
            cancel,
        });
    }

    /// Run one terminal mutation on the selected terminal.
    fn try_terminal_action(&mut self, command: TerminalCommand) {
        let terminal_id = self.terminal_selected_id();
        self.try_terminal_action_for(&terminal_id, command);
    }

    /// Run one terminal mutation (open / type / Ctrl+C / resize / close)
    /// addressed at `terminal_id`. Read-only sessions and archived
    /// threads are refused locally with the host's own wording; the
    /// host enforces both regardless. Resize failures stay silent (the
    /// next frame retries with the same target size).
    fn try_terminal_action_for(&mut self, terminal_id: &str, command: TerminalCommand) {
        if self.busy("terminal-action") || self.busy("terminal-session") {
            return;
        }
        let Some(thread_id) = self.terminal_for else {
            return;
        };
        if self.screen != Screen::ThreadTerminal(thread_id) {
            return;
        }
        let is_resize = matches!(command, TerminalCommand::Resize { .. });
        if !terminal_can_operate(self.access.as_deref()) {
            if !is_resize {
                self.terminal_error = Some(
                    "Read-only session — terminal controls are disabled here \
                     (the host enforces this too). You can still view the output."
                        .into(),
                );
            }
            return;
        }
        if self.thread_archived(thread_id)
            && command != TerminalCommand::Close
            && !is_resize
        {
            self.terminal_error = Some("Restore this thread before using the terminal.".into());
            return;
        }
        if let TerminalCommand::Resize { rows, columns } = &command {
            if *rows == 0 || *columns == 0 {
                return;
            }
        }
        let command = match command {
            TerminalCommand::Input(text) => match normalize_terminal_input(&text) {
                Ok(normalized) => TerminalCommand::Input(normalized),
                Err(message) => {
                    self.terminal_error = Some(message);
                    return;
                }
            },
            other => other,
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        let generation = self.generation;
        if let TerminalCommand::Resize { rows, columns } = &command {
            self.terminal_last_resize = Some((terminal_id.to_string(), *rows, *columns));
            self.terminal_last_resize_at = Some(Instant::now());
        }
        self.pending.insert("terminal-action".into());
        self.spawn(Command::TerminalAction {
            origin,
            token: self.token.clone(),
            thread_id,
            terminal_id: terminal_id.to_string(),
            command,
            generation,
        });
    }

    /// Open the detail screen for one PR row (ref resolved from the
    /// thread's project + forge info, falling back to the row's URL —
    /// the forge-info endpoint carries no repository for GitHub).
    fn open_pull_request_detail(&mut self, thread_id: i64, row: &PullRequestView) {
        let from_url = pr_repository_from_url(&row.url);
        let repository = self
            .pr_forge
            .as_ref()
            .and_then(|forge| forge.repository.clone())
            .map(|repo| repo.trim().to_string())
            .filter(|repo| !repo.is_empty())
            .or_else(|| from_url.as_ref().map(|(repo, _)| repo.clone()));
        let Some(repository) = repository else {
            self.notice = Some(
                "Repository unknown for this checkout — cannot open the pull request detail."
                    .to_string(),
            );
            return;
        };
        let Some(project_id) = self.thread_project_id(thread_id) else {
            self.notice =
                Some("Project unknown for this thread — cannot open the pull request detail.".to_string());
            return;
        };
        let number = row.number;
        let host = self
            .pr_forge
            .as_ref()
            .and_then(|forge| forge.host.clone())
            .map(|host| host.trim().to_string())
            .filter(|host| !host.is_empty())
            .or_else(|| from_url.map(|(_, host)| host));
        self.pr_detail_ref = Some(PullRequestRefView {
            project_id,
            repository,
            number,
            host,
        });
        self.pr_detail = None;
        self.pr_activity = None;
        self.pr_detail_error = None;
        self.pr_label_candidates = None;
        self.pr_reviewer_candidates = None;
        self.pr_picker = None;
        self.pr_edit = None;
        self.pr_edit_draft.clear();
        self.screen = Screen::PullRequestDetail(thread_id);
        self.fetch_pr_bundle();
    }

    fn pr_ref_for_spawn(&self) -> Option<(Url, PullRequestRefView)> {
        let reference = self.pr_detail_ref.clone()?;
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return None;
        };
        Some((origin, reference))
    }

    /// Fetch detail + activity for the open PR (each single-flight).
    fn fetch_pr_bundle(&mut self) {
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        let generation = self.generation;
        if !self.busy("pr-detail") {
            self.pending.insert("pr-detail".into());
            self.spawn(Command::PrDetailFetch {
                origin: origin.clone(),
                token: self.token.clone(),
                reference: reference.clone(),
                generation,
            });
        }
        if !self.busy("pr-activity") {
            self.pending.insert("pr-activity".into());
            self.spawn(Command::PrActivityFetch {
                origin,
                token: self.token.clone(),
                reference,
                generation,
            });
        }
    }

    fn fetch_pr_candidates(&mut self) {
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        let generation = self.generation;
        match self.pr_picker {
            Some(PrPicker::Labels) if !self.busy("pr-label-candidates") => {
                self.pending.insert("pr-label-candidates".into());
                self.spawn(Command::PrLabelCandidates {
                    origin,
                    token: self.token.clone(),
                    reference,
                    generation,
                });
            }
            Some(PrPicker::Reviewers) if !self.busy("pr-reviewer-candidates") => {
                self.pending.insert("pr-reviewer-candidates".into());
                self.spawn(Command::PrReviewerCandidates {
                    origin,
                    token: self.token.clone(),
                    reference,
                    generation,
                });
            }
            _ => {}
        }
    }

    fn pr_mutation_blocked(&mut self) -> bool {
        if self.busy("pr-mutation") {
            return true;
        }
        if !self.ready() || self.origin.is_none() {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            true
        } else {
            false
        }
    }

    fn pr_post_comment(&mut self) {
        if self.pr_mutation_blocked() {
            return;
        }
        if self.pr_compose.trim().is_empty() {
            self.pr_detail_error = Some("Comment text is empty.".to_string());
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrCommentPost {
            origin,
            token: self.token.clone(),
            reference,
            body: self.pr_compose.clone(),
            generation: self.generation,
        });
    }

    fn pr_update_comment(&mut self, comment_id: &str, kind: &str) {
        if self.pr_mutation_blocked() {
            return;
        }
        if self.pr_edit_draft.trim().is_empty() {
            self.pr_detail_error = Some("Comment text is empty.".to_string());
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrCommentUpdate {
            origin,
            token: self.token.clone(),
            reference,
            comment_id: comment_id.to_string(),
            kind: kind.to_string(),
            body: self.pr_edit_draft.clone(),
            generation: self.generation,
        });
    }

    fn pr_reply(&mut self, thread_id: &str) {
        if self.pr_mutation_blocked() {
            return;
        }
        let draft = self
            .pr_reply_drafts
            .get(thread_id)
            .cloned()
            .unwrap_or_default();
        if draft.trim().is_empty() {
            self.pr_detail_error = Some("Reply text is empty.".to_string());
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrThreadReply {
            origin,
            token: self.token.clone(),
            reference,
            thread_id: thread_id.to_string(),
            body: draft,
            generation: self.generation,
        });
    }

    fn pr_submit_review_action(&mut self, verdict: &str) {
        if self.pr_mutation_blocked() {
            return;
        }
        if verdict != "approve" && self.pr_review_body.trim().is_empty() {
            self.pr_detail_error =
                Some("A comment or request-changes review needs text.".to_string());
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrSubmitReview {
            origin,
            token: self.token.clone(),
            reference,
            verdict: verdict.to_string(),
            body: self.pr_review_body.clone(),
            generation: self.generation,
        });
    }

    fn pr_toggle_label(&mut self, label: &str, applied: bool) {
        if self.pr_mutation_blocked() {
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrSetLabel {
            origin,
            token: self.token.clone(),
            reference,
            label: label.to_string(),
            applied,
            generation: self.generation,
        });
    }

    fn pr_toggle_reviewer(&mut self, reviewer_id: &str, requested: bool) {
        if self.pr_mutation_blocked() {
            return;
        }
        let Some((origin, reference)) = self.pr_ref_for_spawn() else {
            return;
        };
        self.pending.insert("pr-mutation".into());
        self.spawn(Command::PrRequestReviewer {
            origin,
            token: self.token.clone(),
            reference,
            reviewer_id: reviewer_id.to_string(),
            requested,
            generation: self.generation,
        });
    }

    fn fetch_thread_prs(&mut self, thread_id: i64) {
        if self.busy("thread-prs") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("thread-prs".into());
        self.spawn(Command::ThreadPullRequests {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn fetch_server_config(&mut self) {
        if self.server_config_loaded || self.busy("server-config") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("server-config".into());
        self.spawn(Command::ServerConfig {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_runtime_limits(&mut self) {
        if !self.ready() || self.busy("runtime-limits") {
            return;
        }
        let provider = self.settings_provider.clone();
        if provider.trim().is_empty() {
            return;
        }
        self.runtime_limits_for = Some(provider.clone());
        self.pending.insert("runtime-limits".into());
        self.spawn(Command::RuntimeLimits {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            instance_id: provider,
            generation: self.generation,
        });
    }

    fn fetch_thread_search(&mut self) {
        if !self.ready() || self.busy("thread-search") {
            return;
        }
        let query = self.threads_search.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.search_hits_for.clone_from(&query);
        self.pending.insert("thread-search".into());
        self.spawn(Command::ThreadSearch {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            query,
            generation: self.generation,
        });
    }

    /// Listing identity for caching/refetch decisions:
    /// `kind|scope|state|<applied search>`.
    fn issue_list_identity(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.issue_kind.as_deref().unwrap_or_default(),
            self.issue_scope,
            self.issue_state_filter,
            self.issue_applied_search
        )
    }

    fn fetch_issue_trackers(&mut self) {
        if self.issue_trackers_loaded || self.busy("issue-trackers") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("issue-trackers".into());
        self.spawn(Command::IssueTrackers {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_tracker_probe(&mut self, kind: &str) {
        let key = format!("issue-probe:{kind}");
        if self.busy(&key) || !self.ready() {
            return;
        }
        if self.issue_probes.iter().any(|p| p.tracker == kind) {
            return;
        }
        if self.issue_probe_notes.iter().any(|(k, _)| k == kind) {
            return;
        }
        let generation = self.generation;
        self.pending.insert(key);
        self.spawn(Command::TrackerProbe {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind: kind.to_owned(),
            generation,
        });
    }

    /// Fetch one listing page for the currently selected scope. A first
    /// page (`append=false`) replaces the rows; continuations append.
    fn fetch_issue_list(&mut self, append: bool) {
        if self.busy("issue-list") || !self.ready() {
            return;
        }
        let (Some(kind), false) = (self.issue_kind.clone(), self.issue_scope.trim().is_empty())
        else {
            return;
        };
        let cursor = if append {
            self.issue_next_cursor.clone()
        } else {
            None
        };
        if append && cursor.is_none() {
            return;
        }
        let query = if self.issue_applied_search.trim().is_empty() {
            None
        } else {
            Some(self.issue_applied_search.trim().to_owned())
        };
        let generation = self.generation;
        self.pending.insert("issue-list".into());
        self.spawn(Command::ScopeIssues {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            scope: self.issue_scope.clone(),
            state: self.issue_state_filter.clone(),
            query,
            cursor,
            append,
            generation,
        });
    }

    fn fetch_issue_detail_now(&mut self) {
        if self.busy("issue-detail") || !self.ready() {
            return;
        }
        let (Some(kind), Some(key)) = (self.issue_kind.clone(), self.issue_key.clone()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("issue-detail".into());
        self.spawn(Command::IssueDetail {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            key,
            generation,
        });
    }

    /// Shared guard for issue mutations: single-flight, connected,
    /// and writable. Returns the (kind, scope, key) addressing triple.
    fn issue_mutation_target(&mut self) -> Option<(String, String, String)> {
        if self.busy("issue-mutation") || self.busy("issue-create") {
            return None;
        }
        if !self.ready() || self.origin.is_none() {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return None;
        }
        let (Some(kind), Some(key)) = (self.issue_kind.clone(), self.issue_key.clone()) else {
            return None;
        };
        if self.issue_scope.trim().is_empty() {
            return None;
        }
        Some((kind, self.issue_scope.clone(), key))
    }

    fn post_issue_comment(&mut self) {
        if self.read_only() {
            self.issue_detail_error =
                Some("Read-only session — commenting is disabled here.".to_string());
            return;
        }
        if self.issue_comment_draft.trim().is_empty() {
            self.issue_detail_error = Some("Comment text is empty.".to_string());
            return;
        }
        let Some((kind, scope, key)) = self.issue_mutation_target() else {
            return;
        };
        self.pending.insert("issue-mutation".into());
        self.spawn(Command::IssueComment {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            scope,
            key,
            body: self.issue_comment_draft.clone(),
            generation: self.generation,
        });
    }

    fn save_issue_edit(&mut self) {
        if self.read_only() {
            self.issue_detail_error =
                Some("Read-only session — editing is disabled here.".to_string());
            return;
        }
        let Some((kind, scope, key)) = self.issue_mutation_target() else {
            return;
        };
        let title = self.issue_edit_title.trim().to_string();
        if title.is_empty() {
            self.issue_detail_error = Some("Title is empty.".to_string());
            return;
        }
        self.pending.insert("issue-mutation".into());
        self.spawn(Command::IssueUpdate {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            scope,
            key,
            title: Some(title),
            body: Some(self.issue_edit_body.clone()),
            labels: Some(split_issue_list_field(&self.issue_edit_labels)),
            assignees: Some(split_issue_list_field(&self.issue_edit_assignees)),
            generation: self.generation,
        });
    }

    fn set_issue_state_now(&mut self, state: &str) {
        if self.read_only() {
            self.issue_detail_error =
                Some("Read-only session — state changes are disabled here.".to_string());
            return;
        }
        let Some((kind, scope, key)) = self.issue_mutation_target() else {
            return;
        };
        self.pending.insert("issue-mutation".into());
        self.spawn(Command::IssueSetState {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            scope,
            key,
            state: state.to_string(),
            generation: self.generation,
        });
    }

    fn open_issue_create(&mut self) {
        self.issue_create_scope = self.issue_scope.clone();
        self.issue_create_error = None;
        self.screen = Screen::IssueCreate;
    }

    fn submit_issue_create(&mut self) {
        if self.busy("issue-create") || self.busy("issue-mutation") {
            return;
        }
        if self.read_only() {
            self.issue_create_error =
                Some("Read-only session — creating issues is disabled here.".to_string());
            return;
        }
        if self.issue_create_title.trim().is_empty() {
            self.issue_create_error = Some("Title is empty.".to_string());
            return;
        }
        let Some(kind) = self.issue_kind.clone() else {
            self.issue_create_error = Some("No tracker selected.".to_string());
            return;
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        self.pending.insert("issue-create".into());
        self.spawn(Command::IssueCreate {
            origin,
            token: self.token.clone(),
            kind,
            scope: self.issue_create_scope.clone(),
            title: self.issue_create_title.clone(),
            body: self.issue_create_body.clone(),
            labels: split_issue_list_field(&self.issue_create_labels),
            assignees: split_issue_list_field(&self.issue_create_assignees),
            generation: self.generation,
        });
    }

    fn fetch_older_comments_now(&mut self) {
        if self.busy("issue-comments") || !self.ready() {
            return;
        }
        let (Some(kind), Some(key), Some(cursor)) = (
            self.issue_kind.clone(),
            self.issue_key.clone(),
            self.issue_older_cursor.clone(),
        ) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("issue-comments".into());
        self.spawn(Command::OlderIssueComments {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            kind,
            key,
            cursor,
            generation,
        });
    }

    /// Enter the listing for a discovered (or typed) scope.
    fn open_issue_scope(&mut self, kind: &str, scope: &str) {
        self.issue_kind = Some(kind.to_owned());
        self.issue_scope = scope.trim().to_owned();
        self.issue_items.clear();
        self.issue_next_cursor = None;
        self.issue_list_loaded_for = None;
        self.issue_list_error = None;
        self.issue_applied_search = self.issue_search.trim().to_owned();
        self.error = None;
        self.notice = None;
        self.screen = Screen::IssueList;
    }

    /// Enter the read-only detail for a listing row (upstream pushes the
    /// `Issue` route with the row as its initial summary; here the detail
    /// fetch is the only source, so a failure shows honestly).
    fn open_issue_detail(&mut self, summary: &IssueSummaryView) {
        self.issue_kind = Some(summary.tracker.clone());
        self.issue_scope = summary.scope.clone();
        self.issue_key = Some(summary.key.clone());
        self.issue_detail = None;
        self.issue_detail_for = None;
        self.issue_detail_error = None;
        self.issue_older_comments.clear();
        self.issue_older_cursor = None;
        self.issue_older_error = None;
        self.issue_list_loaded_for = Some(self.issue_list_identity());
        self.error = None;
        self.notice = None;
        self.screen = Screen::IssueDetail;
    }

    fn set_new_task_project(&mut self, project_id: i64) {
        self.new_task_project_id = Some(project_id);
        self.new_task_branch = BranchDestination::ProjectFolder;
        self.new_task_branch_name_input.clear();
        self.clear_branch_list();
    }

    fn new_task_project(&self) -> Option<Project> {
        let id = self.new_task_project_id?;
        self.projects.iter().find(|p| p.id == id).cloned()
    }

    /// Open the new-task draft, optionally pinned to a project (entered from
    /// that project's thread list). The provider defaults to the first
    /// available one the host reported, like the web draft composer.
    fn open_new_task(&mut self, project_id: Option<i64>) {
        if matches!(self.screen, Screen::Projects | Screen::Threads(_)) {
            self.new_task_return = self.screen;
        }
        if let Some(id) = project_id {
            self.set_new_task_project(id);
        }
        let provider_still_valid = self
            .new_task_provider_id
            .as_ref()
            .is_some_and(|id| self.providers.iter().any(|p| &p.id == id));
        if !provider_still_valid {
            self.new_task_provider_id = self
                .providers
                .iter()
                .find(|p| p.available)
                .or_else(|| self.providers.first())
                .map(|p| p.id.clone());
        }
        self.error = None;
        self.notice = None;
        self.screen = Screen::NewTask;
    }

    fn fallback_thread_for_project(&self, project_id: i64) -> Option<i64> {
        let project = self.projects.iter().find(|p| p.id == project_id)?;
        self.threads
            .iter()
            .find(|t| t.project_id == project_id && t.cwd == project.path)
            .map(|t| t.id)
    }

    fn fetch_branches(&mut self) {
        if self.busy("branches") || !self.ready() {
            return;
        }
        let Some(project) = self.new_task_project() else {
            return;
        };
        let fallback_thread_id = self.fallback_thread_for_project(project.id);
        let generation = self.generation;
        self.pending.insert("branches".into());
        self.spawn(Command::Branches {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            project_id: project.id,
            project_path: project.path,
            fallback_thread_id,
            generation,
        });
    }

    fn try_create_task(&mut self) {
        if self.busy("create-task") {
            return;
        }
        if self.read_only() {
            self.set_error(
                "Read-only session — creating tasks is disabled here \
                            (the host enforces this too).",
            );
            return;
        }
        let known: Option<&[ProviderInfo]> =
            (!self.providers.is_empty()).then_some(&self.providers);
        let request = match build_new_thread_request(
            self.new_task_project_id,
            &self.new_task_branch,
            &self.new_task_title,
            &self.new_task_prompt,
            self.new_task_provider_id.as_deref().unwrap_or_default(),
            &self.new_task_model,
            self.new_task_writable,
            known,
        ) {
            Ok(request) => request,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        let prompt =
            (!self.new_task_prompt.trim().is_empty()).then(|| self.new_task_prompt.clone());
        let generation = self.generation;
        self.pending.insert("create-task".into());
        self.spawn(Command::CreateTask {
            origin,
            token: self.token.clone(),
            request,
            prompt,
            generation,
        });
    }

    // -- add-project flow (PARITY §3: upstream `AddProject*` screens) --------

    /// Open the Add-project source chooser, remembering where Back goes
    /// (Projects, or the new-task project picker when entered from there).
    fn open_add_project(&mut self, ret: Screen) {
        self.add_project_return = ret;
        self.error = None;
        self.notice = None;
        self.screen = Screen::AddProject;
    }

    /// Move to the clone-destination screen for a resolved remote (upstream
    /// push to `AddProjectDestination`), seeding the destination path to
    /// `~/<repo>` like upstream's browse-path seed.
    fn enter_clone_destination(&mut self, remote_url: String, title: String) {
        let dir_name = get_clone_directory_name(&remote_url);
        let dir_name = if dir_name.is_empty() {
            get_clone_directory_name(&title)
        } else {
            dir_name
        };
        self.add_remote_url = remote_url;
        self.add_repo_title = title;
        self.add_clone_path = if dir_name.is_empty() {
            "~/".to_owned()
        } else {
            clone_destination_path("~", &dir_name)
        };
        self.browse_entries.clear();
        self.browse_partial.clear();
        self.browse_loaded_partial.clear();
        self.browse_note = None;
        self.error = None;
        self.screen = Screen::AddProjectDestination;
    }

    /// A project was added/created/cloned: make it resolvable locally at
    /// once (the host list refresh confirms it in the background, the way
    /// upstream waits for the project to reach the client store), then
    /// open a new-task draft pitched at it — including when the flow was
    /// entered from the new-task project chooser, whose in-memory draft
    /// text is retained.
    fn after_project_added(&mut self, project: Project, notice: String) {
        if let Some(existing) = self
            .projects
            .iter_mut()
            .find(|p| p.id == project.id || p.path == project.path)
        {
            *existing = project.clone();
        } else {
            self.projects.push(project.clone());
        }
        let project_id = project.id;
        self.notice = Some(notice);
        self.error = None;
        self.refresh_lists();
        self.open_new_task(Some(project_id));
    }

    fn fetch_discovery(&mut self) {
        if self.source_providers_loaded || self.busy("discover-providers") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("discover-providers".into());
        self.spawn(Command::DiscoverProviders {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    fn fetch_new_projects_root(&mut self) {
        if self.new_projects_root_loaded || self.busy("new-projects-root") || !self.ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("new-projects-root".into());
        self.spawn(Command::NewProjectsRoot {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation,
        });
    }

    /// Path field of whichever Add-project screen is showing (local folder
    /// vs. clone destination); empty elsewhere.
    fn add_path_input(&self) -> &str {
        match self.screen {
            Screen::AddProjectLocal => &self.add_local_path,
            Screen::AddProjectDestination => &self.add_clone_path,
            _ => "",
        }
    }

    fn set_add_path_input(&mut self, value: String) {
        match self.screen {
            Screen::AddProjectLocal => self.add_local_path = value,
            Screen::AddProjectDestination => self.add_clone_path = value,
            _ => {}
        }
    }

    /// Fetch the folder listing for the currently typed path when it (or
    /// the screen) changed since the last request. Single-flight; stale
    /// replies are dropped in `drain_messages`.
    fn sync_browse_fetch(&mut self) {
        if !self.ready() || self.busy("browse-folders") {
            return;
        }
        let typed = self.add_path_input().trim().to_owned();
        let partial = if typed.is_empty() {
            "~/".to_owned()
        } else {
            typed
        };
        if partial == self.browse_partial {
            return;
        }
        self.browse_partial = partial.clone();
        let generation = self.generation;
        self.pending.insert("browse-folders".into());
        self.spawn(Command::BrowseFolders {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            partial_path: partial,
            generation,
        });
    }

    fn add_project_not_ready(&mut self) -> bool {
        if self.ready() {
            return false;
        }
        self.set_error("Not connected. Reconnect from the Connection screen.");
        self.screen = Screen::Connection;
        true
    }

    fn try_add_local_project(&mut self) {
        if self.busy("add-local-project") {
            return;
        }
        if self.read_only() {
            self.set_error(
                "Read-only session — adding projects is disabled here \
                 (the host enforces this too).",
            );
            return;
        }
        if let Err(message) = resolve_add_project_path(&self.add_local_path) {
            self.set_error(message);
            return;
        }
        if self.add_project_not_ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("add-local-project".into());
        self.spawn(Command::AddLocalProject {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            raw_path: self.add_local_path.clone(),
            known_projects: self.projects.clone(),
            generation,
        });
    }

    fn try_create_new_project(&mut self) {
        if self.busy("create-new-project") {
            return;
        }
        if self.read_only() {
            self.set_error(
                "Read-only session — creating projects is disabled here \
                 (the host enforces this too).",
            );
            return;
        }
        let name = match clean_new_project_name(&self.add_new_name) {
            Ok(name) => name,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        if self.add_project_not_ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("create-new-project".into());
        self.spawn(Command::CreateNewProject {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            name,
            generation,
        });
    }

    fn try_clone_project(&mut self) {
        if self.busy("clone-project") {
            return;
        }
        if self.read_only() {
            self.set_error(
                "Read-only session — cloning projects is disabled here \
                 (the host enforces this too).",
            );
            return;
        }
        if self.add_remote_url.trim().is_empty() {
            self.set_error("No repository selected. Go back and enter one first.");
            return;
        }
        if let Err(message) = resolve_add_project_path(&self.add_clone_path) {
            self.set_error(message);
            return;
        }
        if self.add_project_not_ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("clone-project".into());
        self.spawn(Command::CloneProject {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            remote_url: self.add_remote_url.clone(),
            destination: self.add_clone_path.clone(),
            known_projects: self.projects.clone(),
            generation,
        });
    }

    fn try_lookup_or_continue(&mut self) {
        if self.busy("lookup-repository") {
            return;
        }
        if self.add_source == "url" {
            match normalize_clone_url(&self.add_repo_input) {
                Ok(url) => {
                    let title = url.clone();
                    self.enter_clone_destination(url, title);
                }
                Err(message) => self.set_error(message),
            }
            return;
        }
        let provider = self.add_source.clone();
        let repository = match validate_repository_input(&provider, &self.add_repo_input) {
            Ok(repository) => repository,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        if self.add_project_not_ready() {
            return;
        }
        let generation = self.generation;
        self.pending.insert("lookup-repository".into());
        self.spawn(Command::LookupRepository {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            provider,
            repository,
            generation,
        });
    }

    /// Upstream `FolderBrowser`: the folders of the directory the typed
    /// path points into (`..` + entries), tapped to fill the path field.
    /// Hidden folders stay hidden unless the typed filter starts with `.`
    /// (see `visible_folder_entries`).
    fn show_folder_browser(&mut self, ui: &mut egui::Ui, cloning: bool) {
        self.sync_browse_fetch();
        let input = self.add_path_input().to_owned();
        let directory = browse_directory_path(&input);
        let parent = path_parent(&directory);
        let entries = visible_folder_entries(
            &self.browse_entries.clone(),
            &browse_filter_for_path(&input),
        );
        let loaded =
            self.browse_loaded_partial == self.browse_partial && !self.browse_partial.is_empty();
        let note = self.browse_note.clone();
        let loading = self.busy("browse-folders");

        ui.heading("Browse folders");
        if loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading folders…");
            });
        }
        if let Some(note) = &note {
            ui.colored_label(Color32::from_rgb(230, 170, 60), note.as_str());
            if cloning && note.contains("read_directory_failed") {
                ui.small("This folder does not exist yet. Cloning creates it.");
            }
        }
        let mut chosen_path: Option<String> = None;
        if let Some(parent) = &parent
            && big_button(ui, format!("..\n{parent}"), true)
        {
            chosen_path = Some(format!("{parent}/"));
        }
        if loaded && !loading && entries.is_empty() && note.is_none() {
            ui.label("No folders here.");
        }
        let salt = match self.screen {
            Screen::AddProjectDestination => "add-project-clone-browse",
            _ => "add-project-local-browse",
        };
        egui::ScrollArea::vertical()
            .id_salt(salt)
            .auto_shrink([false, false])
            .max_height(320.0)
            .show(ui, |ui| {
                for entry in &entries {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(entry.name.clone()).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 56.0)),
                        )
                        .clicked()
                    {
                        chosen_path = Some(entry.full_path.clone());
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(path) = chosen_path {
            self.set_add_path_input(path);
        }
    }

    fn provider_label(&self, kind: &str) -> String {
        self.source_providers
            .iter()
            .find(|provider| provider.kind == kind)
            .map_or_else(|| kind.to_owned(), |provider| provider.label.clone())
    }

    fn show_add_project(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some("‹ Back"), &self.tr("add_project"), false);
        if back {
            self.screen = self.add_project_return;
            return;
        }
        self.fetch_discovery();
        let read_only = self.read_only();
        let providers = self.source_providers.clone();
        let discovering = self.busy("discover-providers");
        let discovery_note = self.source_providers_note.clone();

        egui::ScrollArea::vertical()
            .id_salt("add-project")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.small(
                    "One environment — the connected server. Projects are \
                     created on that host, not on this device.",
                );
                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "Read-only session — this connection cannot add projects \
                         (the host enforces this too).",
                    );
                }
                if let Some(note) = &discovery_note {
                    ui.colored_label(Color32::from_rgb(230, 170, 60), note.as_str());
                }
                ui.add_space(8.0);
                if big_button(
                    ui,
                    "New project\nStart a new Git repository from a name",
                    !read_only,
                ) {
                    self.error = None;
                    self.screen = Screen::AddProjectNew;
                }
                if big_button(
                    ui,
                    format!(
                        "Local folder\n{}",
                        if read_only {
                            "This connection cannot add projects."
                        } else {
                            "Browse a folder on disk"
                        }
                    ),
                    !read_only,
                ) {
                    self.error = None;
                    self.screen = Screen::AddProjectLocal;
                }
                if big_button(ui, "Git URL\nClone from a remote URL", !read_only) {
                    self.add_source = "url".to_owned();
                    self.add_repo_input.clear();
                    self.error = None;
                    self.screen = Screen::AddProjectRepository;
                }
                if discovering {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking providers on the host…");
                    });
                }
                // Available providers first (upstream sorts by readiness).
                let mut ordered = providers.clone();
                ordered.sort_by_key(|provider| !provider.available);
                for provider in &ordered {
                    let subtitle = if read_only {
                        "This connection cannot clone projects.".to_owned()
                    } else if provider.available {
                        format!(
                            "Clone a {} repository — look up owner/repository",
                            provider.label
                        )
                    } else {
                        provider
                            .detail
                            .clone()
                            .unwrap_or_else(|| "Not available on the host.".to_owned())
                    };
                    if big_button(
                        ui,
                        format!("{} repository\n{subtitle}", provider.label),
                        !read_only && provider.available,
                    ) {
                        self.add_source = provider.kind.clone();
                        self.add_repo_input.clear();
                        self.error = None;
                        self.screen = Screen::AddProjectRepository;
                    }
                }
                ui.small(
                    "Cloning runs `git clone` on the host and registers the \
                     result here. Provider lookup on this server builds the \
                     clone URL from owner/repository — it does not prove the \
                     repository exists or that the host is signed in; a bad \
                     or private repository fails at clone time with the host \
                     git error.",
                );
            });
    }

    fn show_add_project_new(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some("‹ Add project"), "New project", false);
        if back {
            self.screen = Screen::AddProject;
            return;
        }
        self.fetch_new_projects_root();
        let read_only = self.read_only();
        let creating = self.busy("create-new-project");
        let name_empty = self.add_new_name.trim().is_empty();
        let root = self.new_projects_root.clone();
        let preview = match &root {
            Some(root) if name_empty => format!("Goes in {}", root.trim_end_matches('/')),
            Some(root) => format!(
                "Creates {}/{}… (the host appends a short random suffix)",
                root.trim_end_matches('/'),
                new_project_slug(self.add_new_name.trim())
            ),
            None => "Created under the host's new-projects folder (the exact path \
                 is shown after creation)."
                .to_owned(),
        };

        egui::ScrollArea::vertical()
            .id_salt("add-project-new")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.label("Project name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_new_name)
                        .hint_text("Project name")
                        .desired_width(f32::INFINITY),
                );
                ui.small(preview);
                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "Read-only session — creating projects is disabled here \
                         (the host enforces this too).",
                    );
                }
                ui.add_space(8.0);
                if creating {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Creating project on the host…");
                    });
                } else if big_button(ui, "Create project", !read_only && !name_empty) {
                    self.try_create_new_project();
                }
                ui.small(
                    "The host creates the folder, initialises a Git repository \
                     there, and makes a first commit. Publishing it as a \
                     private forge repository (upstream's toggle) is not \
                     offered here — publish from the host app afterwards.",
                );
                if big_button(
                    ui,
                    "Add existing project\nOpen a folder or clone a repository",
                    true,
                ) {
                    self.screen = Screen::AddProject;
                }
            });
    }

    fn show_add_project_local(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some("‹ Add project"), "Local folder", false);
        if back {
            self.screen = Screen::AddProject;
            return;
        }
        let read_only = self.read_only();
        let submitting = self.busy("add-local-project");
        let path_empty = self.add_local_path.trim().is_empty();

        egui::ScrollArea::vertical()
            .id_salt("add-project-local")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "This connection cannot add projects.",
                    );
                }
                ui.label("Folder path (on the host)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_local_path)
                        .hint_text("~/projects/my-app")
                        .desired_width(f32::INFINITY),
                );
                ui.small(
                    "An absolute path, or ~/… resolved against the host home \
                     directory. The folder must already exist on the host; a \
                     folder that is already a project opens as that project \
                     instead of being added twice.",
                );
                if submitting {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Adding project…");
                    });
                } else if big_button(ui, "Add project", !read_only && !path_empty) {
                    self.try_add_local_project();
                }
                ui.add_space(8.0);
                self.show_folder_browser(ui, false);
            });
    }

    fn show_add_project_repository(&mut self, ui: &mut egui::Ui) {
        let is_url = self.add_source == "url";
        let title = if is_url {
            "Git URL".to_owned()
        } else {
            format!("{} repository", self.provider_label(&self.add_source))
        };
        let (back, _) = self.top_bar(ui, Some("‹ Add project"), &title, false);
        if back {
            self.screen = Screen::AddProject;
            return;
        }
        let submitting = self.busy("lookup-repository");
        let input_empty = self.add_repo_input.trim().is_empty();
        let hint = if is_url {
            "https://example.com/org/repo.git"
        } else {
            "owner/repository"
        };

        egui::ScrollArea::vertical()
            .id_salt("add-project-repository")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.label(if is_url {
                    "Repository URL — a full git URL, an scp-like address \
                     (git@host:owner/repo), a local path, or owner/repository"
                } else {
                    "Repository as owner/repository"
                });
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_repo_input)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                );
                if submitting {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking up…");
                    });
                } else if big_button(
                    ui,
                    if is_url {
                        "Continue"
                    } else {
                        "Lookup repository"
                    },
                    !input_empty,
                ) {
                    self.try_lookup_or_continue();
                }
                ui.small(if is_url {
                    "Cloning runs on the host; SSH or private repositories use \
                     whatever credentials the host's git already has."
                } else {
                    "Lookup asks the host for the clone URL; this server \
                     synthesises it from the provider host, so existence and \
                     host sign-in are only proven by the clone itself."
                });
            });
    }

    fn show_add_project_destination(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some("‹ Repository"), "Clone destination", false);
        if back {
            self.screen = Screen::AddProjectRepository;
            return;
        }
        let read_only = self.read_only();
        let submitting = self.busy("clone-project");
        let path_empty = self.add_clone_path.trim().is_empty();
        let remote_empty = self.add_remote_url.trim().is_empty();
        let repo_title = self.add_repo_title.clone();
        let remote_url = self.add_remote_url.clone();

        egui::ScrollArea::vertical()
            .id_salt("add-project-destination")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.group(|ui| {
                    ui.strong(if repo_title.is_empty() {
                        remote_url.as_str()
                    } else {
                        repo_title.as_str()
                    });
                    ui.add(
                        egui::Label::new(RichText::new(remote_url.clone()).size(15.0))
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                });
                if remote_empty {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "No repository selected — go back and enter one first.",
                    );
                }
                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "This connection cannot clone projects.",
                    );
                }
                ui.label("Clone destination (on the host)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.add_clone_path)
                        .hint_text("~/projects/my-repo")
                        .desired_width(f32::INFINITY),
                );
                if submitting {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            "Cloning on the host… (large repositories can take \
                             a while; the host's git timeout applies)",
                        );
                    });
                } else if big_button(
                    ui,
                    "Clone project",
                    !read_only && !path_empty && !remote_empty,
                ) {
                    self.try_clone_project();
                }
                ui.small(
                    "Cloning creates the folder if needed, runs `git clone` \
                     on the host, then registers it as a project and opens a \
                     new task for it. A destination that is already a \
                     registered project is refused instead of overwritten.",
                );
                ui.add_space(8.0);
                self.show_folder_browser(ui, true);
            });
    }

    // -- issues inbox + read-only detail (PARITY §3: upstream `features/issues`) --

    fn show_issues(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("projects"))), &self.tr("issues"), false);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        self.fetch_issue_trackers();
        let trackers = self.issue_trackers.clone();
        let probes = self.issue_probes.clone();
        let probe_notes = self.issue_probe_notes.clone();
        let loaded = self.issue_trackers_loaded;
        let note = self.issue_trackers_note.clone();
        let discovering = self.busy("issue-trackers");
        let read_only = self.read_only();

        let mut chosen_scope: Option<(String, String)> = None;
        let mut retry_discovery = false;
        let mut retry_probe: Option<String> = None;

        egui::ScrollArea::vertical()
            .id_salt("issues")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.small("Select a team or project.");
                if read_only {
                    ui.small("Read-only access");
                }
                if discovering {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Discovering trackers on the host…");
                    });
                }
                if let Some(note) = &note {
                    ui.colored_label(Color32::from_rgb(230, 170, 60), note.as_str());
                    if big_button(ui, "Retry tracker discovery", true) {
                        retry_discovery = true;
                    }
                }
                if loaded && trackers.is_empty() && note.is_none() && !discovering {
                    ui.label("This host reports no issue trackers.");
                }
                let mut first = true;
                for tracker in &trackers {
                    if !first {
                        ui.add_space(10.0);
                        ui.separator();
                    }
                    first = false;
                    ui.heading(tracker.label());
                    if !tracker.host.trim().is_empty() {
                        ui.small(format!("Host: {}", tracker.host));
                    }
                    if !tracker.configured {
                        ui.label(
                            tracker
                                .detail
                                .as_deref()
                                .unwrap_or("Not configured on the host."),
                        );
                        continue;
                    }
                    let kind = tracker.tracker.clone();
                    if let Some(probe) = probes.iter().find(|p| p.tracker == kind) {
                        let mut who = format!("Signed in as {}", probe.account);
                        if let Some(workspace) = &probe.workspace
                            && !workspace.trim().is_empty()
                        {
                            who.push_str(&format!(" · {workspace}"));
                        }
                        ui.small(who);
                        if probe.scopes.is_empty() {
                            ui.label("No teams or projects found for this account.");
                        }
                        for scope in &probe.scopes {
                            let subtitle = if scope.name.trim().is_empty()
                                || scope.name.trim() == scope.key.trim()
                            {
                                "Browse issues".to_owned()
                            } else {
                                format!("{} — Browse issues", scope.name)
                            };
                            if big_button(ui, format!("{}\n{subtitle}", scope.key), true) {
                                chosen_scope = Some((kind.clone(), scope.key.clone()));
                            }
                            ui.add_space(4.0);
                        }
                    } else if self.busy(&format!("issue-probe:{kind}")) {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Checking scopes…");
                        });
                    } else if let Some((_, probe_note)) =
                        probe_notes.iter().find(|(k, _)| *k == kind)
                    {
                        ui.colored_label(Color32::from_rgb(230, 170, 60), probe_note.as_str());
                        if big_button(ui, "Retry scope lookup", true) {
                            retry_probe = Some(kind.clone());
                        }
                    }
                    // Typed-scope fallback (the host web form allows the same):
                    // useful when a probe fails or lists nothing, and harmless
                    // otherwise — a bad key fails honestly at listing time.
                    ui.label(format!("Or enter a {} team/project key:", tracker.label()));
                    let input = self.issue_scope_inputs.entry(kind.clone()).or_default();
                    ui.add(
                        egui::TextEdit::singleline(input)
                            .hint_text("ENG")
                            .desired_width(f32::INFINITY),
                    );
                    let typed = self
                        .issue_scope_inputs
                        .get(&kind)
                        .map(|value| value.trim().to_owned())
                        .unwrap_or_default();
                    if big_button(ui, "Browse issues in this scope", !typed.is_empty()) {
                        chosen_scope = Some((kind.clone(), typed));
                    }
                }
            });

        if retry_discovery {
            self.issue_trackers_loaded = false;
            self.issue_trackers_note = None;
            self.issue_probes.clear();
            self.issue_probe_notes.clear();
            self.fetch_issue_trackers();
        }
        if let Some(kind) = retry_probe {
            self.issue_probe_notes.retain(|(k, _)| *k != kind);
            self.fetch_tracker_probe(&kind);
        }
        if let Some((kind, scope)) = chosen_scope {
            match clean_issue_scope(&scope) {
                Ok(scope) => self.open_issue_scope(&kind, &scope),
                Err(message) => self.set_error(message),
            }
        }
    }

    fn show_issue_list(&mut self, ui: &mut egui::Ui) {
        let title = if self.issue_scope.trim().is_empty() {
            "Issues".to_owned()
        } else {
            self.issue_scope.clone()
        };
        let (back, _) = self.top_bar(ui, Some("‹ Issues"), &title, false);
        if back {
            self.screen = Screen::Issues;
            return;
        }
        if self.issue_kind.is_none() || self.issue_scope.trim().is_empty() {
            ui.label("No tracker scope selected. Pick a tracker scope first.");
            if big_button(ui, "‹ Tracker scopes", true) {
                self.screen = Screen::Issues;
            }
            return;
        }

        // Fetch the first page when the identity (kind|scope|state|search)
        // has not been loaded yet; an error pins the identity so this does
        // not refetch in a loop — Retry clears it.
        let identity = self.issue_list_identity();
        if self.issue_list_loaded_for.as_deref() != Some(identity.as_str())
            && !self.busy("issue-list")
        {
            self.fetch_issue_list(false);
        }

        let kind_label = tracker_label(self.issue_kind.as_deref().unwrap_or_default());
        let items = self.issue_items.clone();
        let has_more = self.issue_next_cursor.is_some();
        let list_error = self.issue_list_error.clone();
        let loading = self.busy("issue-list");
        let loaded = self.issue_list_loaded_for.is_some();
        let state_filter = self.issue_state_filter.clone();
        let applied_search = self.issue_applied_search.clone();

        let mut chosen: Option<IssueSummaryView> = None;
        let mut load_more = false;
        let mut retry_list = false;
        let mut new_state: Option<String> = None;
        let mut apply_search = false;
        let mut new_issue_clicked = false;

        egui::ScrollArea::vertical()
            .id_salt("issue-list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.small(format!(
                    "{kind_label} · {} · {}",
                    self.issue_scope,
                    issue_state_filter_label(&state_filter)
                ));
                if !self.read_only()
                    && big_button(ui, "+ New issue", true)
                {
                    new_issue_clicked = true;
                }
                ui.horizontal_wrapped(|ui| {
                    for value in ["open", "closed", "all"] {
                        let selected = state_filter == value;
                        if ui
                            .add(
                                egui::Button::new(issue_state_filter_label(value))
                                    .selected(selected)
                                    .min_size(egui::vec2(110.0, 48.0)),
                            )
                            .clicked()
                            && !selected
                        {
                            new_state = Some(value.to_owned());
                        }
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut self.issue_search)
                        .hint_text("Search issues…")
                        .desired_width(f32::INFINITY),
                );
                if big_button(
                    ui,
                    "Search",
                    self.issue_search.trim() != applied_search.trim(),
                ) {
                    apply_search = true;
                }
                ui.add_space(6.0);
                if loading && items.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading issues…");
                    });
                }
                if let Some(error) = &list_error {
                    ui.colored_label(Color32::from_rgb(230, 90, 70), error.as_str());
                    if big_button(ui, "Retry", !loading) {
                        retry_list = true;
                    }
                } else if loaded && !loading && items.is_empty() {
                    ui.label("No matching issues.");
                    ui.small(
                        "Nothing in this scope matches the current state/search. \
                         Try the other states above, clear the search, or pick a \
                         different scope from the Issues screen.",
                    );
                }
                for issue in &items {
                    let key_text = if issue.display_key.trim().is_empty() {
                        issue.key.as_str()
                    } else {
                        issue.display_key.as_str()
                    };
                    let mut subtitle = String::new();
                    if !issue.state.name.trim().is_empty() {
                        subtitle.push_str(&issue.state.name);
                    }
                    if !issue.updated_at.trim().is_empty() {
                        if !subtitle.is_empty() {
                            subtitle.push_str(" · ");
                        }
                        subtitle.push_str(&format!("updated {}", issue.updated_at));
                    }
                    subtitle.push_str(&format!(" · 💬 {}", issue.comment_count));
                    let mut label = format!("{key_text} {}\n{subtitle}", issue.title);
                    if !issue.labels.is_empty() {
                        let labels: Vec<String> = issue
                            .labels
                            .iter()
                            .map(|l| l.name.clone())
                            .filter(|name| !name.trim().is_empty())
                            .collect();
                        if !labels.is_empty() {
                            label.push_str(&format!("\nLabels: {}", labels.join(", ")));
                        }
                    }
                    if !issue.assignees.is_empty() {
                        let people: Vec<String> =
                            issue.assignees.iter().map(|a| a.display()).collect();
                        label.push_str(&format!("\nAssignees: {}", people.join(", ")));
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(18.0))
                                .min_size(egui::vec2(ui.available_width(), 72.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(issue.clone());
                    }
                    ui.add_space(8.0);
                }
                if loading && !items.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading more…");
                    });
                } else if has_more && big_button(ui, "Load more", true) {
                    load_more = true;
                }
            });

        if let Some(value) = new_state {
            self.issue_state_filter = value;
            self.issue_items.clear();
            self.issue_next_cursor = None;
            self.issue_list_loaded_for = None;
            self.issue_list_error = None;
        }
        if apply_search {
            self.issue_applied_search = self.issue_search.trim().to_owned();
            self.issue_items.clear();
            self.issue_next_cursor = None;
            self.issue_list_loaded_for = None;
            self.issue_list_error = None;
        }
        if retry_list {
            self.issue_list_loaded_for = None;
            self.issue_list_error = None;
        }
        if load_more {
            self.fetch_issue_list(true);
        }
        if let Some(summary) = chosen {
            self.open_issue_detail(&summary);
        }
        if new_issue_clicked {
            self.open_issue_create();
        }
    }

    fn show_issue_create(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some(&format!("‹ {}", self.issue_scope)), "New issue", false);
        if back {
            self.screen = Screen::IssueList;
            return;
        }
        let tracker_label = tracker_label(self.issue_kind.as_deref().unwrap_or_default());
        let busy = self.busy("issue-create");
        let mut create_clicked = false;
        egui::ScrollArea::vertical()
            .id_salt("issue-create")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                ui.small(format!("{tracker_label} · new issue"));
                if self.read_only() {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "Read-only session — creating issues is disabled here (the host enforces this too).",
                    );
                }
                if let Some(error) = &self.issue_create_error {
                    ui.colored_label(
                        Color32::from_rgb(230, 90, 70),
                        RichText::new(error).size(17.0),
                    );
                }
                ui.add_space(8.0);
                ui.small("Scope (team/project key)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.issue_create_scope)
                        .desired_width(f32::INFINITY),
                );
                ui.small("Title");
                ui.add(
                    egui::TextEdit::singleline(&mut self.issue_create_title)
                        .hint_text("Issue title")
                        .desired_width(f32::INFINITY),
                );
                ui.small("Description");
                ui.add(
                    egui::TextEdit::multiline(&mut self.issue_create_body)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                ui.small("Labels (comma-separated)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.issue_create_labels)
                        .desired_width(f32::INFINITY),
                );
                ui.small("Assignees (comma-separated logins/names)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.issue_create_assignees)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                if busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Creating issue…");
                    });
                }
                if big_button(ui, "Create issue", !self.read_only() && !busy) {
                    create_clicked = true;
                }
            });
        if create_clicked {
            self.submit_issue_create();
        }
    }

    fn show_issue_detail(&mut self, ui: &mut egui::Ui) {
        let detail_title = self
            .issue_detail
            .as_ref()
            .map(|d| {
                if d.summary.display_key.trim().is_empty() {
                    d.summary.key.clone()
                } else {
                    d.summary.display_key.clone()
                }
            })
            .or_else(|| self.issue_key.clone())
            .unwrap_or_else(|| "Issue".to_owned());
        let back_label = if self.issue_scope.trim().is_empty() {
            "‹ Issues".to_owned()
        } else {
            format!("‹ {}", self.issue_scope)
        };
        let (back, _) = self.top_bar(ui, Some(&back_label), &detail_title, false);
        if back {
            self.screen = Screen::IssueList;
            return;
        }
        if self.issue_key.is_none() {
            ui.label("No issue selected. Open one from a scope listing first.");
            if big_button(ui, "‹ Issues", true) {
                self.screen = Screen::Issues;
            }
            return;
        }

        // Fetch once per selected issue; an error pins the identity (Retry
        // clears it) instead of refetching in a loop.
        let identity = format!(
            "{}|{}",
            self.issue_kind.as_deref().unwrap_or_default(),
            self.issue_key.as_deref().unwrap_or_default()
        );
        if self.issue_detail_for.as_deref() != Some(identity.as_str())
            && self.issue_detail_error.is_none()
            && !self.busy("issue-detail")
        {
            self.fetch_issue_detail_now();
        }

        let detail = self.issue_detail.clone();
        let detail_error = self.issue_detail_error.clone();
        let older = self.issue_older_comments.clone();
        let has_older = self.issue_older_cursor.is_some();
        let older_error = self.issue_older_error.clone();
        let loading = self.busy("issue-detail");
        let loading_older = self.busy("issue-comments");
        let read_only = self.read_only();
        // Prefill the edit form once per issue (refreshed after edits
        // by clearing `issue_edit_for` in the mutation handler).
        if let Some(current) = &detail
            && self.issue_edit_for.as_deref() != Some(current.summary.key.as_str())
        {
            self.issue_edit_for = Some(current.summary.key.clone());
            self.issue_edit_title = current.summary.title.clone();
            self.issue_edit_body = current.body.clone();
            self.issue_edit_labels = current
                .summary
                .labels
                .iter()
                .map(|l| l.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            self.issue_edit_assignees = current
                .summary
                .assignees
                .iter()
                .map(|a| {
                    if a.login.trim().is_empty() {
                        a.display()
                    } else {
                        a.login.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
        }
        let can_write_issue = !read_only && !self.busy("issue-mutation");

        let mut retry_detail = false;
        let mut load_older = false;
        let mut set_state_action: Option<String> = None;
        let mut post_comment = false;
        let mut save_edit = false;

        egui::ScrollArea::vertical()
            .id_salt("issue-detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                if loading && detail.is_none() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading issue…");
                    });
                }
                if let Some(error) = &detail_error
                    && detail.is_none()
                {
                    ui.colored_label(
                        Color32::from_rgb(230, 90, 70),
                        format!("Couldn't load this issue: {error}"),
                    );
                    if big_button(ui, "Retry", !loading) {
                        retry_detail = true;
                    }
                    return;
                }
                let Some(detail) = &detail else {
                    return;
                };
                let summary = &detail.summary;
                let key_text = if summary.display_key.trim().is_empty() {
                    summary.key.as_str()
                } else {
                    summary.display_key.as_str()
                };
                ui.label(
                    RichText::new(format!("{} {}", key_text, tracker_label(&summary.tracker)))
                        .size(15.0)
                        .color(Color32::from_rgb(150, 150, 150)),
                );
                ui.label(
                    RichText::new(if summary.title.trim().is_empty() {
                        "(untitled issue)"
                    } else {
                        summary.title.as_str()
                    })
                    .size(24.0)
                    .strong(),
                );
                let mut state_line = if summary.state.name.trim().is_empty() {
                    "State: unknown".to_owned()
                } else {
                    format!("State: {}", summary.state.name)
                };
                if !summary.state.category.trim().is_empty() {
                    state_line.push_str(&format!(" ({})", summary.state.category));
                }
                if let Some(reason) = &summary.state.close_reason
                    && !reason.trim().is_empty()
                {
                    state_line.push_str(&format!(" · closed as {reason}"));
                }
                ui.label(state_line);
                let author = summary
                    .author
                    .as_ref()
                    .map_or_else(|| "Unknown author".to_owned(), |a| a.display());
                ui.label(format!("Author: {author}"));
                let mut times: Vec<String> = Vec::new();
                if !summary.created_at.trim().is_empty() {
                    times.push(format!("opened {}", summary.created_at));
                }
                if let Some(closed) = &summary.closed_at
                    && !closed.trim().is_empty()
                {
                    times.push(format!("closed {closed}"));
                }
                if !summary.updated_at.trim().is_empty() {
                    times.push(format!("updated {}", summary.updated_at));
                }
                if !times.is_empty() {
                    ui.small(times.join(" · "));
                }
                if summary.assignees.is_empty() {
                    ui.label("Assignees: none");
                } else {
                    let people: Vec<String> =
                        summary.assignees.iter().map(|a| a.display()).collect();
                    ui.label(format!("Assignees: {}", people.join(", ")));
                }
                if summary.labels.is_empty() {
                    ui.label("Labels: none");
                } else {
                    let labels: Vec<String> =
                        summary.labels.iter().map(|l| l.name.clone()).collect();
                    ui.label(format!("Labels: {}", labels.join(", ")));
                }
                if !summary.url.trim().is_empty() {
                    ui.hyperlink(&summary.url);
                }
                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "Read-only session — viewing only; commenting, editing, and state changes are disabled here (the host enforces this too).",
                    );
                }
                let permissions = &detail.viewer_permissions;
                let mut denied: Vec<&str> = Vec::new();
                if !permissions.comment {
                    denied.push("comment");
                }
                if !permissions.edit {
                    denied.push("edit");
                }
                if !permissions.set_state {
                    denied.push("change state");
                }
                if !permissions.labels {
                    denied.push("edit labels");
                }
                if !permissions.assignees {
                    denied.push("assign people");
                }
                if !denied.is_empty() {
                    ui.small(format!(
                        "Your tracker account cannot {}.",
                        denied.join(", ")
                    ));
                }

                ui.add_space(8.0);
                ui.heading("Description");
                if detail.body.trim().is_empty() {
                    ui.label("(no description)");
                } else {
                    ui.label(RichText::new(detail.body.trim()).size(18.0));
                }

                if permissions.edit && !read_only {
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new("Edit issue")
                        .id_salt("issue-edit")
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.small("Title");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.issue_edit_title)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.small("Description");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.issue_edit_body)
                                    .desired_rows(4)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.small("Labels (comma-separated)");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.issue_edit_labels)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.small("Assignees (comma-separated logins/names)");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.issue_edit_assignees)
                                    .desired_width(f32::INFINITY),
                            );
                            if big_button(ui, "Save changes", can_write_issue) {
                                save_edit = true;
                            }
                        });
                }

                if !detail.reactions.is_empty() {
                    ui.add_space(8.0);
                    ui.heading("Reactions");
                    let parts: Vec<String> = detail
                        .reactions
                        .iter()
                        .map(|r| {
                            let you = if r.viewer_has_reacted { " (you)" } else { "" };
                            format!("{} ×{}{you}", r.content, r.count)
                        })
                        .collect();
                    ui.label(parts.join(" · "));
                }

                if detail.states.len() > 1 {
                    ui.add_space(8.0);
                    ui.heading("Workflow states");
                    if permissions.set_state && !read_only {
                        for state in &detail.states {
                            if state.name == summary.state.name {
                                ui.small(format!("{} (current)", state.name));
                            } else if big_button(
                                ui,
                                format!("Move to {}", state.name),
                                can_write_issue,
                            ) {
                                set_state_action = Some(state.name.clone());
                            }
                        }
                    } else {
                        let parts: Vec<String> = detail
                            .states
                            .iter()
                            .map(|s| {
                                if s.name == summary.state.name {
                                    format!("{} (current)", s.name)
                                } else {
                                    s.name.clone()
                                }
                            })
                            .collect();
                        ui.label(parts.join(" · "));
                    }
                }

                if !detail.linked_pull_requests.is_empty() {
                    ui.add_space(8.0);
                    ui.heading("Linked pull requests");
                    for link in &detail.linked_pull_requests {
                        let mut line =
                            format!("{}#{} {}", link.repository, link.number, link.title);
                        line.push_str(&format!(" · {}", link.state));
                        if link.is_draft {
                            line.push_str(" · draft");
                        }
                        if link.closes_issue {
                            line.push_str(" · closes this issue");
                        }
                        ui.label(line);
                        if !link.url.trim().is_empty() {
                            ui.small(&link.url);
                        }
                    }
                }

                ui.add_space(8.0);
                ui.heading(format!("Comments ({})", summary.comment_count));
                if detail.comments.is_empty() {
                    ui.label("No comments.");
                }
                for comment in &detail.comments {
                    show_issue_comment(ui, comment);
                }
                if let Some(error) = &older_error {
                    ui.colored_label(Color32::from_rgb(230, 170, 60), error.as_str());
                }
                if has_older {
                    if loading_older {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Loading older comments…");
                        });
                    } else if big_button(
                        ui,
                        if older_error.is_some() {
                            "Retry older comments"
                        } else {
                            "Load older comments"
                        },
                        true,
                    ) {
                        load_older = true;
                    }
                }
                if !older.is_empty() {
                    ui.heading("Older comments");
                    for comment in &older {
                        show_issue_comment(ui, comment);
                    }
                }

                if permissions.comment && !read_only {
                    ui.add_space(8.0);
                    ui.heading("Add a comment");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.issue_comment_draft)
                            .hint_text("Write a comment…")
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                    if big_button(ui, "Post comment", can_write_issue) {
                        post_comment = true;
                    }
                }

                if !detail.events.is_empty() {
                    ui.add_space(8.0);
                    ui.heading("Activity");
                    for event in &detail.events {
                        let actor = event
                            .actor
                            .as_ref()
                            .map_or_else(|| "Someone".to_owned(), |a| a.display());
                        let mut line = format!("{actor} · {}", event.kind);
                        if let Some(text) = &event.detail
                            && !text.trim().is_empty()
                        {
                            line.push_str(&format!(": {text}"));
                        }
                        if !event.created_at.trim().is_empty() {
                            line.push_str(&format!(" · {}", event.created_at));
                        }
                        ui.label(line);
                    }
                }
            });

        if retry_detail {
            self.issue_detail_error = None;
            self.issue_detail_for = None;
        }
        if load_older {
            self.fetch_older_comments_now();
        }
        if let Some(state) = set_state_action {
            self.set_issue_state_now(&state);
        } else if save_edit {
            self.save_issue_edit();
        } else if post_comment {
            self.post_issue_comment();
        }
    }

    // -- mutations ----------------------------------------------------------

    fn try_send(&mut self) {
        if self.busy("send") || self.read_only() {
            return;
        }
        let Screen::Thread(thread_id) = self.screen else {
            return;
        };
        let prompt = if self.composer_attachments.is_empty() {
            match validate_prompt(&self.composer) {
                Ok(prompt) => prompt,
                Err(message) => {
                    self.set_error(message);
                    return;
                }
            }
        } else if self.composer.len() > crate::MAX_PROMPT_BYTES {
            self.set_error(format!(
                "Message is too large ({} bytes; limit is {}).",
                self.composer.len(),
                crate::MAX_PROMPT_BYTES
            ));
            return;
        } else {
            self.composer.clone()
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        self.pending_send_text = Some(prompt.clone());
        let generation = self.generation;
        self.pending.insert("send".into());
        if self.composer_attachments.is_empty() {
            self.spawn(Command::Send {
                origin,
                token: self.token.clone(),
                thread_id,
                prompt,
                generation,
            });
        } else {
            self.spawn(Command::SendWithAttachments {
                origin,
                token: self.token.clone(),
                thread_id,
                prompt,
                attachments: self.composer_attachments.clone(),
                generation,
            });
        }
    }

    fn remove_queued_prompt_now(&mut self, thread_id: i64, prompt_id: i64) {
        if self.busy("queue-action") || self.read_only() {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        self.pending.insert("queue-action".into());
        self.spawn(Command::QueueRemove {
            origin,
            token: self.token.clone(),
            thread_id,
            prompt_id,
            generation: self.generation,
        });
    }

    fn start_next_queued_now(&mut self, thread_id: i64) {
        if self.busy("queue-action") || self.read_only() {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            self.set_error("Not connected. Reconnect from the Connection screen.");
            self.screen = Screen::Connection;
            return;
        };
        self.pending.insert("queue-action".into());
        self.spawn(Command::QueueStart {
            origin,
            token: self.token.clone(),
            thread_id,
            generation: self.generation,
        });
    }

    fn try_cancel(&mut self) {
        if self.busy("cancel") || self.read_only() {
            return;
        }
        let Screen::Thread(thread_id) = self.screen else {
            return;
        };
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert("cancel".into());
        self.spawn(Command::Cancel {
            origin,
            token: self.token.clone(),
            thread_id,
            generation,
        });
    }

    fn decide(&mut self, thread_id: i64, request_id: &str, approved: bool) {
        if self.read_only() {
            return;
        }
        let key = format!("approval:{thread_id}:{request_id}");
        if self.busy(&key) {
            return;
        }
        let (Some(origin), true) = (self.origin.clone(), self.ready()) else {
            return;
        };
        let generation = self.generation;
        self.pending.insert(key);
        self.spawn(Command::Approval {
            origin,
            token: self.token.clone(),
            thread_id,
            request_id: request_id.to_owned(),
            approved,
            generation,
        });
    }

    // -- message handling ---------------------------------------------------

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Connect {
                    origin,
                    token,
                    generation,
                    result,
                } => {
                    self.pending.remove("connect");
                    if generation != self.generation {
                        continue;
                    }
                    let kind = self.pending_origin.take();
                    self.origin = Some(origin);
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.token = token;
                            self.token_origin = kind;
                            self.device_id = self.store.profile().and_then(|p| p.device_id);
                            self.access = self.store.profile().and_then(|p| p.access.clone());
                            if kind == Some(TokenOrigin::Manual) {
                                self.access = None;
                                self.device_id = None;
                            }
                            self.error = None;
                            self.notice = Some("Connected.".into());
                            self.apply_lists(data);
                            self.persist();
                            self.screen = Screen::Projects;
                        }
                        Err(error) => {
                            self.connected = false;
                            if error.unauthorized {
                                self.pending_origin = kind;
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Pair {
                    origin,
                    generation,
                    paired,
                    result,
                } => {
                    self.pending.remove("pair");
                    if generation != self.generation {
                        continue;
                    }
                    self.pending_origin.take();
                    match (paired, result) {
                        (Some(pair), Ok(data)) => {
                            self.origin = Some(origin);
                            self.connected = true;
                            self.token = Some(pair.token);
                            self.token_origin = Some(TokenOrigin::Paired);
                            self.device_id = Some(pair.id);
                            self.access = Some(pair.access.clone());
                            self.pair_code_input.clear();
                            self.error = None;
                            self.notice =
                                Some(format!("Paired as device #{} ({}).", pair.id, pair.access));
                            self.apply_lists(data);
                            self.persist();
                            self.screen = Screen::Projects;
                        }
                        (Some(pair), Err(error)) => {
                            // The code was redeemed and the token is real;
                            // save it, but stay on Connection so the user
                            // can retry the connection with it.
                            self.origin = Some(origin);
                            self.token = Some(pair.token);
                            self.token_origin = Some(TokenOrigin::Paired);
                            self.device_id = Some(pair.id);
                            self.access = Some(pair.access);
                            self.pair_code_input.clear();
                            self.persist();
                            self.connected = false;
                            self.set_error(format!(
                                "Paired, but loading server data failed: {}",
                                error.message
                            ));
                        }
                        (None, Err(error)) => {
                            self.connected = false;
                            self.set_error(error.message);
                        }
                        // (Some, Ok) is covered by the first arm.
                        (None, Ok(_)) => unreachable!("lists cannot load without pairing"),
                    }
                }
                Msg::Lists { generation, result } => {
                    self.pending.remove("lists");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(data) => {
                            self.connected = true;
                            self.error = None;
                            self.apply_lists(data);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Threads { generation, result } => {
                    self.pending.remove("threads");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(threads) => {
                            self.threads = threads;
                            self.last_threads_at = Some(Instant::now());
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Snapshot {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("snapshot");
                    if generation != self.generation {
                        continue;
                    }
                    if self.screen != Screen::Thread(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(snapshot) => {
                            if let Some(entry) =
                                self.threads.iter_mut().find(|t| t.id == snapshot.thread.id)
                            {
                                *entry = snapshot.thread.clone();
                            }
                            self.snapshot = Some(snapshot);
                            self.last_snapshot_at = Some(Instant::now());
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Send {
                    thread_id,
                    generation,
                    had_attachments,
                    result,
                } => {
                    self.pending.remove("send");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(accepted) => {
                            self.error = None;
                            self.notice = Some(match (accepted.queued_id, accepted.run_id) {
                                (Some(q), _) => format!("Prompt queued (#{q})."),
                                (None, Some(r)) => format!("Prompt sent (run #{r})."),
                                (None, None) => "Prompt sent.".into(),
                            });
                            if self.pending_send_text.as_deref() == Some(self.composer.as_str()) {
                                self.composer.clear();
                                if had_attachments {
                                    self.composer_attachments.clear();
                                }
                            }
                            self.pending_send_text = None;
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            // Keep the draft so it can be retried.
                            self.pending_send_text = None;
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::QueueRemoved {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("queue-action");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.error = None;
                            self.notice = Some("Queued prompt removed.".into());
                            self.fetch_snapshot(thread_id);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::QueueStarted {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("queue-action");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(accepted) => {
                            self.error = None;
                            self.notice = Some(match accepted.run_id {
                                Some(run) => format!("Queued prompt started (run #{run})."),
                                None => "Queued prompt started.".into(),
                            });
                            self.fetch_snapshot(thread_id);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Cancel {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("cancel");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.error = None;
                            self.notice = Some("Cancel requested.".into());
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Approval {
                    thread_id,
                    request_id,
                    generation,
                    result,
                } => {
                    self.pending
                        .remove(&format!("approval:{thread_id}:{request_id}"));
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.error = None;
                            self.notice = Some("Decision sent.".into());
                            if let Some(snapshot) = &mut self.snapshot
                                && snapshot.thread.id == thread_id
                            {
                                snapshot.approvals.retain(|a| a.request_id != request_id);
                            }
                            if self.screen == Screen::Thread(thread_id) {
                                self.fetch_snapshot(thread_id);
                            }
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::CreateTask { generation, result } => {
                    self.pending.remove("create-task");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(created) => {
                            let thread_id = created.thread.id;
                            self.error = None;
                            match (&created.run, &created.prompt_error) {
                                (_, Some(problem)) => {
                                    self.notice = Some(format!(
                                        "Task #{thread_id} created, but its first prompt \
                                         failed: {problem} (your draft text is kept under \
                                         New task.)"
                                    ));
                                }
                                (Some(run), None) => {
                                    self.notice = Some(format!(
                                        "Task #{thread_id} created and sent (run #{}).",
                                        run.run_id
                                            .map_or_else(|| "?".to_owned(), |id| id.to_string())
                                    ));
                                    self.new_task_prompt.clear();
                                    self.new_task_title.clear();
                                }
                                (None, None) => {
                                    self.notice = Some(format!("Task #{thread_id} created."));
                                    self.new_task_prompt.clear();
                                    self.new_task_title.clear();
                                }
                            }
                            self.refresh_lists();
                            self.select_thread(thread_id);
                        }
                        Err(error) => {
                            // Draft (project/provider/model/branch/prompt) is
                            // untouched so the task can be retried as-is.
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::Branches {
                    project_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("branches");
                    if generation != self.generation {
                        continue;
                    }
                    // Stale answer for a project the user has since changed.
                    if self.new_task_project_id != Some(project_id) {
                        continue;
                    }
                    match result {
                        Ok(data) => {
                            self.branches = data.refs;
                            self.branches_current = data.current_branch.or_else(|| {
                                self.branches
                                    .iter()
                                    .find(|b| b.current)
                                    .map(|b| b.name.clone())
                            });
                            self.branches_is_repo = data.is_repo;
                            self.branches_note = data.note;
                            self.branches_project_id = Some(project_id);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                // Mark loaded so the picker shows the honest
                                // note + typed entry instead of refetch-looping.
                                self.branches_project_id = Some(project_id);
                                self.branches_note = Some(format!(
                                    "Branch list unavailable: {}. You can still type a \
                                     branch name below.",
                                    error.message
                                ));
                            }
                        }
                    }
                }
                Msg::AddLocalProject { generation, result } => {
                    self.pending.remove("add-local-project");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(added) => {
                            let name = if added.project.name.trim().is_empty() {
                                added.project.path.clone()
                            } else {
                                added.project.name.clone()
                            };
                            let notice = if added.already_existed {
                                format!(
                                    "Project already exists: {name} — opened a new \
                                     task for it."
                                )
                            } else {
                                format!("Project added: {name}.")
                            };
                            self.after_project_added(added.project, notice);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::CreateNewProject { generation, result } => {
                    self.pending.remove("create-new-project");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(created) => {
                            let name = created.project.name.clone();
                            let mut notice = format!("Project created: {name}.");
                            if let Some(commit_error) = &created.commit_error {
                                notice.push_str(&format!(
                                    " Created without a first commit: {commit_error}."
                                ));
                            }
                            self.after_project_added(created.project, notice);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::CloneProject { generation, result } => {
                    self.pending.remove("clone-project");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(project) => {
                            let name = if project.name.trim().is_empty() {
                                project.path.clone()
                            } else {
                                project.name.clone()
                            };
                            self.after_project_added(
                                project,
                                format!("Project cloned and added: {name}."),
                            );
                        }
                        Err(error) => {
                            // Typed destination/URL are kept so a failed
                            // clone (or a clone that registered late) can be
                            // retried or added from Local folder instead.
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::LookupRepository { generation, result } => {
                    self.pending.remove("lookup-repository");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(lookup) => {
                            self.error = None;
                            self.enter_clone_destination(lookup.clone_url, lookup.name_with_owner);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(error.message);
                            }
                        }
                    }
                }
                Msg::DiscoverProviders { generation, result } => {
                    self.pending.remove("discover-providers");
                    if generation != self.generation {
                        continue;
                    }
                    // Loaded either way so the source screen does not
                    // refetch in a loop; failures surface as a note while
                    // Git URL / Local / New stay usable.
                    self.source_providers_loaded = true;
                    match result {
                        Ok(providers) => {
                            self.source_providers = providers;
                            self.source_providers_note = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.source_providers_note = Some(format!(
                                    "Provider discovery unavailable: {}. Git URL, \
                                     Local folder, and New project still work.",
                                    error.message
                                ));
                            }
                        }
                    }
                }
                Msg::NewProjectsRoot { generation, result } => {
                    self.pending.remove("new-projects-root");
                    if generation != self.generation {
                        continue;
                    }
                    self.new_projects_root_loaded = true;
                    if let Ok(Some(root)) = result {
                        self.new_projects_root = Some(root);
                    }
                }
                Msg::BrowseFolders {
                    partial_path,
                    generation,
                    result,
                } => {
                    self.pending.remove("browse-folders");
                    if generation != self.generation {
                        continue;
                    }
                    // Stale listing for a path the user has since edited.
                    if self.browse_partial != partial_path {
                        continue;
                    }
                    self.browse_loaded_partial = partial_path;
                    match result {
                        Ok(browse) => {
                            self.browse_entries = browse.entries;
                            self.browse_note = None;
                        }
                        Err(error) => {
                            self.browse_entries.clear();
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.browse_note =
                                    Some(format!("Folder listing unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::IssueTrackers { generation, result } => {
                    self.pending.remove("issue-trackers");
                    if generation != self.generation {
                        continue;
                    }
                    // Loaded either way so the inbox does not refetch in a
                    // loop; failures surface as an inline note + retry.
                    self.issue_trackers_loaded = true;
                    match result {
                        Ok(trackers) => {
                            self.issue_trackers = trackers;
                            self.issue_trackers_note = None;
                            // Probe every configured tracker (single-flight
                            // per kind) so scopes appear without extra taps.
                            let kinds: Vec<String> = self
                                .issue_trackers
                                .iter()
                                .filter(|t| t.configured)
                                .map(|t| t.tracker.clone())
                                .collect();
                            for kind in kinds {
                                self.fetch_tracker_probe(&kind);
                            }
                        }
                        Err(error) => {
                            self.issue_trackers.clear();
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.issue_trackers_note =
                                    Some(format!("Issue trackers unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::TrackerProbe {
                    kind,
                    generation,
                    result,
                } => {
                    self.pending.remove(&format!("issue-probe:{kind}"));
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(probe) => {
                            self.issue_probe_notes.retain(|(k, _)| *k != kind);
                            if let Some(existing) =
                                self.issue_probes.iter_mut().find(|p| p.tracker == kind)
                            {
                                *existing = probe;
                            } else {
                                self.issue_probes.push(probe);
                            }
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.issue_probe_notes.retain(|(k, _)| *k != kind);
                                self.issue_probe_notes.push((
                                    kind,
                                    format!("Scope lookup failed: {}", error.message),
                                ));
                            }
                        }
                    }
                }
                Msg::ScopeIssues {
                    kind,
                    scope,
                    state,
                    append,
                    generation,
                    result,
                } => {
                    self.pending.remove("issue-list");
                    if generation != self.generation {
                        continue;
                    }
                    // Stale page for a scope/state the user has since left.
                    if self.issue_kind.as_deref() != Some(kind.as_str())
                        || self.issue_scope != scope
                        || self.issue_state_filter != state
                    {
                        continue;
                    }
                    match result {
                        Ok(page) => {
                            if append {
                                self.issue_items.extend(page.items);
                            } else {
                                self.issue_items = page.items;
                            }
                            self.issue_next_cursor = page.next_cursor;
                            self.issue_list_loaded_for = Some(self.issue_list_identity());
                            self.issue_list_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else if append {
                                // Keep the rows already on screen; retry is
                                // the same Load-more button.
                                self.issue_list_error =
                                    Some(format!("Loading more issues failed: {}", error.message));
                            } else {
                                self.issue_items.clear();
                                self.issue_next_cursor = None;
                                self.issue_list_loaded_for = Some(self.issue_list_identity());
                                self.issue_list_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::IssueDetail {
                    kind,
                    key,
                    generation,
                    result,
                } => {
                    self.pending.remove("issue-detail");
                    if generation != self.generation {
                        continue;
                    }
                    if self.issue_kind.as_deref() != Some(kind.as_str())
                        || self.issue_key.as_deref() != Some(key.as_str())
                    {
                        continue;
                    }
                    match result {
                        Ok(detail) => {
                            self.issue_older_cursor = detail.comments_cursor.clone();
                            self.issue_detail = Some(detail);
                            self.issue_detail_for = Some(format!("{kind}|{key}"));
                            self.issue_detail_error = None;
                        }
                        Err(error) => {
                            self.issue_detail = None;
                            self.issue_detail_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::OlderIssueComments {
                    kind,
                    key,
                    generation,
                    result,
                } => {
                    self.pending.remove("issue-comments");
                    if generation != self.generation {
                        continue;
                    }
                    if self.issue_kind.as_deref() != Some(kind.as_str())
                        || self.issue_key.as_deref() != Some(key.as_str())
                    {
                        continue;
                    }
                    match result {
                        Ok(page) => {
                            self.issue_older_comments.extend(page.comments);
                            self.issue_older_cursor = page.next_cursor;
                            self.issue_older_error = None;
                        }
                        Err(error) => {
                            self.issue_older_error =
                                Some(format!("Older comments failed: {}", error.message));
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::IssueCreated { generation, result } => {
                    self.pending.remove("issue-create");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(created) => {
                            let key = if created.key.trim().is_empty() {
                                created.display_key.clone()
                            } else {
                                created.key.clone()
                            };
                            self.notice = Some(format!("Issue {key} created."));
                            self.issue_create_title.clear();
                            self.issue_create_body.clear();
                            self.issue_create_labels.clear();
                            self.issue_create_assignees.clear();
                            self.issue_create_error = None;
                            self.issue_key = Some(key);
                            self.issue_detail = None;
                            self.issue_detail_for = None;
                            self.issue_detail_error = None;
                            self.issue_edit_for = None;
                            self.screen = Screen::IssueDetail;
                            self.fetch_issue_detail_now();
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.issue_create_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::IssueMutated {
                    kind,
                    generation,
                    result,
                } => {
                    self.pending.remove("issue-mutation");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.issue_detail_error = None;
                            self.notice = Some(match kind {
                                IssueMutationKind::Comment => "Comment posted.".to_string(),
                                IssueMutationKind::Update => "Issue updated.".to_string(),
                                IssueMutationKind::SetState => "Issue state updated.".to_string(),
                            });
                            if kind == IssueMutationKind::Comment {
                                self.issue_comment_draft.clear();
                            }
                            if kind == IssueMutationKind::Update {
                                self.issue_edit_for = None;
                            }
                            self.fetch_issue_detail_now();
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                // Drafts are kept for retry.
                                self.issue_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::ArchivedThreads { generation, result } => {
                    self.pending.remove("archived");
                    if generation != self.generation {
                        continue;
                    }
                    self.archived_loaded = true;
                    match result {
                        Ok(threads) => {
                            self.archived_threads = threads;
                            self.archived_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.archived_error =
                                    Some(format!("Archived threads unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::RestoreThread {
                    thread_id,
                    archived,
                    generation,
                    result,
                } => {
                    self.pending.remove(&format!("restore:{thread_id}"));
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(restored) => {
                            let title = if restored.title.trim().is_empty() {
                                format!("Thread #{}", restored.id)
                            } else {
                                restored.title.clone()
                            };
                            if archived {
                                self.threads.retain(|t| t.id != thread_id);
                            } else {
                                self.archived_threads.retain(|t| t.id != thread_id);
                            }
                            self.thread_undo = Some((
                                thread_id,
                                archived,
                                title.clone(),
                                std::time::Instant::now(),
                            ));
                            self.notice = Some(format!(
                                "{} “{}”",
                                if archived { "Archived" } else { "Restored" },
                                title
                            ));
                            self.archived_loaded = false;
                            self.refresh_lists();
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.set_error(format!(
                                    "Could not {} the thread: {}",
                                    if archived { "archive" } else { "restore" },
                                    error.message
                                ));
                            }
                        }
                    }
                }
                Msg::ThreadGit {
                    thread_id,
                    ignore_whitespace: _,
                    generation,
                    result,
                } => {
                    self.pending.remove("thread-git");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(view) => {
                            self.thread_diff = Some(view);
                            self.thread_diff_for = Some(thread_id);
                            self.thread_diff_error = None;
                        }
                        Err(error) => {
                            // Record the attempt so the screen does not
                            // refetch in a loop; Refresh retries.
                            self.thread_diff_for = Some(thread_id);
                            self.thread_diff_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::ThreadFiles {
                    thread_id,
                    path,
                    file,
                    generation,
                    result,
                } => {
                    self.pending.remove("thread-files");
                    if generation != self.generation {
                        continue;
                    }
                    // Stale listing for a directory the user has since left.
                    if self.files_path != path {
                        continue;
                    }
                    match result {
                        Ok(ThreadFilesView::Directory { entries }) => {
                            self.files_entries = entries;
                            self.clear_file_preview();
                            self.files_error = None;
                            self.files_loaded_for = Some(thread_id);
                        }
                        Ok(ThreadFilesView::File { text, .. }) => {
                            let text = Some(text);
                            self.clear_file_preview();
                            self.files_text = text;
                            self.files_error = None;
                            self.files_loaded_for = Some(thread_id);
                        }
                        Err(error) => {
                            self.files_loaded_for = Some(thread_id);
                            self.files_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                    let _ = file;
                }
                Msg::ThreadImage {
                    thread_id,
                    path,
                    generation,
                    result,
                } => {
                    self.pending.remove("thread-image");
                    if generation != self.generation || self.files_image_path.as_deref() != Some(&path)
                    {
                        continue;
                    }
                    let _ = thread_id;
                    match result {
                        Ok((width, height, rgba)) => {
                            let image =
                                egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                            self.files_image = Some(self.ctx.load_texture(
                                format!("file-{path}-{}", self.generation),
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                            self.files_error = None;
                        }
                        Err(error) => {
                            self.files_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::ThreadFileBytes {
                    thread_id,
                    path,
                    generation,
                    result,
                } => {
                    self.pending.remove("thread-file-bytes");
                    if generation != self.generation || self.files_path != path {
                        continue;
                    }
                    let _ = thread_id;
                    match result {
                        Ok(bytes) => {
                            if is_epub_path(&path) {
                                match parse_epub(&bytes) {
                                    Ok(chapters) => {
                                        self.files_epub =
                                            Some(FilesEpubState { chapters, open: None });
                                        self.files_error = None;
                                    }
                                    Err(error) => {
                                        self.files_error = Some(error.message.clone());
                                        if error.unauthorized {
                                            self.on_unauthorized(error);
                                        }
                                    }
                                }
                            } else {
                                match parse_zip_entries(&bytes) {
                                    Ok(entries) => {
                                        self.files_archive = Some(FilesArchiveState {
                                            entries,
                                            bytes: std::sync::Arc::new(bytes),
                                            selected: None,
                                            preview_text: None,
                                            preview_image: None,
                                            preview_error: None,
                                        });
                                        self.files_error = None;
                                    }
                                    Err(error) => {
                                        self.files_error = Some(error.message.clone());
                                        if error.unauthorized {
                                            self.on_unauthorized(error);
                                        }
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            self.files_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::WorkflowDefinitions { generation, result } => {
                    self.pending.remove("workflows");
                    if generation != self.generation {
                        continue;
                    }
                    self.workflows_loaded = true;
                    match result {
                        Ok(view) => {
                            self.workflow_definitions = Some(view);
                            self.workflows_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.workflows_error =
                                    Some(format!("Workflows unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::WorkflowRuns { generation, result } => {
                    self.pending.remove("workflow-runs");
                    if generation != self.generation {
                        continue;
                    }
                    self.workflow_runs_loaded = true;
                    match result {
                        Ok(runs) => {
                            self.workflow_runs = Some(runs);
                            self.workflow_runs_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.workflow_runs_error =
                                    Some(format!("Workflow runs unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::WorkflowQuestions { generation, result } => {
                    self.pending.remove("workflow-questions");
                    if generation != self.generation {
                        continue;
                    }
                    self.workflow_questions_loaded = true;
                    if let Ok(questions) = result {
                        self.workflow_questions = questions;
                    }
                }
                Msg::WorkflowRunDetail {
                    run_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("workflow-run");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(detail) => {
                            self.workflow_run_detail = Some(detail);
                            self.workflow_run_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.workflow_run_error =
                                    Some(format!("Could not load the run: {}", error.message));
                            }
                        }
                    }
                    let _ = run_id;
                }
                Msg::WorkflowRunStarted { generation, result } => {
                    self.pending.remove("workflow-run-action");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(run_id) => {
                            self.workflow_runs_loaded = false;
                            self.open_workflow_run(&run_id);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.workflow_run_notice =
                                    Some(format!("Could not start the run: {}", error.message));
                            }
                        }
                    }
                }
                Msg::WorkflowRunAction {
                    run_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("workflow-run-action");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.workflow_run_notice = Some("Done".to_string());
                            self.workflow_run_error = None;
                            self.workflow_runs_loaded = false;
                            self.workflow_questions_loaded = false;
                            self.fetch_workflow_run_detail(&run_id);
                            self.fetch_workflows();
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.workflow_run_error =
                                    Some(format!("The action failed: {}", error.message));
                            }
                        }
                    }
                }
                Msg::UsageSummary { generation, result } => {
                    self.pending.remove("usage");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(totals) => {
                            self.usage_totals = Some(totals);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                            // Best-effort totals: keep the local counts.
                        }
                    }
                }
                Msg::Schedules { generation, result } => {
                    self.pending.remove("schedules");
                    if generation != self.generation {
                        continue;
                    }
                    self.schedules_loaded = true;
                    match result {
                        Ok(schedules) => {
                            self.schedules = schedules;
                            self.schedules_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.schedules_error =
                                    Some(format!("Schedules unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::ScheduleStopped { generation, result } => {
                    self.pending.remove("schedule-stop");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.notice = Some("Schedule stopped.".into());
                            self.refresh_schedules();
                        }
                        Err(error) => {
                            self.schedules_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::TerminalSessions {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("terminal-sessions");
                    if generation != self.generation {
                        continue;
                    }
                    if self.terminal_for != Some(thread_id)
                        || self.screen != Screen::ThreadTerminal(thread_id)
                    {
                        continue;
                    }
                    match result {
                        Ok(sessions) => {
                            self.terminal_list = sessions;
                            self.terminal_loaded_for = Some(thread_id);
                            self.last_terminal_at = Some(Instant::now());
                            self.terminal_error = None;
                            // Resolve a still-valid selection (default
                            // first, then any running, then the first).
                            let valid = self.terminal_selected.as_ref().is_some_and(|id| {
                                self.terminal_list
                                    .iter()
                                    .any(|view| &view.id_or_default() == id)
                            });
                            if !valid {
                                let pick = self
                                    .terminal_list
                                    .iter()
                                    .find(|view| view.id_or_default() == "default")
                                    .or_else(|| {
                                        self.terminal_list.iter().find(|view| view.running)
                                    })
                                    .or_else(|| self.terminal_list.first());
                                self.terminal_selected =
                                    pick.map(|view| view.id_or_default());
                                self.terminal_session = pick.cloned();
                            }
                            self.fetch_terminal_session_now(thread_id);
                        }
                        Err(error) => {
                            self.last_terminal_at = Some(Instant::now());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.terminal_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::TerminalSession {
                    thread_id,
                    terminal_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("terminal-session");
                    if generation != self.generation {
                        continue;
                    }
                    // Stale snapshot for a thread/terminal the user left.
                    if self.terminal_for != Some(thread_id)
                        || self.screen != Screen::ThreadTerminal(thread_id)
                        || self.terminal_selected_id() != terminal_id
                    {
                        continue;
                    }
                    match result {
                        Ok(session) => {
                            if let Some(view) = &session {
                                self.upsert_terminal_list(view);
                            }
                            self.terminal_session = session;
                            self.terminal_loaded_for = Some(thread_id);
                            self.last_terminal_at = Some(Instant::now());
                            self.terminal_error = None;
                        }
                        Err(error) => {
                            // Keep the output already on screen; the next
                            // poll (or Refresh) retries automatically.
                            self.last_terminal_at = Some(Instant::now());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.terminal_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::TerminalAction {
                    thread_id,
                    terminal_id,
                    generation,
                    command,
                    sent_input,
                    result,
                } => {
                    self.pending.remove("terminal-action");
                    if generation != self.generation {
                        continue;
                    }
                    if self.terminal_for != Some(thread_id) {
                        continue;
                    }
                    let is_resize = matches!(command, TerminalCommand::Resize { .. });
                    match result {
                        Ok(session) => {
                            if let Some(view) = &session {
                                self.upsert_terminal_list(view);
                            }
                            let still_selected =
                                self.terminal_selected_id() == terminal_id;
                            if still_selected {
                                self.terminal_session = session;
                            }
                            self.terminal_loaded_for = Some(thread_id);
                            self.last_terminal_at = Some(Instant::now());
                            if !is_resize {
                                self.terminal_error = None;
                            }
                            match &command {
                                TerminalCommand::Input(_) => {
                                    let unchanged = sent_input.as_deref().is_some_and(|sent| {
                                        self.terminal_inputs
                                            .get(&terminal_id)
                                            .and_then(|draft| {
                                                normalize_terminal_input(draft).ok()
                                            })
                                            .as_deref()
                                            == Some(sent)
                                    });
                                    if unchanged {
                                        self.terminal_inputs.remove(&terminal_id);
                                    }
                                }
                                TerminalCommand::Open => {
                                    self.notice = Some("Terminal opened.".into());
                                    self.fetch_terminal_sessions_now(thread_id);
                                }
                                TerminalCommand::Interrupt | TerminalCommand::Resize { .. } => {}
                                TerminalCommand::Close => {
                                    self.notice = Some("Terminal closed.".into());
                                    self.terminal_list
                                        .retain(|view| view.id_or_default() != terminal_id);
                                    if still_selected {
                                        self.terminal_session = None;
                                        let next = self
                                            .terminal_list
                                            .iter()
                                            .find(|view| view.id_or_default() == "default")
                                            .or_else(|| {
                                                self.terminal_list
                                                    .iter()
                                                    .find(|view| view.running)
                                            })
                                            .or_else(|| self.terminal_list.first())
                                            .map(|view| view.id_or_default());
                                        self.terminal_selected = next;
                                        self.stop_terminal_stream();
                                        if self.terminal_selected.is_some() {
                                            self.fetch_terminal_session_now(thread_id);
                                        }
                                    }
                                }
                            }
                            // The action answer is already a fresh
                            // snapshot; no extra fetch is needed.
                        }
                        Err(error) => {
                            // Draft text is kept so the command can be
                            // retried once the terminal is opened/fixed.
                            // Resize failures are silent by design.
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else if !is_resize {
                                self.terminal_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::TerminalStreamEvent {
                    thread_id,
                    terminal_id,
                    generation,
                    event,
                } => {
                    if generation != self.generation {
                        continue;
                    }
                    if self.terminal_for != Some(thread_id)
                        || self.screen != Screen::ThreadTerminal(thread_id)
                    {
                        continue;
                    }
                    match event {
                        TerminalStreamEvent::Snapshot(view) => {
                            let id = view.id_or_default();
                            self.upsert_terminal_list(&view);
                            if id == self.terminal_selected_id() {
                                self.terminal_session = Some(view);
                            }
                            self.last_terminal_at = Some(Instant::now());
                        }
                        TerminalStreamEvent::Output(bytes) => {
                            if terminal_id == self.terminal_selected_id() {
                                if let Some(session) = &mut self.terminal_session {
                                    session.text.push_str(&String::from_utf8_lossy(&bytes));
                                    // Bound memory: keep the last ~256 KiB
                                    // of raw scrollback (host-side cap).
                                    if session.text.len() > 256 * 1024 {
                                        let mut cut = session.text.len() - 128 * 1024;
                                        while cut < session.text.len()
                                            && !session.text.is_char_boundary(cut)
                                        {
                                            cut += 1;
                                        }
                                        session.text.drain(..cut);
                                    }
                                }
                                self.last_terminal_at = Some(Instant::now());
                            }
                        }
                        TerminalStreamEvent::Cleared => {
                            if terminal_id == self.terminal_selected_id() {
                                if let Some(session) = &mut self.terminal_session {
                                    session.text.clear();
                                }
                            }
                        }
                        TerminalStreamEvent::Lagged => {
                            if terminal_id == self.terminal_selected_id() {
                                self.fetch_terminal_session_now(thread_id);
                            }
                        }
                    }
                }
                Msg::TerminalStreamEnded {
                    thread_id,
                    terminal_id,
                    generation,
                    error,
                } => {
                    if self.terminal_stream_for == Some((thread_id, terminal_id.clone())) {
                        self.terminal_stream_for = None;
                        self.terminal_stream_cancel = None;
                    }
                    if generation != self.generation {
                        continue;
                    }
                    // A stream we cancelled on purpose (tab switch, exit)
                    // ends quietly; only surface unexpected ends for the
                    // terminal still on screen.
                    if self.terminal_for != Some(thread_id)
                        || self.screen != Screen::ThreadTerminal(thread_id)
                        || self.terminal_selected_id() != terminal_id
                    {
                        continue;
                    }
                    if let Some(error) = error {
                        if error.unauthorized {
                            self.on_unauthorized(error);
                        } else {
                            self.terminal_error = Some(format!(
                                "Live output ended ({}). Tap Refresh to reconnect.",
                                error.message
                            ));
                        }
                    }
                }
                Msg::ThreadPullRequests {
                    thread_id,
                    generation,
                    forge,
                    result,
                } => {
                    self.pending.remove("thread-prs");
                    if generation != self.generation {
                        continue;
                    }
                    self.pr_forge = forge;
                    self.pr_loaded_for = Some(thread_id);
                    match result {
                        Ok(items) => {
                            self.pr_items = items;
                            self.pr_error = None;
                        }
                        Err(error) => {
                            self.pr_items.clear();
                            self.pr_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::PrDetailFetch {
                    number,
                    generation,
                    result,
                } => {
                    self.pending.remove("pr-detail");
                    if generation != self.generation {
                        continue;
                    }
                    if self.pr_detail_ref.as_ref().map(|r| r.number) != Some(number) {
                        continue;
                    }
                    match result {
                        Ok(detail) => {
                            self.pr_detail = Some(detail);
                            self.pr_detail_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.pr_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::PrActivityFetch {
                    number,
                    generation,
                    result,
                } => {
                    self.pending.remove("pr-activity");
                    if generation != self.generation {
                        continue;
                    }
                    if self.pr_detail_ref.as_ref().map(|r| r.number) != Some(number) {
                        continue;
                    }
                    match result {
                        Ok(activity) => {
                            self.pr_activity = Some(activity);
                            self.pr_detail_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.pr_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::PrMutation {
                    number,
                    kind,
                    thread_id: mutation_thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("pr-mutation");
                    if generation != self.generation {
                        continue;
                    }
                    if self.pr_detail_ref.as_ref().map(|r| r.number) != Some(number) {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            self.pr_detail_error = None;
                            match kind {
                                PrMutationKind::CommentPost => {
                                    self.pr_compose.clear();
                                    self.notice = Some("Comment posted.".into());
                                }
                                PrMutationKind::CommentUpdate => {
                                    self.pr_edit = None;
                                    self.pr_edit_draft.clear();
                                    self.notice = Some("Comment updated.".into());
                                }
                                PrMutationKind::ThreadReply => {
                                    if let Some(tid) = &mutation_thread_id {
                                        self.pr_reply_drafts.remove(tid);
                                    }
                                    self.notice = Some("Reply posted.".into());
                                }
                                PrMutationKind::SubmitReview => {
                                    self.pr_review_body.clear();
                                    self.notice = Some("Review submitted.".into());
                                }
                                PrMutationKind::SetLabel => {
                                    self.notice = Some("Labels updated.".into());
                                }
                                PrMutationKind::RequestReviewer => {
                                    self.notice = Some("Reviewers updated.".into());
                                }
                            }
                            self.fetch_pr_bundle();
                            self.fetch_pr_candidates();
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                // Drafts are kept for retry.
                                self.pr_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::PrLabelCandidates {
                    number,
                    generation,
                    result,
                } => {
                    self.pending.remove("pr-label-candidates");
                    if generation != self.generation {
                        continue;
                    }
                    if self.pr_detail_ref.as_ref().map(|r| r.number) != Some(number) {
                        continue;
                    }
                    match result {
                        Ok(candidates) => self.pr_label_candidates = Some(candidates),
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.pr_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::PrReviewerCandidates {
                    number,
                    generation,
                    result,
                } => {
                    self.pending.remove("pr-reviewer-candidates");
                    if generation != self.generation {
                        continue;
                    }
                    if self.pr_detail_ref.as_ref().map(|r| r.number) != Some(number) {
                        continue;
                    }
                    match result {
                        Ok(candidates) => self.pr_reviewer_candidates = Some(candidates),
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.pr_detail_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::Devices { generation, result } => {
                    self.pending.remove("devices");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(listing) => {
                            self.devices = Some(listing);
                            self.devices_error = None;
                        }
                        Err(error) => {
                            self.devices_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::DeviceSession {
                    thread_id,
                    generation,
                    notice,
                    result,
                } => {
                    self.pending.remove("device-session");
                    if generation != self.generation || self.device_for != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(_) => {
                            self.notice = Some(notice);
                            self.devices_error = None;
                            if let (Some(origin), Some(token)) =
                                (self.origin.clone(), self.token.clone())
                            {
                                self.pending.insert("devices".into());
                                self.spawn(Command::Devices {
                                    origin,
                                    token: Some(token),
                                    generation: self.generation,
                                });
                            }
                        }
                        Err(error) => {
                            self.devices_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::DeviceAction {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("device-action");
                    if generation != self.generation || self.device_for != Some(thread_id) {
                        continue;
                    }
                    match result {
                        Ok(_) => {
                            self.devices_error = None;
                            self.device_frame_at = None;
                        }
                        Err(error) => {
                            self.devices_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::DeviceFrame {
                    thread_id,
                    device_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("device-frame");
                    if generation != self.generation
                        || self.device_for != Some(thread_id)
                        || self.device_selected.as_deref() != Some(device_id.as_str())
                    {
                        continue;
                    }
                    self.device_frame_at = Some(Instant::now());
                    match result {
                        Ok((width, height, rgba)) => {
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [width, height],
                                &rgba,
                            );
                            self.device_frame = Some(self.ctx.load_texture(
                                format!("device-{device_id}-{}", self.generation),
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                            self.device_frame_error = None;
                        }
                        Err(error) => {
                            self.device_frame_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::ThreadSettingsSaved {
                    thread_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("thread-settings");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(updated) => {
                            if let Some(snapshot) = &mut self.snapshot
                                && snapshot.thread.id == thread_id
                            {
                                snapshot.thread = updated.clone();
                            }
                            if let Some(thread) =
                                self.threads.iter_mut().find(|thread| thread.id == thread_id)
                            {
                                *thread = updated;
                            }
                            self.notice = Some("Thread settings saved.".into());
                            self.error = None;
                            self.screen = Screen::Thread(thread_id);
                            self.fetch_snapshot(thread_id);
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.error = Some(error.message.clone());
                            }
                        }
                    }
                }
                Msg::RunDiff {
                    thread_id,
                    run_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("run-diff");
                    if generation != self.generation {
                        continue;
                    }
                    self.run_diff_for = Some((thread_id, run_id));
                    match result {
                        Ok(diff) => {
                            self.run_diff = Some(diff);
                            self.run_diff_error = None;
                        }
                        Err(error) => {
                            self.run_diff = None;
                            self.run_diff_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::RestoreRun {
                    thread_id,
                    run_id,
                    generation,
                    result,
                } => {
                    self.pending.remove("restore-run");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(_) => {
                            self.notice = Some("Workspace restored to before this run.".into());
                            self.run_diff = None;
                            self.run_diff_for = None;
                            self.screen = Screen::ThreadRunDiff { thread_id, run_id };
                            self.fetch_run_diff_now(thread_id, run_id);
                            self.fetch_snapshot(thread_id);
                        }
                        Err(error) => {
                            self.run_diff_error = Some(error.message.clone());
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::ServerConfig { generation, result } => {
                    self.pending.remove("server-config");
                    if generation != self.generation {
                        continue;
                    }
                    self.server_config_loaded = true;
                    match result {
                        Ok(summary) => {
                            self.server_config = Some(summary);
                            self.server_config_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.server_config_error =
                                    Some(format!("Server settings unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::RuntimeLimits { generation, result } => {
                    self.pending.remove("runtime-limits");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(limits) => {
                            self.runtime_limits = limits;
                            self.runtime_limits_error = None;
                        }
                        Err(error) => {
                            self.runtime_limits = Vec::new();
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.runtime_limits_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::ThreadSearch { generation, result } => {
                    self.pending.remove("thread-search");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(ids) => {
                            self.search_hits = ids.into_iter().collect();
                        }
                        Err(error) => {
                            self.search_hits.clear();
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                            // Non-auth failures fall back to local matching.
                        }
                    }
                }
                Msg::LanguageSaved { generation, result } => {
                    self.pending.remove("language");
                    if generation != self.generation {
                        continue;
                    }
                    if let Err(error) = result {
                        if error.unauthorized {
                            self.on_unauthorized(error);
                        } else {
                            self.error = Some(format!(
                                "Language saved on this device, but not on the server: {}",
                                error.message
                            ));
                        }
                    }
                }
                Msg::Diagnostics { generation, result } => {
                    self.pending.remove("diagnostics");
                    if generation != self.generation {
                        continue;
                    }
                    self.diag_loaded = true;
                    match result {
                        Ok((processes, host)) => {
                            self.diag_processes = Some(processes);
                            self.diag_host = host;
                            self.diag_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.diag_error =
                                    Some(format!("Diagnostics unavailable: {}", error.message));
                            }
                        }
                    }
                }
                Msg::TelemetryHistory { generation, result } => {
                    self.pending.remove("diag-history");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(history) => {
                            self.diag_history = Some(history);
                            self.diag_history_error = None;
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.diag_history_error = Some(error.message);
                            }
                        }
                    }
                }
                Msg::Keybindings { generation, result } => {
                    self.pending.remove("keybindings");
                    if generation != self.generation {
                        continue;
                    }
                    match result {
                        Ok(bindings) => {
                            self.keybindings = bindings;
                            self.keybindings_loaded = true;
                        }
                        Err(error) => {
                            // Hardcoded chords remain the fallback; a
                            // failed fetch must not wedge the palette.
                            self.keybindings_loaded = true;
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            }
                        }
                    }
                }
                Msg::AgentAwareness {
                    generation,
                    action,
                    result,
                } => {
                    self.pending.remove("agent-awareness");
                    if generation != self.generation {
                        continue;
                    }
                    self.awareness_loaded = true;
                    match result {
                        Ok(load) => {
                            self.awareness_devices = load.devices;
                            self.awareness_deliveries = load.deliveries;
                            self.awareness_activity = load.activity;
                            self.awareness_error = None;
                            self.awareness_notice = match action {
                                AwarenessAction::Register => Some(
                                    "Notifications enabled for this device. Alerts arrive in \
                                     this inbox and at any webhook endpoint registered on \
                                     the server; no APNs/FCM push is configured."
                                        .into(),
                                ),
                                AwarenessAction::Unregister => {
                                    Some("Notifications disabled for this device.".into())
                                }
                                AwarenessAction::Load => None,
                            };
                        }
                        Err(error) => {
                            if error.unauthorized {
                                self.on_unauthorized(error);
                            } else {
                                self.awareness_error = Some(format!(
                                    "Agent notifications unavailable: {}",
                                    error.message
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    fn maybe_poll(&mut self) {
        if !self.ready() {
            return;
        }
        match self.screen {
            Screen::Thread(thread_id) => {
                if !self.busy("snapshot") {
                    let interval = match &self.snapshot {
                        Some(s) if s.thread.id == thread_id => {
                            if s.thread.status == "running" || !s.queue.is_empty() {
                                POLL_RUNNING
                            } else {
                                POLL_IDLE
                            }
                        }
                        _ => Duration::ZERO,
                    };
                    let due = self
                        .last_snapshot_at
                        .is_none_or(|last| last.elapsed() >= interval);
                    if due {
                        self.fetch_snapshot(thread_id);
                    }
                }
                let threads_due = self
                    .last_threads_at
                    .is_none_or(|last| last.elapsed() >= POLL_THREADS);
                if threads_due {
                    self.fetch_threads();
                }
            }
            Screen::Projects | Screen::Threads(_) => {
                let threads_due = self
                    .last_threads_at
                    .is_none_or(|last| last.elapsed() >= POLL_THREADS);
                if threads_due {
                    self.fetch_threads();
                }
            }
            Screen::ThreadSettings(_) => {}
            Screen::ThreadDevices(thread_id) => {
                // Re-list on the idle cadence so sessions opened/closed on
                // another client show up; frames refresh from the UI.
                if self.device_for == Some(thread_id)
                    && self
                        .last_devices_at
                        .is_none_or(|at| at.elapsed() >= POLL_IDLE)
                {
                    self.refresh_devices();
                }
            }
            Screen::ThreadTerminal(thread_id) => {
                if !self.busy("terminal-session") {
                    // Not yet answered for this thread: fetch immediately.
                    // Once loaded, a missing/exited shell only needs the
                    // idle cadence (an external open/close still shows
                    // within it); a live shell refreshes every second.
                    let interval = if self.terminal_loaded_for != Some(thread_id) {
                        Duration::ZERO
                    } else {
                        match &self.terminal_session {
                            Some(view) if view.running => POLL_TERMINAL_RUNNING,
                            _ => POLL_TERMINAL_IDLE,
                        }
                    };
                    let due = self
                        .last_terminal_at
                        .is_none_or(|last| last.elapsed() >= interval);
                    if due {
                        self.fetch_terminal_session_now(thread_id);
                    }
                }
            }
            // Drafts and pickers are local state; the branch list is fetched
            // on demand when the picker opens, not polled.
            Screen::NewTask
            | Screen::NewTaskProjects
            | Screen::NewTaskBranches
            | Screen::NewTaskEnvironment
            | Screen::AddProject
            | Screen::AddProjectNew
            | Screen::AddProjectLocal
            | Screen::AddProjectRepository
            | Screen::AddProjectDestination
            | Screen::Issues
            | Screen::IssueList
            | Screen::IssueDetail
            | Screen::IssueCreate
            | Screen::ArchivedThreads
            | Screen::Usage
            | Screen::Workflows
            | Screen::WorkflowRun
            | Screen::MobileSettings
            | Screen::ThreadDiff(_)
            | Screen::ThreadFiles(_)
            | Screen::ThreadPullRequests(_)
            | Screen::PullRequestDetail(_)
            | Screen::ThreadRunDiff { .. }
            | Screen::Diagnostics
            | Screen::AgentAwareness
            | Screen::ScheduledTasks
            | Screen::Appearance
            | Screen::KeyboardShortcuts
            | Screen::ClientStorage
            | Screen::ComponentCatalog
            | Screen::Connection => {}
        }
    }

    // -- small helpers ------------------------------------------------------

    fn project_name(&self, project_id: i64) -> String {
        self.projects
            .iter()
            .find(|p| p.id == project_id)
            .map_or_else(
                || format!("Project #{project_id}"),
                |p| {
                    if p.name.trim().is_empty() {
                        p.path.clone()
                    } else {
                        p.name.clone()
                    }
                },
            )
    }

    fn thread_count(&self, project_id: i64) -> usize {
        self.threads
            .iter()
            .filter(|t| t.project_id == project_id)
            .count()
    }
}

/// One read-only comment card (author, time, internal-note marker, body,
/// grouped reactions as text). Used for the detail's first page and for
/// older pages loaded on demand.
fn show_issue_comment(ui: &mut egui::Ui, comment: &IssueCommentView) {
    ui.group(|ui| {
        let author = comment
            .author
            .as_ref()
            .map_or_else(|| "Unknown author".to_owned(), |a| a.display());
        let mut header = author;
        if comment.internal {
            header.push_str(" · Internal note");
        }
        if !comment.created_at.trim().is_empty() {
            header.push_str(&format!(" · {}", comment.created_at));
        }
        ui.label(RichText::new(header).strong());
        if comment.body.trim().is_empty() {
            ui.label("(empty comment)");
        } else {
            ui.add(
                egui::Label::new(markdown_job(ui, comment.body.trim()))
                    .wrap_mode(egui::TextWrapMode::Wrap)
                    .selectable(true),
            );
        }
        if !comment.reactions.is_empty() {
            let parts: Vec<String> = comment
                .reactions
                .iter()
                .map(|r| {
                    let you = if r.viewer_has_reacted { " (you)" } else { "" };
                    format!("{} ×{}{you}", r.content, r.count)
                })
                .collect();
            ui.small(format!("Reactions: {}", parts.join(" · ")));
        }
    });
    ui.add_space(6.0);
}

/// Rich-text rendering of one chat message from the markdown-lite
/// parse: headings grow, code (inline and fenced) goes monospace on
/// a dark chip, bold brightens (egui has no synthetic bold — same
/// convention as the terminal), links tint blue underlined, quotes
/// gain a left bar glyph, rules become a gray line.
fn markdown_job(ui: &egui::Ui, text: &str) -> egui::text::LayoutJob {
    use crate::{MarkdownLineKind, parse_markdown};
    let default_color = ui.visuals().strong_text_color();
    let mut job = egui::text::LayoutJob::default();
    let lines = parse_markdown(text);
    for (index, line) in lines.iter().enumerate() {
        let base_size = match line.kind {
            MarkdownLineKind::Heading(1) => 25.0,
            MarkdownLineKind::Heading(2) => 22.0,
            MarkdownLineKind::Heading(3) => 20.0,
            MarkdownLineKind::Heading(_) => 18.0,
            MarkdownLineKind::CodeBlock => 16.0,
            _ => 18.0,
        };
        let heading = matches!(line.kind, MarkdownLineKind::Heading(_));
        if line.kind == MarkdownLineKind::Quote {
            job.append(
                "> ",
                0.0,
                egui::text::TextFormat {
                    font_id: egui::FontId::new(base_size, egui::FontFamily::Proportional),
                    color: Color32::from_rgb(120, 150, 190),
                    ..Default::default()
                },
            );
        }
        if line.kind == MarkdownLineKind::Rule {
            job.append(
                "────────────────────────────",
                0.0,
                egui::text::TextFormat {
                    font_id: egui::FontId::new(base_size, egui::FontFamily::Proportional),
                    color: Color32::from_rgb(110, 110, 120),
                    ..Default::default()
                },
            );
        }
        for span in &line.spans {
            let mut color = if span.url.is_some() {
                Color32::from_rgb(110, 165, 225)
            } else if heading || span.bold {
                let c = default_color;
                Color32::from_rgb(
                    c.r().saturating_add(60).min(255),
                    c.g().saturating_add(60).min(255),
                    c.b().saturating_add(60).min(255),
                )
            } else if line.kind == MarkdownLineKind::Quote {
                Color32::from_rgb(170, 185, 210)
            } else {
                default_color
            };
            if span.url.is_some() {
                color = Color32::from_rgb(110, 165, 225);
            }
            let font_id = if span.code || line.kind == MarkdownLineKind::CodeBlock {
                egui::FontId::monospace(base_size.clamp(15.0, 17.0))
            } else {
                egui::FontId::new(base_size, egui::FontFamily::Proportional)
            };
            let background = if line.kind == MarkdownLineKind::CodeBlock {
                Color32::from_rgb(34, 34, 40)
            } else if span.code {
                Color32::from_rgb(44, 44, 52)
            } else {
                Color32::TRANSPARENT
            };
            job.append(
                &span.text,
                0.0,
                egui::text::TextFormat {
                    font_id,
                    color,
                    background,
                    italics: span.italic,
                    underline: if span.url.is_some() {
                        egui::Stroke::new(1.0, color)
                    } else {
                        egui::Stroke::NONE
                    },
                    ..Default::default()
                },
            );
        }
        if index + 1 < lines.len() {
            job.append(
                "\n",
                0.0,
                egui::text::TextFormat {
                    font_id: egui::FontId::new(base_size, egui::FontFamily::Proportional),
                    color: default_color,
                    ..Default::default()
                },
            );
        }
    }
    job
}

fn role_color(role: &str) -> Color32 {
    match role {
        "user" => Color32::from_rgb(80, 140, 255),
        "assistant" => Color32::from_rgb(60, 180, 110),
        "tool" | "status" => Color32::from_rgb(230, 170, 60),
        "system" | "error" => Color32::from_rgb(230, 90, 70),
        _ => Color32::GRAY,
    }
}

fn status_color(status: &str) -> Color32 {
    match status {
        "running" => Color32::from_rgb(60, 180, 110),
        "failed" | "cancelled" => Color32::from_rgb(230, 90, 70),
        _ => Color32::GRAY,
    }
}

/// Full-width touch button (minimum 52pt tall).
fn big_button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(text).min_size(egui::vec2(ui.available_width(), 52.0)),
    )
    .clicked()
}

/// `HH:MM` (UTC) from a unix timestamp; empty for unset values.
fn clock_label(created_at: i64) -> String {
    if created_at <= 0 {
        return String::new();
    }
    let seconds_of_day = created_at.rem_euclid(86_400);
    format!(
        "{:02}:{:02}",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60
    )
}

impl eframe::App for MobileApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_touch_style();
        match self.theme_setting.as_str() {
            "light" => ctx.set_visuals(egui::Visuals::light()),
            _ => ctx.set_visuals(egui::Visuals::dark()),
        }
        self.drain_messages();
        self.maybe_poll();
        self.handle_hardware_keys(ctx);

        // Composer docked at the bottom of the thread screen only.
        if let Screen::Thread(thread_id) = self.screen {
            self.show_composer(ctx, thread_id);
        }

        if matches!(self.screen, Screen::ThreadTerminal(_)) && self.ready() {
            ctx.request_repaint_after(POLL_TERMINAL_RUNNING);
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            self.show_banner(ui);
            match self.screen {
                Screen::Connection => self.show_connection(ui),
                Screen::Projects => self.show_projects(ui),
                Screen::Threads(project_id) => self.show_threads(ui, project_id),
                Screen::Thread(thread_id) => self.show_thread(ui, thread_id),
                Screen::NewTask => self.show_new_task(ui),
                Screen::NewTaskProjects => self.show_new_task_projects(ui),
                Screen::NewTaskBranches => self.show_new_task_branches(ui),
                Screen::NewTaskEnvironment => self.show_new_task_environment(ui),
                Screen::AddProject => self.show_add_project(ui),
                Screen::AddProjectNew => self.show_add_project_new(ui),
                Screen::AddProjectLocal => self.show_add_project_local(ui),
                Screen::AddProjectRepository => self.show_add_project_repository(ui),
                Screen::AddProjectDestination => self.show_add_project_destination(ui),
                Screen::Issues => self.show_issues(ui),
                Screen::IssueList => self.show_issue_list(ui),
                Screen::IssueDetail => self.show_issue_detail(ui),
                Screen::IssueCreate => self.show_issue_create(ui),
                Screen::ArchivedThreads => self.show_archived_threads(ui),
                Screen::Usage => self.show_usage(ui),
                Screen::Workflows => self.show_workflows(ui),
                Screen::WorkflowRun => self.show_workflow_run(ui),
                Screen::MobileSettings => self.show_mobile_settings(ui),
                Screen::ScheduledTasks => self.show_scheduled_tasks(ui),
                Screen::Appearance => self.show_appearance(ui),
                Screen::KeyboardShortcuts => self.show_keyboard_shortcuts(ui),
                Screen::ClientStorage => self.show_client_storage(ui),
                Screen::ThreadDiff(thread_id) => self.show_thread_diff(ui, thread_id),
                Screen::ThreadFiles(thread_id) => self.show_thread_files(ui, thread_id),
                Screen::ThreadTerminal(thread_id) => self.show_thread_terminal(ui, thread_id),
                Screen::ThreadPullRequests(thread_id) => {
                    self.show_thread_pull_requests(ui, thread_id)
                }
                Screen::PullRequestDetail(thread_id) => {
                    self.show_pull_request_detail(ui, thread_id)
                }
                Screen::ThreadDevices(thread_id) => self.show_thread_devices(ui, thread_id),
                Screen::ThreadSettings(thread_id) => self.show_thread_settings(ui, thread_id),
                Screen::ThreadRunDiff { thread_id, run_id } => {
                    self.show_run_diff(ui, thread_id, run_id)
                }
                Screen::Diagnostics => self.show_diagnostics(ui),
                Screen::AgentAwareness => self.show_agent_awareness(ui),
                Screen::ComponentCatalog => self.show_component_catalog(ui),
            }
        });
        self.show_palette(ctx);
    }
}

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

impl MobileApp {
    fn show_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(
                Color32::from_rgb(230, 90, 70),
                RichText::new(error).size(17.0),
            );
            ui.add_space(6.0);
        } else if let Some(notice) = &self.notice {
            ui.colored_label(
                Color32::from_rgb(60, 180, 110),
                RichText::new(notice).size(17.0),
            );
            ui.add_space(6.0);
        }
    }

    /// Top bar: optional back button, title, optional Refresh.
    /// Returns `(back_clicked, refresh_clicked)`.
    fn top_bar(
        &mut self,
        ui: &mut egui::Ui,
        back_label: Option<&str>,
        title: &str,
        show_refresh: bool,
    ) -> (bool, bool) {
        let mut back = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            if let Some(label) = back_label
                && ui
                    .add(egui::Button::new(label).min_size(egui::vec2(110.0, 48.0)))
                    .clicked()
            {
                back = true;
            }
            ui.heading(title);
            if show_refresh {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.busy("lists") && !self.busy("connect") && !self.busy("pair"),
                            egui::Button::new(format!("↻ {}", self.tr("refresh"))).min_size(egui::vec2(120.0, 48.0)),
                        )
                        .clicked()
                    {
                        refresh = true;
                    }
                });
            }
        });
        ui.separator();
        (back, refresh)
    }

    fn connection_line(&self) -> String {
        match (&self.origin, &self.access, self.device_id) {
            (Some(origin), access, id) => {
                let mut text = origin.to_string();
                if let Some(id) = id {
                    text.push_str(&format!(" · device #{id}"));
                }
                if let Some(access) = access {
                    text.push_str(&format!(" · {access}"));
                }
                text
            }
            _ => "Not connected".into(),
        }
    }

    fn show_connection(&mut self, ui: &mut egui::Ui) {
        // Clone saved-session details up front so button handlers below
        // can borrow `self` mutably.
        let saved_profile = self.store.profile().cloned();
        let has_saved_token = self.store.token().is_some();
        let busy = self.busy("connect") || self.busy("pair");

        egui::ScrollArea::vertical()
            .id_salt("connection")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.heading("T3 Code");
                ui.label(
                    "Drive your host computer’s agents from this device. \
                     Create a pairing code (or copy the access token) in the \
                     host’s Settings → Sharing & access / Device access page.",
                );
                ui.add_space(8.0);

                if self.connected {
                    ui.colored_label(Color32::from_rgb(60, 180, 110), self.connection_line());
                    if big_button(ui, "Continue to projects →", true) {
                        self.screen = Screen::Projects;
                    }
                    if big_button(ui, "Disconnect (keeps saved session)", true) {
                        self.disconnect();
                    }
                    ui.add_space(8.0);
                }

                if let Some(profile) = &saved_profile {
                    ui.strong("Saved on this device");
                    let mut text = profile.server_url.clone();
                    if let Some(id) = profile.device_id {
                        text.push_str(&format!(" · device #{id}"));
                    }
                    if let Some(access) = &profile.access {
                        text.push_str(&format!(" · {access}"));
                    }
                    if !profile.label.is_empty() {
                        text.push_str(&format!(" · {}", profile.label));
                    }
                    ui.label(text);
                    ui.small(
                        "Stored in app-private storage on this device only \
                         (not a URL, never logged).",
                    );
                }

                ui.add_space(8.0);
                ui.label(self.tr("server_url"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url_input)
                        .hint_text("https://your-server.example")
                        .desired_width(f32::INFINITY),
                );
                ui.small(
                    "HTTPS is required for remote servers. Plain HTTP works \
                     only for loopback (this device) — e.g. through \
                     `adb reverse tcp:7878 tcp:7878` or an SSH tunnel.",
                );
                ui.label("Profile name (optional, stored with the session)");
                ui.add(
                    egui::TextEdit::singleline(&mut self.label_input)
                        .hint_text("e.g. My phone")
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(10.0);
                ui.heading(self.tr("local.pair_new_device"));
                ui.label("One-time code from the host (valid 10 minutes):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.pair_code_input)
                        .password(true)
                        .hint_text("wbp_…")
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(if self.request_read_only {
                                "✓ Read-only only"
                            } else {
                                "Read-only only"
                            })
                            .min_size(egui::vec2(180.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.request_read_only = !self.request_read_only;
                    }
                    if ui
                        .add(
                            egui::Button::new(if self.request_read_only {
                                "Issued access"
                            } else {
                                "✓ Issued access"
                            })
                            .min_size(egui::vec2(180.0, 48.0)),
                        )
                        .clicked()
                    {
                        self.request_read_only = false;
                    }
                });
                ui.small(
                    "“Read-only only” downgrades an operator code; the host \
                     decides the issued access and will refuse upgrades.",
                );
                if busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(self.tr("working_ellipsis"));
                    });
                } else if big_button(ui, "Pair & connect", true) {
                    self.start_pair();
                }

                ui.add_space(10.0);
                ui.heading("Use an existing token");
                ui.label(self.tr("access_token"));
                let access_token_label = self.tr("access_token");
                ui.add(
                    egui::TextEdit::singleline(&mut self.token_input)
                        .password(true)
                        .hint_text(access_token_label)
                        .desired_width(f32::INFINITY),
                );
                let connect_label = if self.token_input.trim().is_empty() && has_saved_token {
                    "Reconnect saved session"
                } else {
                    "Connect"
                };
                if !busy && big_button(ui, connect_label, true) {
                    self.try_connect_with_typed_token();
                }

                if saved_profile.is_some() || has_saved_token {
                    ui.add_space(6.0);
                    let forget_label = if self.forget_armed {
                        "Tap again to forget the saved session"
                    } else {
                        "Forget saved session on this device"
                    };
                    if big_button(ui, forget_label, !busy) {
                        if self.forget_armed {
                            self.forget();
                        } else {
                            self.forget_armed = true;
                        }
                    }
                }

                if !self.providers.is_empty() {
                    ui.add_space(12.0);
                    ui.strong("Providers on the host");
                    for provider in &self.providers {
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                if provider.available {
                                    Color32::from_rgb(60, 180, 110)
                                } else {
                                    Color32::from_rgb(230, 90, 70)
                                },
                                if provider.available { "●" } else { "○" },
                            );
                            ui.label(format!("{} ({})", provider.label, provider.id));
                        });
                    }
                }

                ui.add_space(12.0);
                ui.small(
                    "This client talks to the T3 Code API on \
                     your host. It does not run agents locally. Projects can \
                     be added here via “+ Add project” on the Projects \
                     screen (a local host folder, a new project, or a git \
                     clone — all created on the host), and tasks via \
                     “+ New task”.",
                );
            });
    }

    fn show_projects(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some("‹ Connection"), &self.tr("projects"), true);
        if back {
            self.screen = Screen::Connection;
            return;
        }
        if refresh {
            self.refresh_lists();
            return;
        }
        ui.label(self.connection_line());
        if self.busy("lists") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Refreshing…");
            });
        }
        if big_button(ui, "All threads", true) {
            self.screen = Screen::Threads(None);
        }
        ui.add_space(6.0);
        if big_button(ui, "+ New task", true) {
            self.open_new_task(None);
        }
        ui.add_space(6.0);
        if big_button(ui, "+ Add project", true) {
            self.open_add_project(Screen::Projects);
        }
        ui.add_space(6.0);
        if big_button(ui, "Issues\nBrowse the host’s issue trackers", true) {
            self.error = None;
            self.notice = None;
            self.screen = Screen::Issues;
        }
        ui.add_space(6.0);
        if big_button(ui, "Archived threads", true) {
            self.error = None;
            self.notice = None;
            self.screen = Screen::ArchivedThreads;
        }
        ui.add_space(6.0);
        if big_button(ui, "Usage\nLocal counts from this host", true) {
            self.error = None;
            self.notice = None;
            self.screen = Screen::Usage;
        }
        ui.add_space(6.0);
        if big_button(ui, "Workflows\nRuns and definitions on this host", true) {
            self.error = None;
            self.notice = None;
            self.screen = Screen::Workflows;
        }
        ui.add_space(6.0);
        if big_button(ui, "Settings\nEnvironment, providers, and more", true) {
            self.error = None;
            self.notice = None;
            self.screen = Screen::MobileSettings;
        }
        ui.add_space(6.0);
        let projects = self.projects.clone();
        if projects.is_empty() {
            ui.label(
                "No projects on this server yet. Tap “+ Add project” above to \
                 add a local folder, start a new project, or clone one on \
                 the host — or add one from the host app, then Refresh.",
            );
            return;
        }
        let mut chosen: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("projects")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for project in &projects {
                    let label = format!(
                        "{}\n{} · {} thread{}",
                        if project.name.trim().is_empty() {
                            project.path.as_str()
                        } else {
                            project.name.as_str()
                        },
                        project.path,
                        self.thread_count(project.id),
                        if self.thread_count(project.id) == 1 {
                            ""
                        } else {
                            "s"
                        }
                    );
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 64.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(project.id);
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(project_id) = chosen {
            self.screen = Screen::Threads(Some(project_id));
        }
    }

    fn save_current_view(&mut self) {
        let name = {
            let trimmed = self.view_name_input.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                let mut n = self.saved_views.len() + 1;
                loop {
                    let candidate = format!("View {n}");
                    if !self.saved_views.iter().any(|view| view.name == candidate) {
                        break candidate;
                    }
                    n += 1;
                }
            }
        };
        let view = crate::SavedThreadView {
            name: name.clone(),
            query: self.threads_search.clone(),
            status: self.threads_status.clone(),
            newest_first: self.threads_newest_first,
        };
        match self.saved_views.iter_mut().find(|existing| existing.name == view.name) {
            Some(existing) => *existing = view,
            None => self.saved_views.push(view),
        }
        self.view_name_input.clear();
        self.persist();
        self.notice = Some(format!("Saved view {name}"));
    }

    fn remove_saved_view(&mut self, name: &str) {
        self.saved_views.retain(|view| view.name != name);
        self.persist();
        self.notice = Some(format!("Removed view {name}"));
    }

    fn show_threads(&mut self, ui: &mut egui::Ui, filter: Option<i64>) {
        let title = match filter {
            Some(id) => self.project_name(id),
            None => "All threads".to_owned(),
        };
        let (back, refresh) = self.top_bar(ui, Some("‹ Projects"), &title, true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.refresh_lists();
            return;
        }
        ui.label(self.connection_line());
        // Project scope menu (All-threads screen only; per-project
        // screens are already scoped by navigation). The choice
        // persists device-locally like upstream's saved scope.
        if filter.is_none() {
            let scope_label = self
                .threads_scope_project
                .and_then(|id| self.projects.iter().find(|project| project.id == id))
                .map_or_else(|| "All projects".to_string(), |project| project.name.clone());
            let mut chosen_scope: Option<Option<i64>> = None;
            egui::ComboBox::from_id_salt("threads-project-scope")
                .selected_text(scope_label)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.threads_scope_project.is_none(), "All projects")
                        .clicked()
                    {
                        chosen_scope = Some(None);
                    }
                    for project in self.projects.clone() {
                        let selected = self.threads_scope_project == Some(project.id);
                        if ui.selectable_label(selected, &project.name).clicked() {
                            chosen_scope = Some(Some(project.id));
                        }
                    }
                });
            if let Some(scope) = chosen_scope {
                self.threads_scope_project = scope;
                self.persist();
            }
        }
        let effective_scope = filter.or(self.threads_scope_project);
        let project_threads: Vec<Thread> = self
            .threads
            .iter()
            .filter(|t| effective_scope.is_none_or(|id| t.project_id == id))
            .cloned()
            .collect();
        // Search + status chips + sort (client-side over the fetched
        // list, same predicate as `filter_threads`).
        ui.add(
            egui::TextEdit::singleline(&mut self.threads_search)
                .hint_text("Search threads")
                .desired_width(f32::INFINITY),
        );
        let mut statuses: Vec<String> = Vec::new();
        for thread in &project_threads {
            if !statuses.contains(&thread.status) {
                statuses.push(thread.status.clone());
            }
        }
        statuses.sort();
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(self.threads_status.is_empty(), "All statuses")
                .clicked()
            {
                self.threads_status.clear();
            }
            for status in &statuses {
                if ui
                    .selectable_label(&self.threads_status == status, status)
                    .clicked()
                {
                    self.threads_status = status.clone();
                }
            }
        });
        if big_button(
            ui,
            if self.threads_newest_first {
                "Sort: Newest first"
            } else {
                "Sort: Oldest first"
            },
            true,
        ) {
            self.threads_newest_first = !self.threads_newest_first;
        }
        // Saved views: named presets of the filters above, persisted
        // device-locally in the profile. The active view is derived by
        // matching current fields, so manual edits leave it implicitly.
        let current_view = self
            .saved_views
            .iter()
            .find(|view| {
                view.query == self.threads_search
                    && view.status == self.threads_status
                    && view.newest_first == self.threads_newest_first
            })
            .map(|view| view.name.clone());
        let mut apply_view: Option<crate::SavedThreadView> = None;
        let mut remove_view: Option<String> = None;
        let mut save_view = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Views:");
            if ui
                .selectable_label(current_view.is_none(), "All")
                .clicked()
            {
                self.threads_search.clear();
                self.threads_status.clear();
                self.threads_newest_first = true;
            }
            for view in self.saved_views.clone() {
                let selected = current_view.as_deref() == Some(view.name.as_str());
                if ui.selectable_label(selected, &view.name).clicked() {
                    apply_view = Some(view);
                }
            }
            if current_view.is_some()
                && ui.button("Remove view").clicked()
            {
                remove_view = current_view.clone();
            }
        });
        if let Some(view) = apply_view {
            self.threads_search = view.query;
            self.threads_status = view.status;
            self.threads_newest_first = view.newest_first;
        }
        if let Some(name) = remove_view {
            self.remove_saved_view(&name);
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.view_name_input)
                    .hint_text("New view name")
                    .desired_width(180.0),
            );
            if ui.button("Save view").clicked() {
                save_view = true;
            }
        });
        if save_view {
            self.save_current_view();
        }
        // Server search hits (title + message content) union with the
        // local title/provider/model predicate, upstream-style.
        if !self.threads_search.trim().is_empty()
            && self.search_hits_for != self.threads_search.trim()
        {
            self.fetch_thread_search();
        }
        let mut threads = crate::filter_threads(
            &project_threads,
            "",
            &self.threads_status,
            self.threads_newest_first,
        );
        if !self.threads_search.trim().is_empty() {
            let query = self.threads_search.clone();
            threads.retain(|thread| {
                crate::thread_matches_query(thread, &query)
                    || self.search_hits.contains(&thread.id)
            });
        }
        if big_button(
            ui,
            match filter {
                Some(_) => "+ New task in this project",
                None => "+ New task",
            },
            true,
        ) {
            self.open_new_task(filter);
            return;
        }
        self.show_thread_undo(ui);
        ui.add_space(6.0);
        if project_threads.is_empty() {
            ui.label("No threads here yet.");
            return;
        }
        if threads.is_empty() {
            ui.label("No threads match.");
            return;
        }
        let mut chosen: Option<i64> = None;
        let mut archive_id: Option<i64> = None;
        let read_only = self.read_only();
        // Capture the panel width BEFORE entering the scroll area:
        // available_width() inside can report the (already widened)
        // content width on later frames, which made title buttons
        // overflow and clipped the Archive buttons at the panel edge.
        let list_width = ui.available_width();
        egui::ScrollArea::vertical()
            .id_salt("threads")
            .auto_shrink([false, false])
            .enable_scrolling(!self.row_drag_active)
            .show(ui, |ui| {
                for thread in &threads {
                    let model = thread.model.as_deref().unwrap_or("-");
                    let label = format!(
                        "{}\n{} · {} · {}",
                        thread.title, thread.provider, model, thread.status
                    );
                    ui.horizontal(|ui| {
                        let archive_width = if read_only { 0.0 } else { 72.0 };
                        // 40px slack covers panel margins + scrollbar
                        // reserve that available_width() overstates
                        // (measured: buttons landed flush at the panel
                        // edge with 32px; pixel scan puts the inner
                        // edge ~8px inside the captured width).
                        let title_width = (list_width - archive_width - 40.0).max(120.0);
                        let title_response = ui.add_sized(
                            [title_width, 64.0],
                            egui::Button::new(RichText::new(label).size(19.0)),
                        );
                        // Topmost drag overlay: the ScrollArea's own
                        // drag-to-scroll would otherwise swallow the
                        // swipe before the row ever sees it.
                        let response = ui.interact(
                            title_response.rect,
                            egui::Id::new(("thread-row-drag", thread.id)),
                            egui::Sense::click_and_drag(),
                        );
                        if response.drag_started() {
                            self.row_drag_active = true;
                        }
                        let swipe = self.row_swipe_delta(ui, thread.id, &response);
                        if response.drag_stopped() {
                            self.row_drag_active = false;
                            if swipe < -60.0 && !read_only {
                                archive_id = Some(thread.id);
                            }
                        } else if response.clicked() {
                            chosen = Some(thread.id);
                        }
                        if !read_only {
                            // Exact-sized (not min-sized) so the whole
                            // button incl. border stays inside the row:
                            // title (exact) + spacing + archive (exact)
                            // is allotted from list_width up front.
                            let archive_response = ui.scope(|ui| {
                                ui.set_enabled(
                                    !self.busy(&format!("restore:{}", thread.id)),
                                );
                                ui.add_sized(
                                    [archive_width, 52.0],
                                    egui::Button::new("Archive"),
                                )
                            });
                            if archive_response.response.clicked() {
                                archive_id = Some(thread.id);
                            }
                        }
                    });
                    ui.add_space(8.0);
                }
            });
        if let Some(thread_id) = archive_id {
            self.archive_thread(thread_id);
        }
        if let Some(thread_id) = chosen {
            self.select_thread(thread_id);
        }
    }

    fn show_thread(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let project_id = self.thread_project_id(thread_id);
        let (back, refresh) =
            self.top_bar(ui, Some("‹ Threads"), &format!("Thread #{thread_id}"), true);
        if back {
            self.screen = Screen::Threads(project_id);
            return;
        }
        if refresh {
            self.fetch_snapshot(thread_id);
            return;
        }

        // Header facts (cloned out so handlers below can mutate freely).
        let (title, status, provider_line, approvals, queued, message_count, runs) = match &self.snapshot
        {
            Some(s) if s.thread.id == thread_id => (
                s.thread.title.clone(),
                s.thread.status.clone(),
                format!(
                    "{} · {} · {}",
                    s.thread.provider,
                    s.thread.model.as_deref().unwrap_or("-"),
                    s.thread.cwd
                ),
                s.approvals.clone(),
                s.queue.clone(),
                s.messages.len(),
                s.runs.clone(),
            ),
            _ => (
                format!("Thread #{thread_id}"),
                String::new(),
                String::new(),
                Vec::new(),
                Vec::new(),
                0,
                Vec::new(),
            ),
        };
        if !title.is_empty() {
            ui.heading(&title);
        }
        ui.horizontal(|ui| {
            if !status.is_empty() {
                ui.colored_label(status_color(&status), RichText::new(&status).strong());
            }
            ui.small(&provider_line);
        });
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — sending, cancelling, and approvals are disabled here (the host enforces this too).",
            );
        }

        // Per-thread tools: diff, files, terminal, pull requests.
        let mut aux_target: Option<Screen> = None;
        ui.horizontal_wrapped(|ui| {
            for (label, target) in [
                ("Diff", Screen::ThreadDiff(thread_id)),
                ("Files", Screen::ThreadFiles(thread_id)),
                ("Terminal", Screen::ThreadTerminal(thread_id)),
                ("Pull requests", Screen::ThreadPullRequests(thread_id)),
                ("Devices", Screen::ThreadDevices(thread_id)),
                ("Settings", Screen::ThreadSettings(thread_id)),
            ] {
                if ui
                    .add(egui::Button::new(label).min_size(egui::vec2(110.0, 48.0)))
                    .clicked()
                {
                    aux_target = Some(target);
                }
            }
        });
        ui.add_space(6.0);
        if let Some(target) = aux_target {
            if target == Screen::ThreadTerminal(thread_id) {
                self.open_terminal(thread_id);
            } else if target == Screen::ThreadDevices(thread_id) {
                self.open_devices(thread_id);
            } else if target == Screen::ThreadSettings(thread_id) {
                self.open_thread_settings(thread_id);
            } else {
                self.error = None;
                self.notice = None;
                self.screen = target;
            }
            return;
        }

        // Approvals first: they block the running agent.
        let mut decision: Option<(String, bool)> = None;
        for approval in &approvals {
            ui.group(|ui| {
                ui.colored_label(
                    Color32::from_rgb(230, 170, 60),
                    RichText::new("Approval required").strong().size(19.0),
                );
                ui.strong(&approval.title);
                if !approval.details.trim().is_empty() {
                    ui.add(egui::Label::new(&approval.details).wrap_mode(egui::TextWrapMode::Wrap));
                }
                let key = format!("approval:{thread_id}:{}", approval.request_id);
                let pending = self.busy(&key);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.read_only() && !pending,
                            egui::Button::new("✓ Approve").min_size(egui::vec2(150.0, 52.0)),
                        )
                        .clicked()
                    {
                        decision = Some((approval.request_id.clone(), true));
                    }
                    if ui
                        .add_enabled(
                            !self.read_only() && !pending,
                            egui::Button::new("Decline").min_size(egui::vec2(150.0, 52.0)),
                        )
                        .clicked()
                    {
                        decision = Some((approval.request_id.clone(), false));
                    }
                    if pending {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(6.0);
        }
        if let Some((request_id, approved)) = decision {
            self.decide(thread_id, &request_id, approved);
        }

        if !runs.is_empty() {
            ui.strong(format!("Runs ({})", runs.len()));
            let mut open_run: Option<i64> = None;
            for run in runs.iter().rev() {
                if ui
                    .add(
                        egui::Button::new(format!("Run #{} · {}", run.id, run.status))
                            .min_size(egui::vec2(ui.available_width(), 44.0)),
                    )
                    .clicked()
                {
                    open_run = Some(run.id);
                }
            }
            if let Some(run_id) = open_run {
                self.open_run_diff(thread_id, run_id);
                return;
            }
            ui.add_space(6.0);
        }

        if !queued.is_empty() {
            ui.strong(format!("Queued prompts ({})", queued.len()));
            let mut remove_id: Option<i64> = None;
            let mut start_clicked = false;
            let queue_busy = self.busy("queue-action");
            for prompt in &queued {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&prompt.prompt).size(16.0))
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                    if !self.read_only()
                        && ui
                            .add_enabled(
                                !queue_busy,
                                egui::Button::new("Remove").min_size(egui::vec2(90.0, 44.0)),
                            )
                            .clicked()
                    {
                        remove_id = Some(prompt.id);
                    }
                });
            }
            if status != "running" && !self.read_only() {
                if big_button(ui, "Start next queued prompt", !queue_busy) {
                    start_clicked = true;
                }
            }
            if queue_busy {
                ui.spinner();
            }
            ui.add_space(6.0);
            if let Some(prompt_id) = remove_id {
                self.remove_queued_prompt_now(thread_id, prompt_id);
            } else if start_clicked {
                self.start_next_queued_now(thread_id);
            }
        }

        if self.snapshot.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading transcript…");
            });
            return;
        }
        if message_count == 0 {
            ui.label("No messages yet. Send the first prompt below.");
            return;
        }

        let messages = self
            .snapshot
            .as_ref()
            .map(|s| s.messages.clone())
            .unwrap_or_default();
        egui::ScrollArea::vertical()
            .id_salt("transcript")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for message in &messages {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            role_color(&message.role),
                            RichText::new(&message.role).strong(),
                        );
                        let clock = clock_label(message.created_at);
                        if !clock.is_empty() {
                            ui.small(clock);
                        }
                    });
                    ui.add(
                        egui::Label::new(markdown_job(ui, &message.text))
                            .wrap_mode(egui::TextWrapMode::Wrap)
                            .selectable(true),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                }
            });
    }

    fn show_archived_threads(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("projects"))), &self.tr("archived_threads"), true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.archived_loaded = false;
            self.fetch_archived_threads();
            return;
        }
        if !self.archived_loaded && !self.busy("archived") {
            self.fetch_archived_threads();
        }
        if self.busy("archived") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading archived threads…");
            });
        }
        if let Some(error) = &self.archived_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.archived_loaded = false;
                self.archived_error = None;
                self.fetch_archived_threads();
            }
            return;
        }
        self.show_thread_undo(ui);
        ui.add(
            egui::TextEdit::singleline(&mut self.archived_search)
                .hint_text("Search archived threads")
                .desired_width(f32::INFINITY),
        );
        if big_button(
            ui,
            if self.archived_newest_first {
                "Sort: Newest first"
            } else {
                "Sort: Oldest first"
            },
            true,
        ) {
            self.archived_newest_first = !self.archived_newest_first;
        }
        let read_only = self.read_only();
        let query = self.archived_search.trim().to_lowercase();
        let mut threads: Vec<Thread> = self
            .archived_threads
            .iter()
            .filter(|thread| {
                query.is_empty()
                    || thread.title.to_lowercase().contains(&query)
                    || thread.provider.to_lowercase().contains(&query)
                    || thread
                        .model
                        .as_deref()
                        .is_some_and(|model| model.to_lowercase().contains(&query))
            })
            .cloned()
            .collect();
        // The mobile Thread shape carries no timestamps; id order is
        // the recency proxy the server list already arrives in.
        threads.sort_by(|left, right| {
            if self.archived_newest_first {
                right.id.cmp(&left.id)
            } else {
                left.id.cmp(&right.id)
            }
        });
        if threads.is_empty() {
            if self.archived_loaded {
                ui.label("No archived threads.");
            }
            return;
        }
        // Group by project, preserving the sorted order within groups.
        let mut project_order: Vec<i64> = Vec::new();
        for thread in &threads {
            if !project_order.contains(&thread.project_id) {
                project_order.push(thread.project_id);
            }
        }
        let mut chosen: Option<i64> = None;
        let mut restore: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("archived-threads")
            .auto_shrink([false, false])
            .enable_scrolling(!self.row_drag_active)
            .show(ui, |ui| {
                for project_id in &project_order {
                    ui.strong(self.project_name(*project_id));
                    for thread in threads.iter().filter(|t| t.project_id == *project_id) {
                        let label = format!(
                            "{}\n{} · {} · {}",
                            if thread.title.trim().is_empty() {
                                format!("Thread #{}", thread.id)
                            } else {
                                thread.title.clone()
                            },
                            thread.provider,
                            thread.model.as_deref().unwrap_or("-"),
                            thread.status,
                        );
                        ui.horizontal(|ui| {
                            let title_response = ui.add(
                                egui::Button::new(RichText::new(label).size(19.0))
                                    .min_size(egui::vec2(ui.available_width() * 0.68, 64.0)),
                            );
                            let response = ui.interact(
                                title_response.rect,
                                egui::Id::new(("archived-row-drag", thread.id)),
                                egui::Sense::click_and_drag(),
                            );
                            if response.drag_started() {
                                self.row_drag_active = true;
                            }
                            let swipe = self.row_swipe_delta(ui, thread.id, &response);
                            if response.drag_stopped() {
                                self.row_drag_active = false;
                                if swipe > 60.0 && !read_only {
                                    restore = Some(thread.id);
                                }
                            } else if response.clicked() {
                                chosen = Some(thread.id);
                            }
                            let key = format!("restore:{}", thread.id);
                            if ui
                                .add_enabled(
                                    !read_only && !self.busy(&key),
                                    egui::Button::new("Restore")
                                        .min_size(egui::vec2(ui.available_width(), 52.0)),
                                )
                                .clicked()
                            {
                                restore = Some(thread.id);
                            }
                        });
                        ui.add_space(8.0);
                    }
                }
            });
        if let Some(thread_id) = restore {
            self.restore_thread(thread_id);
        }
        if let Some(thread_id) = chosen {
            self.select_thread(thread_id);
        }
    }

    fn show_usage(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("projects"))), &self.tr("usage"), true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.usage_totals = None;
        }
        if self.usage_totals.is_none() && !self.busy("usage") {
            self.fetch_usage();
        }
        let counts = usage_counts(&self.providers, &self.projects, &self.threads);
        ui.label(format!("Projects: {}", counts.projects));
        ui.label(format!("Threads: {} ({} running)", counts.threads, counts.running));
        ui.label(format!(
            "Providers available: {} of {}",
            counts.providers_available, counts.providers_total
        ));
        ui.add_space(8.0);
        ui.strong("Threads by provider");
        if counts.by_provider.is_empty() {
            ui.label("No threads yet.");
        } else {
            for (provider, count) in &counts.by_provider {
                ui.label(format!("{provider}: {count}"));
            }
        }
        ui.add_space(8.0);
        ui.strong("Token usage (recorded, last ~92 days)");
        match &self.usage_totals {
            Some(totals) => {
                if totals.providers.is_empty() {
                    ui.label("No recorded provider usage yet.");
                } else {
                    for (provider, input, output, records) in &totals.providers {
                        ui.label(format!(
                            "{provider}: {input} input · {output} output tokens ({records} turns)"
                        ));
                    }
                    ui.label(format!(
                        "Total: {} input · {} output tokens",
                        totals.total_input, totals.total_output
                    ));
                }
            }
            None => {
                ui.label("Loading recorded usage…");
            }
        }
        ui.add_space(8.0);
        ui.label(
            "Token counts are recorded on this host from provider reports. \
             Pricing, limits and reset credits are not shown here.",
        );
    }

    fn show_workflows(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("projects"))), &self.tr("workflows"), true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.refresh_workflows();
            return;
        }
        if !self.workflows_loaded && !self.busy("workflows") {
            self.fetch_workflows();
        }
        if self.busy("workflows") || self.busy("workflow-runs") || self.busy("workflow-questions") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading workflows…");
            });
        }
        if let Some(error) = &self.workflows_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.workflows_error = None;
                self.refresh_workflows();
            }
        }
        if let Some(error) = &self.workflow_runs_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
        }
        if let Some(notice) = &self.workflow_run_notice {
            ui.label(notice.clone());
        }

        // Needs you: open questions first (upstream's first tab).
        if !self.workflow_questions.is_empty() {
            ui.add_space(8.0);
            ui.strong("Needs you");
            let questions = self.workflow_questions.clone();
            for question in &questions {
                let run_id = question.run_id.clone();
                if big_button(
                    ui,
                    &format!("{} — {}", question.title(), question.name),
                    true,
                ) {
                    self.open_workflow_run(&run_id);
                    return;
                }
            }
        }

        ui.add_space(8.0);
        ui.strong("Runs");
        match &self.workflow_runs {
            Some(runs) if !runs.is_empty() => {
                let runs = runs.clone();
                for run in &runs {
                    let title = run
                        .title
                        .clone()
                        .filter(|text| !text.trim().is_empty())
                        .unwrap_or_else(|| run.workflow.clone());
                    if big_button(ui, &format!("{title} · {}", run.status), true) {
                        let run_id = run.run_id.clone();
                        self.open_workflow_run(&run_id);
                        return;
                    }
                }
            }
            Some(_) => {
                ui.label("No runs yet.");
            }
            None => {}
        }

        let Some(view) = self.workflow_definitions.clone() else {
            return;
        };
        if !view.directory.is_empty() {
            ui.small(&view.directory);
        }
        ui.add_space(8.0);
        ui.strong("Definitions");
        ui.label("Optional JSON input for the next run:");
        ui.add(
            egui::TextEdit::singleline(&mut self.workflow_run_input)
                .hint_text("{}")
                .desired_width(f32::INFINITY),
        );
        if view.files.is_empty() {
            ui.label("No workflow definition files.");
        }
        for file in &view.files {
            ui.strong(&file.name);
            for workflow_name in file.workflow_names() {
                if big_button(ui, &format!("Run {workflow_name}"), !self.read_only()) {
                    let input = if self.workflow_run_input.trim().is_empty() {
                        None
                    } else {
                        match serde_json::from_str::<serde_json::Value>(&self.workflow_run_input) {
                            Ok(value) => Some(value),
                            Err(error) => {
                                self.workflow_run_notice =
                                    Some(format!("Input is not valid JSON: {error}"));
                                None
                            }
                        }
                    };
                    if self.workflow_run_notice.is_none() || input.is_some() {
                        self.pending.insert("workflow-run-action".into());
                        self.spawn(Command::WorkflowRunStart {
                            origin: self.origin.clone().expect("ready implies origin"),
                            token: self.token.clone(),
                            workflow: workflow_name.clone(),
                            input,
                            generation: self.generation,
                        });
                    }
                }
            }
            for problem in &file.problems {
                ui.label(format!(
                    "• {}{}",
                    problem.message,
                    problem
                        .file
                        .as_deref()
                        .map_or_else(String::new, |name| format!(" ({name})")),
                ));
            }
        }
        if !view.problems.is_empty() {
            ui.add_space(6.0);
            ui.strong("Problems");
            for problem in &view.problems {
                let location = match (&problem.file, problem.line) {
                    (Some(file), Some(line)) => format!(" ({file}:{line})"),
                    (Some(file), None) => format!(" ({file})"),
                    _ => String::new(),
                };
                ui.label(format!("• {}{location}", problem.message));
            }
        }
    }

    fn show_workflow_run(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) =
            self.top_bar(ui, Some(&format!("‹ {}", self.tr("workflows"))), "Run", true);
        if back {
            self.screen = Screen::Workflows;
            self.workflow_runs_loaded = false;
            self.workflow_questions_loaded = false;
            self.fetch_workflows();
            return;
        }
        let Some(run_id) = self.selected_workflow_run.clone() else {
            ui.label("No run selected.");
            return;
        };
        if refresh {
            self.workflow_run_detail = None;
            self.fetch_workflow_run_detail(&run_id);
            return;
        }
        let detail_ready = self
            .workflow_run_detail
            .as_ref()
            .is_some_and(|detail| detail.run.run_id == run_id);
        if !detail_ready && !self.busy("workflow-run") {
            self.fetch_workflow_run_detail(&run_id);
        }
        if self.busy("workflow-run") && !detail_ready {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading the run…");
            });
        }
        if let Some(error) = &self.workflow_run_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.workflow_run_error = None;
                self.fetch_workflow_run_detail(&run_id);
            }
        }
        if let Some(notice) = &self.workflow_run_notice {
            ui.label(notice.clone());
        }
        let Some(detail) = self.workflow_run_detail.clone() else {
            return;
        };
        let run = &detail.run;
        ui.strong(run.workflow.clone());
        if let Some(title) = &run.title {
            ui.label(title);
        }
        ui.label(format!("Status: {}", run.status));
        if let Some(detail_text) = &run.detail {
            ui.label(detail_text);
        }
        if let Some(started) = &run.started_at {
            ui.small(format!("Started {started}"));
        }

        // Open questions with choice buttons.
        if !detail.questions.is_empty() {
            ui.add_space(8.0);
            ui.strong("Questions");
            ui.label("Reason (optional):");
            ui.add(
                egui::TextEdit::singleline(&mut self.workflow_answer_reason)
                    .desired_width(f32::INFINITY),
            );
            for question in &detail.questions {
                ui.separator();
                ui.strong(question.title());
                for (value, description, require_reason) in question.choices() {
                    let label = match &description {
                        Some(text) => format!("{value} — {text}"),
                        None => value.clone(),
                    };
                    if big_button(ui, &label, !self.read_only() && !self.busy("workflow-run-action")) {
                        let reason = if require_reason || !self.workflow_answer_reason.trim().is_empty() {
                            Some(self.workflow_answer_reason.clone())
                        } else {
                            None
                        };
                        self.pending.insert("workflow-run-action".into());
                        self.spawn(Command::WorkflowRunAnswer {
                            origin: self.origin.clone().expect("ready implies origin"),
                            token: self.token.clone(),
                            run_id: question.run_id.clone(),
                            name: question.name.clone(),
                            choice: value.clone(),
                            reason,
                            generation: self.generation,
                        });
                    }
                }
            }
        }

        // Actions.
        let terminal = matches!(
            run.status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted" | "skipped"
        );
        if !terminal && !self.read_only() {
            ui.add_space(8.0);
            if run.status == "paused" && big_button(ui, "Resume", !self.busy("workflow-run-action")) {
                self.pending.insert("workflow-run-action".into());
                self.spawn(Command::WorkflowRunResume {
                    origin: self.origin.clone().expect("ready implies origin"),
                    token: self.token.clone(),
                    run_id: run.run_id.clone(),
                    generation: self.generation,
                });
            }
            if big_button(ui, "Cancel run", !self.busy("workflow-run-action")) {
                self.pending.insert("workflow-run-action".into());
                self.spawn(Command::WorkflowRunCancel {
                    origin: self.origin.clone().expect("ready implies origin"),
                    token: self.token.clone(),
                    run_id: run.run_id.clone(),
                    generation: self.generation,
                });
            }
        }

        if !detail.steps.is_empty() {
            ui.add_space(8.0);
            ui.strong("Steps");
            for step in &detail.steps {
                ui.label(format!("• {} · {} · {}", step.name, step.kind, step.status));
                if let Some(said) = &step.said {
                    ui.small(said);
                }
                if let Some(text) = &step.detail {
                    ui.small(text);
                }
            }
        }
        if !detail.references.is_empty() {
            ui.add_space(8.0);
            ui.strong("References");
            for reference in &detail.references {
                let text = reference
                    .get("title")
                    .or_else(|| reference.get("name"))
                    .or_else(|| reference.get("url"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| reference.to_string());
                ui.label(format!("• {text}"));
            }
        }
        if !detail.children.is_empty() {
            ui.add_space(8.0);
            ui.strong("Child runs");
            for child in &detail.children {
                let run_id = child.run_id.clone();
                if big_button(ui, &format!("{} · {}", child.workflow, child.status), true) {
                    self.open_workflow_run(&run_id);
                    return;
                }
            }
        }
    }

    fn show_mobile_settings(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("projects"))), &self.tr("settings"), true);
        if back {
            self.screen = Screen::Projects;
            return;
        }
        if refresh {
            self.server_config_loaded = false;
            self.fetch_server_config();
            return;
        }
        if !self.server_config_loaded && !self.busy("server-config") {
            self.fetch_server_config();
        }
        if self.busy("server-config") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading server settings…");
            });
        }
        if let Some(error) = &self.server_config_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
        }
        // The whole settings body scrolls: the language list alone
        // overflows short windows, which previously clipped every
        // row below it (Keyboard/Appearance/etc. unreachable).
        egui::ScrollArea::vertical()
            .id_salt("mobile-settings")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        if let Some(config) = &self.server_config {
            ui.strong(&config.label);
            ui.label(crate::i18n::t_with(self.locale, "environment_labelled", &[("environment", &config.environment_id)]));
            if !config.server_version.is_empty() {
                ui.label(format!("Server version: {}", config.server_version));
            }
            ui.label(format!(
                "{}: {}",
                self.tr("workflows"),
                if config.workflows_enabled {
                    self.tr("on")
                } else {
                    self.tr("off")
                }
            ));
            ui.label(format!("Custom keybindings: {}", config.keybindings_count));
        }
        ui.separator();
        ui.strong(self.tr("language"));
        ui.label(self.tr("language_description"));
        let current = self.language_setting.clone();
        let mut options = vec![(crate::i18n::SYSTEM_LANGUAGE.to_string(), self.tr("system_default"))];
        for supported in crate::i18n::SUPPORTED_LOCALES {
            options.push((supported.to_string(), crate::i18n::native_language_name(supported)));
        }
        for (value, label) in &options {
            let selected = &current == value
                || (current != crate::i18n::SYSTEM_LANGUAGE
                    && !crate::i18n::is_supported(&current)
                    && value == crate::i18n::SYSTEM_LANGUAGE);
            if ui.selectable_label(selected, label).clicked() && &current != value {
                let chosen = value.clone();
                self.apply_language(chosen);
                return;
            }
        }
        ui.separator();
        ui.strong("Providers on this host");
        if self.providers.is_empty() {
            ui.label("No providers reported. Refresh from Projects to reload.");
        } else {
            for provider in &self.providers {
                ui.label(format!(
                    "{} · {}",
                    provider.label,
                    if provider.available {
                        self.tr("available")
                    } else {
                        self.tr("unavailable")
                    }
                ));
            }
        }
        ui.separator();
        for (label_id, target) in [
            ("connection", Screen::Connection),
            ("usage", Screen::Usage),
            ("archived_threads", Screen::ArchivedThreads),
            ("workflows", Screen::Workflows),
            ("settings_diagnostics", Screen::Diagnostics),
            ("Notifications", Screen::AgentAwareness),
            ("Scheduled tasks", Screen::ScheduledTasks),
            ("Appearance", Screen::Appearance),
            ("Keyboard", Screen::KeyboardShortcuts),
            ("Client storage", Screen::ClientStorage),
            ("Component catalog (dev)", Screen::ComponentCatalog),
        ] {
            let label = if label_id == "connection"
                || label_id == "Notifications"
                || label_id == "Scheduled tasks"
                || label_id == "Appearance"
                || label_id == "Keyboard"
                || label_id == "Client storage"
                || label_id == "Component catalog (dev)"
            {
                label_id.to_string()
            } else {
                self.tr(label_id)
            };
            if big_button(ui, &label, true) {
                self.error = None;
                self.notice = None;
                self.screen = target;
                return;
            }
            ui.add_space(6.0);
        }
        ui.label(format!("Mobile client version: {}", env!("CARGO_PKG_VERSION")));
            });
    }

    fn show_run_diff(&mut self, ui: &mut egui::Ui, thread_id: i64, run_id: i64) {
        let (back, refresh) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("thread"))),
            &format!("Run #{run_id}"),
            true,
        );
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh || self.run_diff_for != Some((thread_id, run_id)) {
            self.fetch_run_diff_now(thread_id, run_id);
        }
        if self.busy("run-diff") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading run diff…");
            });
        }
        if let Some(error) = &self.run_diff_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), error);
            if big_button(ui, "Retry", true) {
                self.run_diff_error = None;
                self.fetch_run_diff_now(thread_id, run_id);
            }
            return;
        }
        let Some(diff) = self.run_diff.clone() else {
            return;
        };
        // Per-file sections (same splitter/renderer as the thread
        // diff) under one scroll; unsplittable blobs stay raw.
        egui::ScrollArea::vertical()
            .id_salt("run-diff")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.strong("Before this run");
                Self::show_run_diff_side(ui, diff.before.as_deref(), "run-diff-before");
                ui.separator();
                ui.strong("After this run");
                Self::show_run_diff_side(ui, diff.after.as_deref(), "run-diff-after");
                ui.add_space(8.0);
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — checkpoint restore is disabled here.",
            );
        } else if diff.after.is_some()
            && big_button(
                ui,
                "Restore workspace to before this run",
                !self.busy("restore-run"),
            )
        {
            self.restore_run(thread_id, run_id);
        }
        if self.busy("restore-run") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Restoring…");
            });
        }
        ui.small(
            "Restore is refused if the working tree changed after this run. \
             The thread and Git panels show the current state.",
        );
            });
    }

    fn show_thread_diff(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("thread"))), &self.tr("diff"), true);
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh {
            self.fetch_thread_diff(thread_id);
            return;
        }
        if self.thread_diff_for != Some(thread_id) && !self.busy("thread-git") {
            self.fetch_thread_diff(thread_id);
        }
        if self.busy("thread-git") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading diff…");
            });
        }
        if let Some(error) = &self.thread_diff_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            return;
        }
        let Some(view) = self.thread_diff.clone() else {
            return;
        };
        // Whitespace toggle: re-fetches through the host's existing
        // cookie mechanism (`git diff -w` vs plain), never a local
        // line filter.
        let toggle_label = if self.thread_diff_ignore_ws {
            "Whitespace: Ignored (tap to show)"
        } else {
            "Whitespace: Shown (tap to ignore)"
        };
        if big_button(ui, toggle_label, !self.busy("thread-git")) {
            self.thread_diff_ignore_ws = !self.thread_diff_ignore_ws;
            self.thread_diff = None;
            self.fetch_thread_diff(thread_id);
            return;
        }
        ui.add_space(6.0);
        let files = split_unified_diff(&view.diff);
        egui::ScrollArea::vertical()
            .id_salt("thread-diff")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !view.status.trim().is_empty() {
                    ui.strong("Status");
                    ui.add(egui::Label::new(RichText::new(&view.status).monospace().size(15.0)).wrap_mode(egui::TextWrapMode::Wrap));
                    ui.separator();
                }
                ui.strong("Diff");
                if view.diff.trim().is_empty() {
                    ui.label("No working-tree changes.");
                } else if files.is_empty() {
                    // No `diff --git` headers to split on: raw blob.
                    ui.add(egui::Label::new(RichText::new(&view.diff).monospace().size(15.0)).wrap_mode(egui::TextWrapMode::Wrap));
                } else {
                    let total_added: usize = files.iter().map(|f| f.added).sum();
                    let total_removed: usize = files.iter().map(|f| f.removed).sum();
                    ui.small(format!(
                        "{} file{} · +{} −{}",
                        files.len(),
                        if files.len() == 1 { "" } else { "s" },
                        total_added,
                        total_removed
                    ));
                    Self::show_diff_file_sections(ui, &files, "thread-diff-file");
                }
                if !view.log.trim().is_empty() {
                    ui.separator();
                    ui.strong("Recent commits");
                    ui.add(egui::Label::new(RichText::new(&view.log).monospace().size(15.0)).wrap_mode(egui::TextWrapMode::Wrap));
                }
            });
    }
    fn show_diff_file_sections(
        ui: &mut egui::Ui,
        files: &[crate::DiffFileView],
        salt_prefix: &str,
    ) {
        let default_color = ui.visuals().strong_text_color();
        for file in files {
            let title = match &file.old_path {
                Some(old) => format!(
                    "{old} → {}  +{} −{}",
                    file.path, file.added, file.removed
                ),
                None => {
                    if file.is_binary {
                        format!("{}  (binary)", file.path)
                    } else {
                        format!("{}  +{} −{}", file.path, file.added, file.removed)
                    }
                }
            };
            egui::CollapsingHeader::new(RichText::new(title).size(17.0))
                .id_salt(format!("{salt_prefix}-{}", file.path))
                .default_open(true)
                .show(ui, |ui| {
                    if file.is_binary {
                        ui.label("Binary file differs.");
                    } else {
                        let mut job = egui::text::LayoutJob::default();
                        for (index, line) in file.lines.iter().enumerate() {
                            let color = match line.chars().next() {
                                Some('+') => Color32::from_rgb(70, 190, 110),
                                Some('-') => Color32::from_rgb(235, 100, 80),
                                Some('@') => Color32::from_rgb(110, 165, 225),
                                _ => default_color,
                            };
                            job.append(
                                line,
                                0.0,
                                egui::text::TextFormat {
                                    font_id: egui::FontId::monospace(15.0),
                                    color,
                                    ..Default::default()
                                },
                            );
                            if index + 1 < file.lines.len() {
                                job.append(
                                    "\n",
                                    0.0,
                                    egui::text::TextFormat {
                                        font_id: egui::FontId::monospace(15.0),
                                        color: default_color,
                                        ..Default::default()
                                    },
                                );
                            }
                        }
                        ui.add(
                            egui::Label::new(job)
                                .wrap_mode(egui::TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                });
        }
    }

    fn show_run_diff_side(ui: &mut egui::Ui, text: Option<&str>, salt_prefix: &str) {
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            ui.label("No changes.");
            return;
        };
        let files = split_unified_diff(text);
        if files.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(14.0))
                    .wrap_mode(egui::TextWrapMode::Wrap)
                    .selectable(true),
            );
        } else {
            Self::show_diff_file_sections(ui, &files, salt_prefix);
        }
    }

    fn show_thread_files(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("thread"))), &self.tr("files"), true);
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh {
            let path = self.files_path.clone();
            let file = self.files_text.is_some()
                || self.files_image_path.is_some()
                || self.files_archive.is_some()
                || self.files_epub.is_some()
                || self.files_note.is_some();
            self.fetch_thread_files(thread_id, path, file);
            return;
        }
        if self.files_loaded_for != Some(thread_id) && !self.busy("thread-files") {
            let path = self.files_path.clone();
            self.fetch_thread_files(thread_id, path, false);
        }
        if self.busy("thread-files") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading files…");
            });
        }
        if let Some(error) = &self.files_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            return;
        }
        if self.busy("thread-file-bytes") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading file…");
            });
            return;
        }
        if self.files_image_path.as_deref() == Some(self.files_path.as_str()) {
            ui.strong(self.files_path.clone());
            if big_button(ui, "‹ Back to listing", true) {
                self.clear_file_preview();
                let parent = path_parent(&self.files_path).unwrap_or_default();
                self.fetch_thread_files(thread_id, parent, false);
                return;
            }
            if let Some(texture) = &self.files_image {
                let available = ui.available_width().max(120.0);
                let size = texture.size_vec2();
                let scale = (available / size.x).min(1.0);
                ui.add(egui::Image::new((texture.id(), size * scale)));
            } else if self.busy("thread-image") {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading image…");
                });
            }
            return;
        }
        if let Some(text) = self.files_text.clone() {
            ui.strong(if self.files_path.is_empty() {
                "File".to_string()
            } else {
                self.files_path.clone()
            });
            if big_button(ui, "‹ Back to listing", true) {
                self.clear_file_preview();
                let parent = path_parent(&self.files_path).unwrap_or_default();
                self.fetch_thread_files(thread_id, parent, false);
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("thread-file-text")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace().size(15.0))
                            .wrap_mode(egui::TextWrapMode::Wrap)
                            .selectable(true),
                    );
                });
            return;
        }
        if let Some(note) = self.files_note.clone() {
            ui.strong(if self.files_path.is_empty() {
                "File".to_string()
            } else {
                self.files_path.clone()
            });
            if big_button(ui, "‹ Back to listing", true) {
                self.clear_file_preview();
                let parent = path_parent(&self.files_path).unwrap_or_default();
                self.fetch_thread_files(thread_id, parent, false);
                return;
            }
            ui.add(
                egui::Label::new(RichText::new(note).size(16.0))
                    .wrap_mode(egui::TextWrapMode::Wrap),
            );
            return;
        }
        if self.files_archive.is_some() {
            ui.strong(self.files_path.clone());
            if big_button(ui, "‹ Back to listing", true) {
                self.clear_file_preview();
                let parent = path_parent(&self.files_path).unwrap_or_default();
                self.fetch_thread_files(thread_id, parent, false);
                return;
            }
            let entries = self
                .files_archive
                .as_ref()
                .map(|state| state.entries.clone())
                .unwrap_or_default();
            let mut open_entry: Option<String> = None;
            egui::ScrollArea::vertical()
                .id_salt("thread-archive-entries")
                .max_height(300.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for entry in &entries {
                        let label = if entry.directory {
                            format!("📁 {}", entry.name)
                        } else {
                            format!("{}  ({} bytes)", entry.name, entry.uncompressed_size)
                        };
                        if entry.directory {
                            ui.label(RichText::new(label).size(17.0));
                        } else if ui
                            .add(
                                egui::Button::new(RichText::new(label).size(17.0))
                                    .min_size(egui::vec2(ui.available_width(), 48.0)),
                            )
                            .clicked()
                        {
                            open_entry = Some(entry.name.clone());
                        }
                        ui.add_space(4.0);
                    }
                });
            if let Some(name) = open_entry {
                // Extract + decode synchronously; archives are capped at
                // fetch (8 MiB) and per-entry inflate (32 MiB) sizes.
                let decoded_image = if image_kind_for_path(&name).is_some() {
                    self.files_archive
                        .as_ref()
                        .and_then(|state| extract_zip_entry(&state.bytes, &name).ok())
                        .and_then(|bytes| decode_image_rgba(&bytes).ok())
                } else {
                    None
                };
                if let Some(state) = &mut self.files_archive {
                    state.selected = Some(name.clone());
                    state.preview_text = None;
                    state.preview_image = None;
                    state.preview_error = None;
                    if image_kind_for_path(&name).is_some() {
                        match decoded_image {
                            Some((width, height, rgba)) => {
                                let image = egui::ColorImage::from_rgba_unmultiplied(
                                    [width, height],
                                    &rgba,
                                );
                                state.preview_image = Some(self.ctx.load_texture(
                                    format!("zip-entry-{name}-{}", self.generation),
                                    image,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                            None => {
                                state.preview_error =
                                    Some("This image entry could not be decoded.".to_string());
                            }
                        }
                    } else {
                        match extract_zip_entry(&state.bytes, &name) {
                            Ok(entry_bytes) => match String::from_utf8(entry_bytes) {
                                Ok(text) => state.preview_text = Some(text),
                                Err(error) => {
                                    state.preview_error = Some(format!(
                                        "Binary entry ({} bytes) — no text preview.",
                                        error.into_bytes().len()
                                    ));
                                }
                            },
                            Err(error) => state.preview_error = Some(error.message),
                        }
                    }
                }
            }
            if let Some(state) = &self.files_archive {
                if let Some(selected) = &state.selected {
                    ui.add_space(8.0);
                    ui.strong(selected.clone());
                    if let Some(error) = &state.preview_error {
                        ui.colored_label(
                            Color32::from_rgb(230, 90, 70),
                            RichText::new(error).size(16.0),
                        );
                    } else if let Some(texture) = &state.preview_image {
                        let available = ui.available_width().max(120.0);
                        let size = texture.size_vec2();
                        let scale = (available / size.x).min(1.0);
                        ui.add(egui::Image::new((texture.id(), size * scale)));
                    } else if let Some(text) = &state.preview_text {
                        egui::ScrollArea::vertical()
                            .id_salt("thread-archive-entry-text")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(text.clone()).monospace().size(15.0))
                                        .wrap_mode(egui::TextWrapMode::Wrap)
                                        .selectable(true),
                                );
                            });
                    }
                }
            }
            return;
        }
        if self.files_epub.is_some() {
            ui.strong(self.files_path.clone());
            if big_button(ui, "‹ Back to listing", true) {
                self.clear_file_preview();
                let parent = path_parent(&self.files_path).unwrap_or_default();
                self.fetch_thread_files(thread_id, parent, false);
                return;
            }
            let open = self.files_epub.as_ref().and_then(|state| state.open);
            if let Some(index) = open {
                let chapter = self
                    .files_epub
                    .as_ref()
                    .and_then(|state| state.chapters.get(index).cloned());
                if big_button(ui, "‹ Chapters", true) {
                    if let Some(state) = &mut self.files_epub {
                        state.open = None;
                    }
                    return;
                }
                if let Some(chapter) = chapter {
                    ui.strong(chapter.title.clone());
                    egui::ScrollArea::vertical()
                        .id_salt("thread-epub-chapter")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(chapter.text).size(16.0))
                                    .wrap_mode(egui::TextWrapMode::Wrap)
                                    .selectable(true),
                            );
                        });
                }
                return;
            }
            let titles: Vec<String> = self
                .files_epub
                .as_ref()
                .map(|state| {
                    state
                        .chapters
                        .iter()
                        .map(|chapter| chapter.title.clone())
                        .collect()
                })
                .unwrap_or_default();
            ui.small(format!("{} chapters — text rendering", titles.len()));
            let mut open_chapter: Option<usize> = None;
            egui::ScrollArea::vertical()
                .id_salt("thread-epub-chapters")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (index, title) in titles.iter().enumerate() {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("{}. {}", index + 1, title)).size(18.0),
                                )
                                .min_size(egui::vec2(ui.available_width(), 52.0)),
                            )
                            .clicked()
                        {
                            open_chapter = Some(index);
                        }
                        ui.add_space(4.0);
                    }
                });
            if let Some(index) = open_chapter {
                if let Some(state) = &mut self.files_epub {
                    state.open = Some(index);
                }
            }
            return;
        }
        if !self.files_path.is_empty() {
            ui.small(&self.files_path);
        }
        let entries = self.files_entries.clone();
        if entries.is_empty() {
            if self.files_loaded_for == Some(thread_id) {
                ui.label("This directory is empty.");
            }
            return;
        }
        let mut descend: Option<String> = None;
        let mut open_file: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("thread-files")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !self.files_path.is_empty()
                    && ui
                        .add(egui::Button::new("‹ ..").min_size(egui::vec2(ui.available_width(), 52.0)))
                        .clicked()
                {
                    descend = Some(path_parent(&self.files_path).unwrap_or_default());
                }
                for entry in &entries {
                    let label = if entry.directory {
                        format!("📁 {}", entry.name)
                    } else {
                        entry.name.clone()
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(18.0))
                                .min_size(egui::vec2(ui.available_width(), 52.0)),
                        )
                        .clicked()
                    {
                        if entry.directory {
                            descend = Some(entry.path.clone());
                        } else {
                            open_file = Some(entry.path.clone());
                        }
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(path) = descend {
            self.fetch_thread_files(thread_id, path, false);
        } else if let Some(path) = open_file {
            self.fetch_thread_files(thread_id, path, true);
        }
    }

    fn show_thread_terminal(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("thread"))),
            &self.tr("terminal"),
            true,
        );
        if back {
            self.stop_terminal_stream();
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh {
            self.stop_terminal_stream();
            self.fetch_terminal_sessions_now(thread_id);
        }
        // Live output via the host SSE stream (started once the tab list
        // has resolved a real selection; snapshot events resync us).
        if self.terminal_loaded_for == Some(thread_id)
            && (self.terminal_session.is_some()
                || self
                    .terminal_list
                    .iter()
                    .any(|view| view.id_or_default() == self.terminal_selected_id()))
        {
            self.ensure_terminal_stream(thread_id);
        }

        // Clone the small state bits out so handlers below can mutate.
        let loaded = self.terminal_loaded_for == Some(thread_id);
        let session = if self.terminal_for == Some(thread_id) {
            self.terminal_session.clone()
        } else {
            None
        };
        let running = session.as_ref().is_some_and(|view| view.running);
        let has_session = session.is_some();
        let selected_id = self.terminal_selected_id();
        let cwd = self.thread_cwd(thread_id).unwrap_or_default();
        let archived = self.thread_archived(thread_id);
        let can_operate = terminal_can_operate(self.access.as_deref());
        let busy_action = self.busy("terminal-action");
        let status = terminal_status_label(session.as_ref());
        let display_lines = session
            .as_ref()
            .map(|view| terminal_display_lines(&view.text));
        let tabs: Vec<(String, String, bool)> = self
            .terminal_list
            .iter()
            .map(|view| {
                let id = view.id_or_default();
                let label = if view.label.trim().is_empty() {
                    id.clone()
                } else {
                    view.label.clone()
                };
                (id, label, view.running)
            })
            .collect();

        // Terminal tab strip: one chip per open terminal on this thread,
        // plus a New terminal action for operating sessions.
        let mut select_tab: Option<String> = None;
        let mut new_terminal_clicked = false;
        if loaded && !tabs.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for (id, label, tab_running) in &tabs {
                    let text = if *tab_running {
                        format!("● {label}")
                    } else {
                        label.clone()
                    };
                    if ui
                        .add(egui::SelectableLabel::new(
                            *id == selected_id,
                            RichText::new(text).size(17.0),
                        ))
                        .clicked()
                    {
                        select_tab = Some(id.clone());
                    }
                }
                if can_operate && !archived {
                    if ui
                        .add(egui::SelectableLabel::new(
                            false,
                            RichText::new("+ New").size(17.0),
                        ))
                        .clicked()
                    {
                        new_terminal_clicked = true;
                    }
                }
            });
            ui.add_space(4.0);
        }

        ui.horizontal(|ui| {
            ui.colored_label(
                if running {
                    Color32::from_rgb(60, 180, 110)
                } else {
                    Color32::GRAY
                },
                RichText::new(status).strong(),
            );
            if !cwd.is_empty() {
                ui.small(&cwd);
            }
        });
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — you can view the output, but opening, typing, \
                 Ctrl+C, and closing are disabled here (the host enforces this too).",
            );
        } else if archived {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "This thread is archived — restore it before using the terminal \
                 (closing an open terminal still works).",
            );
        }
        if let Some(error) = &self.terminal_error {
            ui.colored_label(
                Color32::from_rgb(230, 90, 70),
                RichText::new(error).size(17.0),
            );
        }
        let mut open_clicked = false;
        let mut send_clicked = false;
        let mut interrupt_clicked = false;
        let mut close_clicked = false;

        if !loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading terminal…");
            });
        } else {
            // Grid metrics for PTY resize: measure the monospace face so
            // the host PTY matches what this pane actually shows.
            let font_id = egui::FontId::monospace(16.0);
            let measured = ui
                .painter()
                .layout_no_wrap("MMMMMMMMMM".to_string(), font_id.clone(), Color32::WHITE);
            let char_w = (measured.size().x / 10.0).max(1.0);
            let row_h = measured.size().y.max(1.0);
            let output_height = (ui.available_height() * 0.42).clamp(110.0, 380.0);
            let grid_cols = ((ui.available_width() / char_w) as i64).clamp(1, 500) as u16;
            let grid_rows = ((output_height / row_h) as i64).clamp(1, 500) as u16;

            // Output pane (bounded height so the controls stay reachable),
            // ANSI-rendered as styled spans in one layout job.
            let default_color = ui.visuals().strong_text_color();
            egui::ScrollArea::vertical()
                .id_salt("terminal-output")
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .max_height(output_height)
                .show(ui, |ui| match &display_lines {
                    Some(lines) if lines.iter().any(|line| !line.is_empty()) => {
                        let mut job = egui::text::LayoutJob::default();
                        for (index, line) in lines.iter().enumerate() {
                            for span in line {
                                let mut color = span
                                    .fg
                                    .map(|(r, g, b)| Color32::from_rgb(r, g, b))
                                    .unwrap_or(default_color);
                                if span.bold {
                                    // egui has no synthetic bold; brighten
                                    // the way terminals render bold faces.
                                    color = Color32::from_rgb(
                                        color.r().saturating_add(70).min(255),
                                        color.g().saturating_add(70).min(255),
                                        color.b().saturating_add(70).min(255),
                                    );
                                }
                                if span.dim {
                                    color = Color32::from_rgb(
                                        ((u16::from(color.r()) + 80) / 2) as u8,
                                        ((u16::from(color.g()) + 80) / 2) as u8,
                                        ((u16::from(color.b()) + 80) / 2) as u8,
                                    );
                                }
                                job.append(
                                    &span.text,
                                    0.0,
                                    egui::text::TextFormat {
                                        font_id: font_id.clone(),
                                        color,
                                        background: span
                                            .bg
                                            .map(|(r, g, b)| Color32::from_rgb(r, g, b))
                                            .unwrap_or(Color32::TRANSPARENT),
                                        ..Default::default()
                                    },
                                );
                            }
                            if index + 1 < lines.len() {
                                job.append(
                                    "\n",
                                    0.0,
                                    egui::text::TextFormat {
                                        font_id: font_id.clone(),
                                        color: default_color,
                                        ..Default::default()
                                    },
                                );
                            }
                        }
                        ui.add(
                            egui::Label::new(job)
                                .wrap_mode(egui::TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                    _ => {
                        ui.label("(no output yet)");
                    }
                });
            ui.add_space(8.0);

            // Keep the host PTY sized to this pane (throttled; the
            // action itself is single-flight, so a busy pane retries
            // next frame with the same target size).
            if can_operate && !archived && running {
                let target = (selected_id.clone(), grid_rows, grid_cols);
                let changed = self.terminal_last_resize.as_ref() != Some(&target);
                let settled = self
                    .terminal_last_resize_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(250));
                if changed && settled {
                    self.try_terminal_action(TerminalCommand::Resize {
                        rows: grid_rows,
                        columns: grid_cols,
                    });
                }
            }

            if !has_session {
                ui.label("No terminal is open for this thread yet.");
            } else if !running {
                ui.label("The shell has exited. Its last output is shown above.");
            }

            // Command input + touch controls. Disabled as a unit when
            // this session may only observe (read-only), the thread is
            // archived (except Close), or no live shell is running.
            let can_type = can_operate && !archived && running && !busy_action;
            let draft = self
                .terminal_inputs
                .entry(selected_id.clone())
                .or_default();
            let input_response = ui.add_enabled(
                can_type,
                egui::TextEdit::singleline(draft)
                    .hint_text("Type a command, e.g. pwd")
                    .desired_width(f32::INFINITY),
            );
            if can_type
                && input_response.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
            {
                send_clicked = true;
            }
            ui.columns(3, |columns| {
                send_clicked |= big_button(&mut columns[0], "Send", can_type);
                interrupt_clicked = big_button(&mut columns[1], "Ctrl+C", can_type);
                close_clicked = big_button(
                    &mut columns[2], "Close", can_operate && has_session && !busy_action,
                );
            });
            if busy_action {
                ui.spinner();
            }

            // Open (or restart an exited shell) — replaces the disabled
            // input affordance when there is nothing live to type into.
            if !running
                && big_button(
                    ui,
                    if has_session {
                        "Open terminal again"
                    } else {
                        "Open terminal"
                    },
                    can_operate && !archived && !busy_action,
                )
            {
                open_clicked = true;
            }
            if self.read_only() && !running {
                ui.small(
                    "Opening a terminal needs an operating session; \
                     a read-only device can only view output.",
                );
            }
        }

        if let Some(id) = select_tab {
            if id != selected_id {
                self.terminal_selected = Some(id);
                self.terminal_session = None;
                self.terminal_error = None;
                self.stop_terminal_stream();
                self.fetch_terminal_session_now(thread_id);
            }
        } else if new_terminal_clicked {
            let id = self.next_terminal_id();
            self.terminal_selected = Some(id.clone());
            self.terminal_session = None;
            self.try_terminal_action_for(&id, TerminalCommand::Open);
        } else if interrupt_clicked {
            self.try_terminal_action(TerminalCommand::Interrupt);
        } else if close_clicked {
            self.try_terminal_action(TerminalCommand::Close);
        } else if open_clicked {
            self.try_terminal_action(TerminalCommand::Open);
        } else if send_clicked {
            let text = self
                .terminal_inputs
                .get(&selected_id)
                .cloned()
                .unwrap_or_default();
            self.try_terminal_action(TerminalCommand::Input(text));
        }
    }

    fn show_thread_pull_requests(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("thread"))), &self.tr("pull_requests"), true);
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh {
            self.pr_loaded_for = None;
            self.fetch_thread_prs(thread_id);
            return;
        }
        if self.pr_loaded_for != Some(thread_id) && !self.busy("thread-prs") {
            self.fetch_thread_prs(thread_id);
        }
        if self.busy("thread-prs") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading pull requests…");
            });
        }
        if let Some(forge) = &self.pr_forge {
            let kind = if forge.kind.trim().is_empty() {
                "github"
            } else {
                forge.kind.as_str()
            };
            let repo = forge
                .repository
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("this repository");
            ui.small(format!("{kind} · {repo}"));
        }
        if let Some(error) = &self.pr_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.pr_loaded_for = None;
                self.pr_error = None;
                self.fetch_thread_prs(thread_id);
            }
            return;
        }
        let items = self.pr_items.clone();
        if items.is_empty() {
            if self.pr_loaded_for == Some(thread_id) {
                ui.label("No open pull requests found for this checkout.");
            }
            return;
        }
        let mut open_row: Option<PullRequestView> = None;
        egui::ScrollArea::vertical()
            .id_salt("thread-prs")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for pr in &items {
                    ui.strong(format!("#{} {}", pr.number, pr.title));
                    if big_button(ui, format!("View pull request #{}", pr.number), true) {
                        open_row = Some(pr.clone());
                    }
                    let state = if pr.is_draft {
                        format!("{} · draft", pr.state)
                    } else {
                        pr.state.clone()
                    };
                    ui.small(format!(
                        "{} · {} → {}",
                        state,
                        pr.head_ref_name.as_deref().unwrap_or("-"),
                        pr.base_ref_name.as_deref().unwrap_or("-"),
                    ));
                    if !pr.labels.is_empty() {
                        ui.small(format!("Labels: {}", pr.labels.join(", ")));
                    }
                    if let Some(decision) = &pr.review_decision {
                        ui.small(format!("Review: {decision}"));
                    }
                    if !pr.url.trim().is_empty() {
                        ui.add(
                            egui::Label::new(RichText::new(&pr.url).size(14.0))
                                .wrap_mode(egui::TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                    if let Some(body) = &pr.body
                        && !body.trim().is_empty()
                    {
                        ui.add(
                            egui::Label::new(RichText::new(body).size(16.0))
                                .wrap_mode(egui::TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                    ui.separator();
                }
            });
        if let Some(row) = open_row {
            self.open_pull_request_detail(thread_id, &row);
        }
    }

    fn show_pull_request_detail(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("pull_requests"))),
            &self.tr("pull_requests"),
            true,
        );
        if back {
            self.screen = Screen::ThreadPullRequests(thread_id);
            return;
        }
        if refresh {
            self.fetch_pr_bundle();
            self.fetch_pr_candidates();
            return;
        }
        let Some(reference) = self.pr_detail_ref.clone() else {
            ui.label("No pull request selected.");
            return;
        };
        // Start the bundle fetch when arriving without data (the open
        // action already spawned it; this covers screen re-entry and
        // an activity fetch that lost its race with the detail fetch).
        if (self.pr_detail.is_none() || self.pr_activity.is_none())
            && self.pr_detail_error.is_none()
            && !self.busy("pr-detail")
            && !self.busy("pr-activity")
        {
            self.fetch_pr_bundle();
        }
        if (self.busy("pr-detail") || self.busy("pr-activity")) && self.pr_detail.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading pull request…");
            });
        }
        if let Some(error) = &self.pr_detail_error {
            ui.colored_label(
                Color32::from_rgb(230, 90, 70),
                RichText::new(error).size(17.0),
            );
        }
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — you can view this pull request, but commenting, \
                 reviewing, and label/reviewer changes are disabled here \
                 (the host enforces this too).",
            );
        }
        let detail = self.pr_detail.clone();
        let activity = self.pr_activity.clone();
        let label_candidates = self.pr_label_candidates.clone();
        let reviewer_candidates = self.pr_reviewer_candidates.clone();
        let picker = self.pr_picker;
        let busy_mutation = self.busy("pr-mutation");
        let can_write = !self.read_only() && !busy_mutation;

        enum PrUiAction {
            PostComment,
            UpdateComment(String, String),
            ReplyThread(String),
            SubmitReview(String),
            ToggleLabel(String, bool),
            ToggleReviewer(String, bool),
            TogglePicker(PrPicker),
        }
        let mut action: Option<PrUiAction> = None;

        egui::ScrollArea::vertical()
            .id_salt("pr-detail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if let Some(detail) = &detail {
                    ui.strong(format!("#{} {}", detail.number, detail.title));
                    let state_line = if detail.is_draft {
                        format!("{} · draft", detail.state)
                    } else {
                        detail.state.clone()
                    };
                    ui.small(format!(
                        "{state_line} · {} → {}",
                        detail.head_branch, detail.base_branch
                    ));
                    if let Some(author) = &detail.author
                        && !author.login.trim().is_empty()
                    {
                        ui.small(format!("by {}", author.login));
                    }
                    ui.small(format!(
                        "+{} −{} · {} file{}",
                        detail.additions,
                        detail.deletions,
                        detail.changed_files,
                        if detail.changed_files == 1 { "" } else { "s" }
                    ));
                    if !detail.url.trim().is_empty() {
                        ui.add(
                            egui::Label::new(RichText::new(&detail.url).size(14.0))
                                .wrap_mode(egui::TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                    if !detail.body.trim().is_empty() {
                        ui.separator();
                        egui::CollapsingHeader::new("Description")
                            .id_salt("pr-detail-body")
                            .default_open(true)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(&detail.body).size(16.0))
                                        .wrap_mode(egui::TextWrapMode::Wrap)
                                        .selectable(true),
                                );
                            });
                    }

                    // Labels + picker.
                    ui.separator();
                    ui.strong("Labels");
                    if detail.labels.is_empty() {
                        ui.small("(none)");
                    } else {
                        ui.small(
                            detail
                                .labels
                                .iter()
                                .map(|label| label.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                    if detail.viewer_permissions.labels && can_write {
                        if big_button(
                            ui,
                            if picker == Some(PrPicker::Labels) {
                                "Done editing labels"
                            } else {
                                "Edit labels"
                            },
                            true,
                        ) {
                            action = Some(PrUiAction::TogglePicker(PrPicker::Labels));
                        }
                    }
                    if picker == Some(PrPicker::Labels) {
                        match &label_candidates {
                            Some(candidates) => {
                                for candidate in candidates {
                                    let mark = if candidate.is_applied { "[x]" } else { "[ ]" };
                                    let label = format!("{mark} {}", candidate.name);
                                    if big_button(ui, label, can_write) {
                                        action = Some(PrUiAction::ToggleLabel(
                                            candidate.name.clone(),
                                            !candidate.is_applied,
                                        ));
                                    }
                                }
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label("Loading labels…");
                                });
                            }
                        }
                    }

                    // Reviewers + picker.
                    ui.separator();
                    ui.strong("Reviewers");
                    if detail.reviewers.is_empty() {
                        ui.small("(none requested)");
                    } else {
                        ui.small(
                            detail
                                .reviewers
                                .iter()
                                .map(|r| r.login.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                    if detail.viewer_permissions.request_reviewers && can_write {
                        if big_button(
                            ui,
                            if picker == Some(PrPicker::Reviewers) {
                                "Done requesting reviewers"
                            } else {
                                "Request reviewers"
                            },
                            true,
                        ) {
                            action = Some(PrUiAction::TogglePicker(PrPicker::Reviewers));
                        }
                    }
                    if picker == Some(PrPicker::Reviewers) {
                        match &reviewer_candidates {
                            Some(candidates) => {
                                for candidate in candidates {
                                    let name = if candidate.name.trim().is_empty() {
                                        candidate.login.clone()
                                    } else {
                                        format!("{} ({})", candidate.login, candidate.name)
                                    };
                                    let label = if candidate.is_requested {
                                        format!("Requested: {name}")
                                    } else {
                                        format!("Request: {name}")
                                    };
                                    if big_button(ui, label, can_write) {
                                        action = Some(PrUiAction::ToggleReviewer(
                                            candidate.id.clone(),
                                            !candidate.is_requested,
                                        ));
                                    }
                                }
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label("Loading reviewers…");
                                });
                            }
                        }
                    }

                    // Checks.
                    if !detail.checks.is_empty() {
                        ui.separator();
                        ui.strong("Checks");
                        for check in &detail.checks {
                            let lowered = check.status.to_ascii_lowercase();
                            let color = if lowered.contains("fail") || lowered.contains("error") {
                                Color32::from_rgb(230, 90, 70)
                            } else if lowered.contains("success") || lowered.contains("pass") {
                                Color32::from_rgb(70, 190, 110)
                            } else {
                                Color32::GRAY
                            };
                            ui.colored_label(
                                color,
                                RichText::new(format!("{} — {}", check.name, check.status))
                                    .size(15.0),
                            );
                        }
                    }

                    // Review verdicts.
                    if !detail.viewer_permissions.verdicts.is_empty() && can_write {
                        ui.separator();
                        ui.strong("Review");
                        ui.add(
                            egui::TextEdit::multiline(&mut self.pr_review_body)
                                .hint_text("Review summary (required unless approving)")
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        for verdict in &detail.viewer_permissions.verdicts {
                            let label = match verdict.as_str() {
                                "approve" => "Approve",
                                "request-changes" => "Request changes",
                                _ => "Comment",
                            };
                            if big_button(ui, label, can_write) {
                                action =
                                    Some(PrUiAction::SubmitReview(verdict.clone()));
                            }
                        }
                    }
                }

                if let Some(activity) = &activity {
                    // Review threads.
                    if !activity.review_threads.is_empty() {
                        ui.separator();
                        egui::CollapsingHeader::new(format!(
                            "Review threads ({})",
                            activity.review_threads.len()
                        ))
                        .id_salt("pr-review-threads")
                        .default_open(true)
                        .show(ui, |ui| {
                            for thread in &activity.review_threads {
                                let where_line = match thread.line {
                                    Some(line) => {
                                        format!("{}:{}", thread.path, line)
                                    }
                                    None => thread.path.clone(),
                                };
                                let mut header = where_line;
                                if thread.is_resolved {
                                    header.push_str(" · resolved");
                                }
                                if thread.is_outdated {
                                    header.push_str(" · outdated");
                                }
                                egui::CollapsingHeader::new(header)
                                    .id_salt(format!("pr-thread-{}", thread.id))
                                    .default_open(true)
                                    .show(ui, |ui| {
                                        for comment in &thread.comments {
                                            let who = comment
                                                .author
                                                .as_ref()
                                                .map(|a| a.login.clone())
                                                .unwrap_or_default();
                                            ui.small(format!("{} · {}", who, comment.created_at));
                                            if self.pr_edit.as_ref().is_some_and(|(id, _)| {
                                                *id == comment.id
                                            }) {
                                                ui.add(
                                                    egui::TextEdit::multiline(
                                                        &mut self.pr_edit_draft,
                                                    )
                                                    .desired_rows(3)
                                                    .desired_width(f32::INFINITY),
                                                );
                                                ui.horizontal(|ui| {
                                                    if big_button(ui, "Save edit", can_write) {
                                                        action = Some(
                                                            PrUiAction::UpdateComment(
                                                                comment.id.clone(),
                                                                "review-comment".to_string(),
                                                            ),
                                                        );
                                                    }
                                                    if big_button(ui, "Cancel", true) {
                                                        self.pr_edit = None;
                                                        self.pr_edit_draft.clear();
                                                    }
                                                });
                                            } else {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&comment.body).size(16.0),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Wrap)
                                                    .selectable(true),
                                                );
                                                if can_write
                                                    && comment.can_edit == Some(true)
                                                    && big_button(ui, "Edit", true)
                                                {
                                                    self.pr_edit =
                                                        Some((comment.id.clone(), "review-comment".to_string()));
                                                    self.pr_edit_draft = comment.body.clone();
                                                }
                                            }
                                        }
                                        if can_write {
                                            let draft = self
                                                .pr_reply_drafts
                                                .entry(thread.id.clone())
                                                .or_default();
                                            ui.add(
                                                egui::TextEdit::singleline(draft)
                                                    .hint_text("Reply in this thread…")
                                                    .desired_width(f32::INFINITY),
                                            );
                                            if big_button(ui, "Reply", can_write) {
                                                action = Some(PrUiAction::ReplyThread(
                                                    thread.id.clone(),
                                                ));
                                            }
                                        }
                                    });
                            }
                        });
                    }

                    // Top-level comments + compose.
                    ui.separator();
                    egui::CollapsingHeader::new(format!(
                        "Comments ({})",
                        activity.comments.len()
                    ))
                    .id_salt("pr-comments")
                    .default_open(true)
                    .show(ui, |ui| {
                        for comment in &activity.comments {
                            let who = comment
                                .author
                                .as_ref()
                                .map(|a| a.login.clone())
                                .unwrap_or_default();
                            let kind_label = if comment.kind == "review" {
                                " · review"
                            } else {
                                ""
                            };
                            ui.small(format!(
                                "{} · {}{kind_label}",
                                who, comment.created_at
                            ));
                            if self.pr_edit.as_ref().is_some_and(|(id, _)| *id == comment.id) {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.pr_edit_draft)
                                        .desired_rows(3)
                                        .desired_width(f32::INFINITY),
                                );
                                ui.horizontal(|ui| {
                                    if big_button(ui, "Save edit", can_write) {
                                        action = Some(PrUiAction::UpdateComment(
                                            comment.id.clone(),
                                            comment.update_kind().to_string(),
                                        ));
                                    }
                                    if big_button(ui, "Cancel", true) {
                                        self.pr_edit = None;
                                        self.pr_edit_draft.clear();
                                    }
                                });
                            } else {
                                ui.add(
                                    egui::Label::new(RichText::new(&comment.body).size(16.0))
                                        .wrap_mode(egui::TextWrapMode::Wrap)
                                        .selectable(true),
                                );
                                if can_write && big_button(ui, "Edit", true) {
                                    self.pr_edit = Some((
                                        comment.id.clone(),
                                        comment.update_kind().to_string(),
                                    ));
                                    self.pr_edit_draft = comment.body.clone();
                                }
                            }
                            ui.separator();
                        }
                        if can_write {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.pr_compose)
                                    .hint_text("Add a comment…")
                                    .desired_rows(3)
                                    .desired_width(f32::INFINITY),
                            );
                            if big_button(ui, "Post comment", can_write) {
                                action = Some(PrUiAction::PostComment);
                            }
                        }
                    });
                    if activity.comments_truncated || activity.review_threads_truncated {
                        ui.small("Some comments/threads were truncated by the host.");
                    }

                    // Commits.
                    if !activity.commits.is_empty() {
                        ui.separator();
                        ui.strong("Commits");
                        for commit in &activity.commits {
                            let short: String =
                                commit.oid.chars().take(12).collect();
                            ui.small(format!("{short} {}", commit.message_headline));
                        }
                    }
                } else if detail.is_some() {
                    ui.separator();
                    ui.small("Loading comments…");
                }
            });

        if self.busy("pr-mutation") {
            ui.spinner();
        }
        match action {
            Some(PrUiAction::PostComment) => self.pr_post_comment(),
            Some(PrUiAction::UpdateComment(id, kind)) => self.pr_update_comment(&id, &kind),
            Some(PrUiAction::ReplyThread(thread_id)) => self.pr_reply(&thread_id),
            Some(PrUiAction::SubmitReview(verdict)) => {
                self.pr_submit_review_action(&verdict)
            }
            Some(PrUiAction::ToggleLabel(label, applied)) => {
                self.pr_toggle_label(&label, applied)
            }
            Some(PrUiAction::ToggleReviewer(id, requested)) => {
                self.pr_toggle_reviewer(&id, requested)
            }
            Some(PrUiAction::TogglePicker(which)) => {
                self.pr_picker = if self.pr_picker == Some(which) {
                    None
                } else {
                    Some(which)
                };
                if self.pr_picker.is_some() {
                    self.fetch_pr_candidates();
                }
            }
            None => {}
        }
        let _ = reference;
    }

    fn show_thread_devices(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, refresh) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("thread"))),
            "Devices",
            true,
        );
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        if refresh {
            self.refresh_devices();
        }
        if self.devices.is_none() && self.devices_error.is_none() && !self.busy("devices") {
            self.refresh_devices();
        }
        if self.busy("devices") && self.devices.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Looking for devices…");
            });
        }
        let listing = self.devices.clone().unwrap_or_default();
        if !listing.host_status.is_empty() && listing.host_status != "ready" {
            ui.small(format!("Local device host: {}", listing.host_status));
        }
        if let Some(detail) = &listing.host_status_detail {
            ui.small(detail);
        }
        if self.read_only() {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — opening devices and sending input are disabled here (the host enforces this too).",
            );
        }
        if let Some(error) = &self.devices_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.devices_error = None;
                self.refresh_devices();
            }
        }

        let session = listing
            .sessions
            .iter()
            .find(|session| session.thread_id == thread_id.to_string())
            .cloned();
        if let Some(session) = &session {
            if self.device_selected.as_deref() != Some(session.device_id.as_str()) {
                self.device_selected = Some(session.device_id.clone());
            }
        }
        if self.device_selected.is_none() {
            self.device_frame = None;
        } else if self.device_frame_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
            && !self.busy("device-frame")
        {
            if let (Some(origin), Some(device_id)) =
                (self.origin.clone(), self.device_selected.clone())
            {
                self.pending.insert("device-frame".into());
                self.spawn(Command::DeviceFrame {
                    origin,
                    token: self.token.clone(),
                    thread_id,
                    device_id,
                    generation: self.generation,
                });
            }
        }

        if let Some(session) = &session {
            ui.add_space(4.0);
            ui.strong(format!("{} live", session.device_id));
            ui.small(format!("{} · opened {}", session.platform, session.opened_at));
            ui.horizontal(|ui| {
                if big_button(ui, "Home", !self.read_only()) {
                    self.send_device_action(key_payload("home"));
                }
                if big_button(ui, "Back", !self.read_only()) {
                    self.send_device_action(key_payload("back"));
                }
                if big_button(ui, "Recents", !self.read_only()) {
                    self.send_device_action(key_payload("recents"));
                }
                if big_button(ui, "Disconnect", !self.read_only()) {
                    self.end_device(Some(session.device_id.clone()));
                }
            });
            if let Some(texture) = &self.device_frame {
                let available = ui.available_width().max(120.0);
                let size = texture.size_vec2();
                let scale = (available / size.x).min(1.0);
                let shown = size * scale;
                let response = ui.add(
                    egui::Image::new((texture.id(), shown))
                        .sense(egui::Sense::click()),
                );
                if response.clicked()
                    && !self.read_only()
                    && let Some(pos) = response.interact_pointer_pos()
                {
                    let rect = response.rect;
                    let x = ((pos.x - rect.left()) / rect.width().max(1.0) * size.x) as u32;
                    let y = ((pos.y - rect.top()) / rect.height().max(1.0) * size.y) as u32;
                    self.send_device_action(tap_payload(x, y));
                }
            } else if self.busy("device-frame") {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading the device screen…");
                });
            }
            if let Some(error) = &self.device_frame_error {
                ui.colored_label(Color32::from_rgb(230, 90, 70), error);
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.device_text)
                        .hint_text("Send text")
                        .desired_width(ui.available_width() - 96.0),
                );
                let send = response.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if (send || big_button(ui, "Send", !self.read_only()))
                    && !self.read_only()
                {
                    let text = self.device_text.trim().to_string();
                    if !text.is_empty() {
                        self.send_device_action(text_payload(&text));
                        self.device_text.clear();
                    }
                }
            });
            ui.add_space(8.0);
            ui.separator();
        }

        let selected = self.device_selected.clone();
        egui::ScrollArea::vertical()
            .id_salt("thread-devices")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for device in &listing.devices {
                    let open = session.as_ref().is_some_and(|s| s.device_id == device.id);
                    ui.strong(format!(
                        "{} · {}",
                        device.name,
                        if device.booted { "booted" } else { "not booted" }
                    ));
                    ui.small(format!(
                        "{} · {} {} · {}",
                        device.id,
                        device.platform,
                        device.version,
                        if device.physical { "physical" } else { "emulator" }
                    ));
                    let read_only = self.read_only();
                    if big_button(ui, if open { "Connected" } else { "Open" }, !read_only && !open) {
                        self.device_selected = Some(device.id.clone());
                        self.device_frame = None;
                        self.device_frame_at = None;
                        self.begin_device(device.id.clone(), device.platform.clone());
                    }
                    ui.separator();
                }
                if listing.devices.is_empty() {
                    ui.label("No Android devices or emulators found on the host.");
                    ui.small(
                        "Start an emulator or connect a phone with USB debugging on the host, then refresh.",
                    );
                }
            });
        let _ = selected;
        if !session.is_some()
            && let Some(error) = &self.device_frame_error
        {
            ui.colored_label(Color32::from_rgb(230, 90, 70), error);
        }
    }

    /// Fetch the effective keybindings once per connection (the
    /// palette/new-task chords follow the host's merged registry,
    /// exactly like the web palette; hardcoded chords stay the
    /// fallback until the fetch lands or fails).
    fn fetch_keybindings_now(&mut self) {
        if self.keybindings_loaded || self.busy("keybindings") || !self.ready() {
            return;
        }
        self.pending.insert("keybindings".into());
        self.spawn(Command::Keybindings {
            origin: self.origin.clone().expect("ready implies origin"),
            token: self.token.clone(),
            generation: self.generation,
        });
    }

    /// Parsed chords bound to `command` in the effective registry;
    /// when the registry carries the command at all its rows replace
    /// the hardcoded fallback wholesale (web-palette semantics).
    fn shortcuts_for_command(&self, command: &str) -> Vec<ParsedShortcut> {
        let bound: Vec<ParsedShortcut> = self
            .keybindings
            .iter()
            .filter(|binding| binding.command == command)
            .filter_map(|binding| ParsedShortcut::parse(&binding.shortcut))
            .collect();
        if !bound.is_empty() {
            return bound;
        }
        match command {
            "commandPalette.toggle" => vec![ParsedShortcut::fallback(egui::Key::K)],
            "chat.new" => vec![ParsedShortcut::fallback(egui::Key::N)],
            _ => Vec::new(),
        }
    }

    fn handle_hardware_keys(&mut self, ctx: &egui::Context) {
        self.fetch_keybindings_now();
        let palette_shortcuts = self.shortcuts_for_command("commandPalette.toggle");
        let new_shortcuts = self.shortcuts_for_command("chat.new");
        let (palette, new_task, escape) = ctx.input(|input| {
            (
                palette_shortcuts
                    .iter()
                    .any(|s| s.matches(input)),
                new_shortcuts.iter().any(|s| s.matches(input)),
                input.key_pressed(egui::Key::Escape),
            )
        });
        if palette {
            self.palette_open = !self.palette_open;
            self.palette_query.clear();
        }
        if new_task && self.ready() && !self.palette_open {
            self.open_new_task(None);
        }
        if escape {
            if self.palette_open {
                self.palette_open = false;
                self.palette_query.clear();
            } else {
                self.go_back();
            }
        }
    }

    /// Hardware Back/Escape: mirror the top bar's back target.
    fn go_back(&mut self) {
        self.screen = match self.screen {
            Screen::Connection => return,
            Screen::Projects | Screen::Threads(_) => Screen::Projects,
            Screen::Thread(_) => Screen::Threads(None),
            Screen::NewTask => Screen::Threads(None),
            Screen::NewTaskProjects | Screen::NewTaskBranches | Screen::NewTaskEnvironment => {
                Screen::NewTask
            }
            Screen::AddProject => Screen::Projects,
            Screen::AddProjectNew
            | Screen::AddProjectLocal
            | Screen::AddProjectRepository
            | Screen::AddProjectDestination => Screen::AddProject,
            Screen::Issues => Screen::Threads(None),
            Screen::IssueList => Screen::Issues,
            Screen::IssueDetail | Screen::IssueCreate => Screen::IssueList,
            Screen::WorkflowRun => Screen::Workflows,
            Screen::ArchivedThreads | Screen::Usage | Screen::Workflows | Screen::MobileSettings => {
                Screen::Threads(None)
            }
            Screen::AgentAwareness
            | Screen::ComponentCatalog
            | Screen::ScheduledTasks
            | Screen::Appearance
            | Screen::KeyboardShortcuts
            | Screen::ClientStorage => Screen::MobileSettings,
            Screen::ThreadDiff(id)
            | Screen::ThreadFiles(id)
            | Screen::ThreadTerminal(id)
            | Screen::ThreadPullRequests(id)
            | Screen::ThreadDevices(id)
            | Screen::ThreadSettings(id) => Screen::Thread(id),
            Screen::PullRequestDetail(id) => Screen::ThreadPullRequests(id),
            Screen::ThreadRunDiff { thread_id, .. } => Screen::Thread(thread_id),
            Screen::Diagnostics => Screen::MobileSettings,
        };
    }

    fn show_palette(&mut self, ctx: &egui::Context) {
        if !self.palette_open {
            return;
        }
        let actions: Vec<(&str, Screen)> = vec![
            ("New task", Screen::NewTask),
            ("Threads", Screen::Threads(None)),
            ("Projects", Screen::Projects),
            ("Issues", Screen::Issues),
            ("Pull requests", Screen::ThreadPullRequests(
                if let Screen::Thread(id) = self.screen { id } else { 0 },
            )),
            ("Devices", Screen::ThreadDevices(
                if let Screen::Thread(id) = self.screen { id } else { 0 },
            )),
            ("Workflows", Screen::Workflows),
            ("Usage", Screen::Usage),
            ("Archived", Screen::ArchivedThreads),
            ("Settings", Screen::MobileSettings),
            ("Diagnostics", Screen::Diagnostics),
            ("Component catalog", Screen::ComponentCatalog),
            ("Connection", Screen::Connection),
        ];
        let mut chosen: Option<Screen> = None;
        let mut close = false;
        egui::Window::new("Commands")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.palette_query)
                        .hint_text("Search commands")
                        .desired_width(f32::INFINITY),
                );
                response.request_focus();
                if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    close = true;
                }
                let query = self.palette_query.trim().to_lowercase();
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for (label, target) in actions {
                            if !query.is_empty() && !label.to_lowercase().contains(&query) {
                                continue;
                            }
                            let touches_thread_tool = matches!(
                                target,
                                Screen::ThreadPullRequests(0) | Screen::ThreadDevices(0)
                            );
                            if touches_thread_tool {
                                continue;
                            }
                            let enabled = target != Screen::Connection || !self.ready();
                            if big_button(ui, label, enabled) {
                                chosen = Some(target);
                                close = true;
                            }
                        }
                    });
            });
        if let Some(target) = chosen {
            match target {
                Screen::NewTask => self.open_new_task(None),
                Screen::Threads(project) => {
                    self.screen = Screen::Threads(project);
                    self.fetch_threads();
                }
                Screen::Issues => {
                    self.screen = Screen::Issues;
                    self.fetch_issue_trackers();
                }
                Screen::Workflows => {
                    self.screen = Screen::Workflows;
                    self.fetch_workflows();
                }
                Screen::Usage | Screen::ArchivedThreads => {
                    self.screen = target;
                    if target == Screen::ArchivedThreads {
                        self.fetch_archived_threads();
                    }
                }
                Screen::MobileSettings => self.screen = Screen::MobileSettings,
                Screen::Diagnostics => {
                    self.screen = Screen::Diagnostics;
                    self.refresh_diagnostics();
                }
                Screen::Connection => {
                    self.disconnect();
                }
                other => self.screen = other,
            }
        }
        if close {
            self.palette_open = false;
            self.palette_query.clear();
        }
    }

    fn show_thread_settings(&mut self, ui: &mut egui::Ui, thread_id: i64) {
        let (back, _) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("thread"))),
            "Thread settings",
            false,
        );
        if back {
            self.screen = Screen::Thread(thread_id);
            return;
        }
        let read_only = self.read_only();
        if self.runtime_limits_for.as_deref() != Some(self.settings_provider.as_str())
            && !self.settings_provider.trim().is_empty()
        {
            self.fetch_runtime_limits();
        }
        egui::ScrollArea::vertical()
            .id_salt("thread-settings")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        ui.label("Title");
        ui.add(
            egui::TextEdit::singleline(&mut self.settings_title)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);
        ui.label(self.tr("provider"));
        ui.horizontal_wrapped(|ui| {
            for provider in &self.providers {
                let selected = provider.id == self.settings_provider;
                let label = format!(
                    "{}{}",
                    provider.label,
                    if provider.available { "" } else { " · unavailable" }
                );
                if ui.selectable_label(selected, label).clicked() {
                    self.settings_provider = provider.id.clone();
                }
            }
        });
        ui.add_space(6.0);
        let model_label = self.tr("model");
        let model_hint = self.tr("provider_default");
        ui.label(model_label);
        ui.add(
            egui::TextEdit::singleline(&mut self.settings_model)
                .hint_text(model_hint)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);
        ui.label("Runtime mode");
        let current_mode = self.settings_runtime_mode.clone();
        for (mode, label) in [
            (
                "approval-required",
                "Approval required — edits wait for approval",
            ),
            (
                "auto-accept-edits",
                "Auto-accept edits — writable workspace",
            ),
            ("full-access", "Full access — unrestricted"),
        ] {
            let selected = current_mode == mode;
            if mode == "full-access" && !selected {
                ui.label("Full access — granted at thread creation where supported");
                continue;
            }
            if ui.selectable_label(selected, label).clicked() {
                self.settings_runtime_mode = mode.to_string();
                self.settings_writable = crate::writable_for_runtime_mode(mode);
            }
        }
        if self.busy("runtime-limits") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.small("Loading provider runtime-mode limits…");
            });
        } else if let Some(error) = &self.runtime_limits_error {
            ui.small(format!("Runtime-mode limits unavailable: {error}"));
        } else if !self.runtime_limits.is_empty() {
            let rendered: Vec<String> = self
                .runtime_limits
                .iter()
                .map(|limit| {
                    if limit.reason.is_empty() {
                        limit.mode.clone()
                    } else {
                        format!("{} ({})", limit.mode, limit.reason)
                    }
                })
                .collect();
            ui.small(format!("Provider limits: {}", rendered.join(", ")));
        }
        ui.small(
            "Full access is preserved on save while writable stays on with the same provider; Approval required downgrades it.",
        );
        ui.label(
            "Provider and model changes apply to the next turn; the current run \
             must be idle for the host to accept them.",
        );
        ui.add_space(10.0);
        if let Some(error) = &self.error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), error);
        }
        if self.busy("thread-settings") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Saving…");
            });
        }
        if big_button(ui, self.tr("save"), !read_only && !self.busy("thread-settings")) {
            self.save_thread_settings();
        }
        if read_only {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "Read-only session — thread settings cannot be changed here.",
            );
        }
        });
    }

    fn show_scheduled_tasks(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("settings"))),
            "Scheduled tasks",
            true,
        );
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        if refresh || !self.schedules_loaded {
            self.fetch_schedules_now();
        }
        if self.busy("schedules") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading schedules…");
            });
        }
        if let Some(error) = &self.schedules_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), error);
            if big_button(ui, "Retry", true) {
                self.refresh_schedules();
            }
            return;
        }
        let schedules = self.schedules.clone();
        if schedules.is_empty() {
            if self.schedules_loaded {
                ui.label("No scheduled prompts on this host.");
                ui.small("Create schedules from a thread's Scheduled tasks panel on the web client.");
            }
            return;
        }
        let mut stop: Option<(i64, i64)> = None;
        egui::ScrollArea::vertical()
            .id_salt("mobile-schedules")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for schedule in &schedules {
                    ui.group(|ui| {
                        ui.strong(&schedule.thread_title);
                        ui.small(format!("{} · {}", schedule.project_name, schedule.prompt));
                        let next = if schedule.next_at > 0 {
                            crate::i18n::format_datetime(self.locale, schedule.next_at)
                        } else {
                            "not scheduled".to_string()
                        };
                        ui.small(format!(
                            "{} · next {} · {}",
                            if schedule.enabled { "enabled" } else { "stopped" },
                            next,
                            if schedule.interval_seconds > 0 {
                                format!("every {}s", schedule.interval_seconds)
                            } else {
                                "once".to_string()
                            }
                        ));
                        if schedule.enabled
                            && big_button(ui, "Stop schedule", !self.read_only())
                        {
                            stop = Some((schedule.thread_id, schedule.id));
                        }
                    });
                    ui.add_space(4.0);
                }
            });
        if let Some((thread_id, schedule_id)) = stop {
            self.stop_schedule_now(thread_id, schedule_id);
        }
    }

    fn show_appearance(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("settings"))),
            "Appearance",
            false,
        );
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        ui.label("Choose how this device renders T3 Code. Saved on this device.");
        ui.add_space(8.0);
        let mut chosen: Option<String> = None;
        for (value, label) in [
            ("system", "System default"),
            ("light", "Light"),
            ("dark", "Dark"),
        ] {
            if ui
                .selectable_label(self.theme_setting == value, label)
                .clicked()
            {
                chosen = Some(value.to_string());
            }
        }
        if let Some(theme) = chosen {
            self.apply_theme(ui.ctx(), theme);
        }
        ui.add_space(8.0);
        ui.small("System default follows the host framework theme; this eframe build currently renders it as Dark.");
    }

    fn show_keyboard_shortcuts(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("settings"))),
            "Keyboard",
            false,
        );
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        ui.label("Hardware-keyboard shortcuts available on this device:");
        ui.add_space(6.0);
        // Effective chords from the host registry (overrides included);
        // hardcoded labels remain until the fetch lands.
        let bound_rows: Vec<(String, &'static str)> = [
            ("commandPalette.toggle", "Open the command window"),
            ("chat.new", "Start a new task"),
        ]
        .iter()
        .flat_map(|(command, action)| {
            let bound: Vec<(String, &'static str)> = self
                .keybindings
                .iter()
                .filter(|binding| binding.command == *command)
                .map(|binding| (crate::shortcut_label(&binding.shortcut), *action))
                .collect();
            if bound.is_empty() {
                let fallback = if *command == "commandPalette.toggle" {
                    "Ctrl+K"
                } else {
                    "Ctrl+N"
                };
                vec![(fallback.to_string(), *action)]
            } else {
                bound
            }
        })
        .collect();
        for (keys, action) in bound_rows {
            ui.horizontal(|ui| {
                ui.strong(keys);
                ui.label(action);
            });
        }
        for (keys, action) in [
            ("Esc", "Close the command window or go back"),
            ("Enter", "Send text in a focused field"),
        ] {
            ui.horizontal(|ui| {
                ui.strong(keys);
                ui.label(action);
            });
        }
        ui.add_space(8.0);
        ui.small(
            "Bindings follow this host's effective keybindings (Settings → \
             Keybindings on the web/desktop). Editing bindings on this \
             client is not implemented yet.",
        );
    }

    fn show_client_storage(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("settings"))),
            "Client storage",
            false,
        );
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        let profile = self.store.profile().cloned();
        ui.label("This client stores only its session, server URL, language and appearance on this device.");
        ui.add_space(6.0);
        if let Some(profile) = &profile {
            ui.label(format!("Server: {}", profile.server_url));
            if let Some(id) = profile.device_id {
                ui.label(format!("Device #{id}"));
            }
            if let Some(access) = &profile.access {
                ui.label(format!("Access: {access}"));
            }
        } else {
            ui.label("No saved session profile.");
        }
        ui.label(format!(
            "Access token saved: {}",
            if self.store.token().is_some() { "yes" } else { "no" }
        ));
        ui.label(format!("Language: {}", self.language_setting));
        ui.label(format!("Appearance: {}", self.theme_setting));
        ui.add_space(8.0);
        ui.small(
            "The host keeps transcripts, projects, settings and attachments; this client \
             does not cache them after disconnecting.",
        );
    }

    fn show_component_catalog(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(
            ui,
            Some(&format!("‹ {}", self.tr("settings"))),
            "Component catalog",
            false,
        );
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("component-catalog")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label("Dev-only showcase of this client's widgets (upstream ComponentCatalogScreen). No server state.");
                ui.separator();
                ui.strong("Buttons");
                if big_button(ui, "Primary button (big_button)", true) {
                    self.catalog_clicks += 1;
                }
                if ui.button("Secondary button").clicked() {
                    self.catalog_clicks += 1;
                }
                ui.label(format!("Button clicks: {}", self.catalog_clicks));
                ui.separator();
                ui.strong("Selection");
                ui.selectable_label(true, "Selected row");
                ui.selectable_label(false, "Unselected row");
                ui.separator();
                ui.strong("Inputs");
                ui.checkbox(&mut self.catalog_toggle, "Toggle");
                ui.label(format!(
                    "Toggle is {}",
                    if self.catalog_toggle { "on" } else { "off" }
                ));
                ui.add(egui::Slider::new(&mut self.catalog_slider, 0.0..=100.0).text("Slider"));
                ui.label(format!("Slider: {:.0}", self.catalog_slider));
                ui.add(
                    egui::TextEdit::singleline(&mut self.catalog_text)
                        .hint_text("Text field"),
                );
                ui.label(format!(
                    "Text: {}",
                    if self.catalog_text.is_empty() {
                        "(empty)"
                    } else {
                        &self.catalog_text
                    }
                ));
                ui.separator();
                ui.strong("Feedback");
                ui.add(egui::ProgressBar::new(self.catalog_slider / 100.0).text("Progress"));
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Spinner");
                });
                ui.separator();
                ui.strong("Typography");
                ui.label(RichText::new("Heading 24").size(24.0));
                ui.label("Body text");
                ui.label(RichText::new("Small gray text").small());
                ui.colored_label(Color32::from_rgb(230, 90, 70), "Error-colored text");
            });
    }

    fn show_diagnostics(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("settings"))), &self.tr("settings_diagnostics"), true);
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        if refresh {
            self.refresh_diagnostics();
            return;
        }
        if !self.diag_loaded && !self.busy("diagnostics") {
            self.fetch_diagnostics();
        }
        if self.busy("diagnostics") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Sampling processes…");
            });
        }
        if let Some(error) = &self.diag_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.diag_error = None;
                self.refresh_diagnostics();
            }
            return;
        }
        // One outer scroll for the whole screen: the inner process
        // list is height-capped so the history section stays reachable.
        egui::ScrollArea::vertical()
            .id_salt("diagnostics")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        if let Some(host) = &self.diag_host {
            ui.strong("Host");
            if let Some(cpu) = host.cpu_utilization {
                ui.label(format!("CPU: {cpu:.1}% across {} cores", host.cpu_count));
            }
            ui.label(format!(
                "Memory: {} MiB available of {} MiB total",
                host.available_memory_bytes / (1024 * 1024),
                host.total_memory_bytes / (1024 * 1024),
            ));
            ui.separator();
        }
        let Some(processes) = self.diag_processes.clone() else {
            return;
        };
        ui.strong("Server processes");
        ui.label(format!(
            "Server pid {} · {} descendant processes · {:.1}% CPU · {} MiB RSS (server itself excluded)",
            processes.server_pid,
            processes.process_count,
            processes.total_cpu_percent,
            processes.total_rss_bytes / (1024 * 1024),
        ));
        if let Some(error) = &processes.error {
            ui.label(format!("Sampler note: {}", error.message));
        }
        egui::ScrollArea::vertical()
            .id_salt("diagnostics-processes")
            .auto_shrink([false, false])
            .max_height(320.0)
            .show(ui, |ui| {
                for process in processes.processes.iter().take(50) {
                    ui.label(format!(
                        "{} {} — {:.1}% · {} MiB{}",
                        process.pid,
                        if process.command.is_empty() {
                            "?".to_string()
                        } else {
                            process.command.clone()
                        },
                        process.cpu_percent,
                        process.rss_bytes / (1024 * 1024),
                        if process.pid == processes.server_pid {
                            " (server)"
                        } else {
                            ""
                        },
                    ));
                }
                if processes.processes.len() > 50 {
                    ui.small(format!("…and {} more", processes.processes.len() - 50));
                }
            });

        // Bucketed resource history (host sampler ring, 5-min window).
        ui.separator();
        ui.strong("Resource history (5 min)");
        if let Some(error) = &self.diag_history_error {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                RichText::new(format!("History unavailable: {error}")).size(15.0),
            );
        }
        match &self.diag_history {
            Some(history) if !history.buckets.is_empty() => {
                // CPU sparkline over bucket averages.
                let values: Vec<f64> = history
                    .buckets
                    .iter()
                    .map(|bucket| bucket.avg_cpu_percent.max(0.0))
                    .collect();
                let peak = values.iter().copied().fold(1.0f64, f64::max);
                let (rect, _response) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 56.0),
                    egui::Sense::hover(),
                );
                let painter = ui.painter();
                let baseline = rect.bottom();
                painter.rect_filled(rect, 4.0, Color32::from_rgb(28, 28, 34));
                if values.len() >= 2 {
                    let step_x = rect.width() / (values.len() - 1) as f32;
                    let points: Vec<egui::Pos2> = values
                        .iter()
                        .enumerate()
                        .map(|(index, value)| {
                            let fraction = (value / peak).clamp(0.0, 1.0) as f32;
                            egui::pos2(
                                rect.left() + step_x * index as f32,
                                baseline - 4.0 - fraction * (rect.height() - 10.0),
                            )
                        })
                        .collect();
                    for pair in points.windows(2) {
                        painter.line_segment(
                            [pair[0], pair[1]],
                            egui::Stroke::new(2.0, Color32::from_rgb(70, 190, 110)),
                        );
                    }
                }
                for point in values.iter().enumerate().map(|(index, value)| {
                    let fraction = (value / peak).clamp(0.0, 1.0) as f32;
                    let x = if values.len() >= 2 {
                        rect.left() + rect.width() / (values.len() - 1) as f32 * index as f32
                    } else {
                        rect.center().x
                    };
                    egui::pos2(x, baseline - 4.0 - fraction * (rect.height() - 10.0))
                }) {
                    painter.circle_filled(point, 2.5, Color32::from_rgb(70, 190, 110));
                }
                ui.small(format!(
                    "Avg CPU % (peak bucket {peak:.1}%) · {} samples retained · sampler every {}s",
                    history.retained_sample_count,
                    (history.sample_interval_ms / 1000).max(1)
                ));
                for bucket in history.buckets.iter().rev().take(8) {
                    let clock = if bucket.started_at.len() >= 19 {
                        &bucket.started_at[11..19]
                    } else {
                        &bucket.started_at
                    };
                    ui.small(format!(
                        "{clock} · avg {:.1}% (max {:.1}%) · {} MiB peak RSS · {} procs incl. server",
                        bucket.avg_cpu_percent,
                        bucket.max_cpu_percent,
                        bucket.max_rss_bytes / (1024 * 1024),
                        bucket.max_process_count
                    ));
                }
                if big_button(ui, "Refresh history", !self.busy("diag-history")) {
                    self.fetch_telemetry_history();
                }
            }
            Some(_) => {
                ui.label("No samples yet — the host sampler just started; refresh in a few seconds.");
                if big_button(ui, "Refresh history", !self.busy("diag-history")) {
                    self.fetch_telemetry_history();
                }
            }
            None => {
                if self.busy("diag-history") {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading history…");
                    });
                } else {
                    ui.label("History has not loaded yet.");
                }
            }
        }
            });
    }

    fn show_agent_awareness(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some("‹ Settings"), "Notifications", true);
        if back {
            self.screen = Screen::MobileSettings;
            return;
        }
        if refresh {
            self.refresh_agent_awareness();
            return;
        }
        if !self.awareness_loaded && !self.busy("agent-awareness") {
            self.fetch_agent_awareness(AwarenessAction::Load);
        }
        if self.busy("agent-awareness") {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading agent notifications…");
            });
        }
        if let Some(error) = &self.awareness_error {
            ui.colored_label(Color32::from_rgb(230, 90, 70), RichText::new(error).size(17.0));
            if big_button(ui, "Retry", true) {
                self.awareness_error = None;
                self.refresh_agent_awareness();
            }
            return;
        }
        if let Some(notice) = self.awareness_notice.clone() {
            ui.label(notice);
            ui.separator();
        }
        let registered = self.awareness_registered();
        ui.strong("Agent alerts on this device");
        ui.label(if registered {
            "Enabled: approval, input, completion and failure alerts are recorded for this device."
        } else {
            "Disabled: this device is not registered for agent alerts."
        });
        ui.label(
            "Local delivery: alerts land in the inbox below (and at any \
             webhook endpoint configured on the server). This build has \
             no APNs/FCM push or iOS Live Activities.",
        );
        ui.add_space(4.0);
        if registered {
            if big_button(ui, "Disable notifications on this device", true) {
                self.fetch_agent_awareness(AwarenessAction::Unregister);
            }
        } else if big_button(ui, "Enable notifications on this device", true) {
            self.fetch_agent_awareness(AwarenessAction::Register);
        }
        ui.separator();

        if let Some(activity) = self.awareness_activity.clone() {
            ui.strong("Agent activity right now");
            ui.label(format!("{} · {}", activity.title, activity.subtitle));
            let mut open_activity_thread: Option<i64> = None;
            for row in activity.activities.iter().take(20) {
                ui.horizontal(|ui| {
                    ui.label(format!("{} — {}", row.thread_title, row.phase));
                    if let Some(thread_id) = thread_id_from_deep_link(&row.deep_link)
                        && ui.button("Open").clicked()
                    {
                        open_activity_thread = Some(thread_id);
                    }
                });
            }
            if let Some(thread_id) = open_activity_thread {
                self.select_thread(thread_id);
                return;
            }
            ui.separator();
        }

        ui.strong("Recent alerts");
        if self.awareness_deliveries.is_empty() {
            if self.awareness_loaded {
                ui.label("No alerts delivered yet.");
            }
            return;
        }
        let deliveries = self.awareness_deliveries.clone();
        let mut open_thread: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("agent-awareness-deliveries")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for delivery in &deliveries {
                    ui.horizontal(|ui| {
                        ui.strong(&delivery.headline);
                        ui.label(format!(
                            "{} · {} · {}",
                            delivery.phase, delivery.channel, delivery.status
                        ));
                    });
                    if let Some(detail) = &delivery.detail {
                        ui.label(detail);
                    }
                    ui.label(format!(
                        "{} · {}",
                        delivery.thread_id, delivery.created_at
                    ));
                    if let Some(thread_id) = thread_id_from_deep_link(&delivery.deep_link)
                        && big_button(ui, "Open thread", true)
                    {
                        open_thread = Some(thread_id);
                    }
                    ui.separator();
                }
            });
        if let Some(thread_id) = open_thread {
            self.select_thread(thread_id);
        }
    }

    fn show_composer(&mut self, ctx: &egui::Context, thread_id: i64) {
        let running = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.thread.id == thread_id && s.thread.status == "running");
        let read_only = self.read_only();
        let sending = self.busy("send");
        let cancelling = self.busy("cancel");
        let byte_len = self.composer.len();
        let message_hint = crate::i18n::t(self.locale, "local.message_agent");
        egui::TopBottomPanel::bottom("composer")
            .resizable(false)
            .show(ctx, |ui| {
                if !self.composer_attachments.is_empty() {
                    let names: Vec<String> = self
                        .composer_attachments
                        .iter()
                        .map(|(name, _)| name.clone())
                        .collect();
                    let mut remove_index: Option<usize> = None;
                    ui.horizontal_wrapped(|ui| {
                        for (index, name) in names.iter().enumerate() {
                            ui.label(format!("📎 {name}"));
                            if ui.add(egui::Button::new("Remove").min_size(egui::vec2(64.0, 36.0))).clicked() {
                                remove_index = Some(index);
                            }
                        }
                    });
                    if let Some(index) = remove_index {
                        self.composer_attachments.remove(index);
                    }
                }
                if !read_only {
                    let mut attach_clicked = false;
                    ui.horizontal(|ui| {
                        let field_width = (ui.available_width() - 98.0).max(120.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.composer_attach_path)
                                .hint_text("Attach a text file by path (this device)…")
                                .desired_width(field_width),
                        );
                        if ui
                            .add_enabled(
                                !sending && !self.composer_attach_path.trim().is_empty(),
                                egui::Button::new("Attach").min_size(egui::vec2(90.0, 44.0)),
                            )
                            .clicked()
                        {
                            attach_clicked = true;
                        }
                    });
                    if attach_clicked {
                        let path = self.composer_attach_path.trim().to_string();
                        match std::fs::read(&path) {
                            Ok(bytes) => match validate_text_attachment(&path, &bytes) {
                                Ok((name, text)) => {
                                    if self.composer_attachments.len()
                                        >= crate::MAX_TEXT_ATTACHMENTS
                                    {
                                        self.set_error(format!(
                                            "Too many attachments (limit is {}).",
                                            crate::MAX_TEXT_ATTACHMENTS
                                        ));
                                    } else {
                                        self.composer_attachments.push((name, text));
                                        self.composer_attach_path.clear();
                                    }
                                }
                                Err(message) => self.set_error(message),
                            },
                            Err(error) => {
                                self.set_error(format!("Could not read {path}: {error}"))
                            }
                        }
                    }
                }
                ui.add_enabled(
                    !read_only,
                    egui::TextEdit::multiline(&mut self.composer)
                        .hint_text(message_hint)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                if byte_len > 55_000 {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        format!("{byte_len} / {} bytes", crate::MAX_PROMPT_BYTES),
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !read_only
                                && !sending
                                && (!self.composer.trim().is_empty()
                                    || !self.composer_attachments.is_empty()),
                            egui::Button::new(self.tr("send")).min_size(egui::vec2(140.0, 52.0)),
                        )
                        .clicked()
                    {
                        self.try_send();
                    }
                    if ui
                        .add_enabled(
                            !read_only && running && !cancelling,
                            egui::Button::new(self.tr("cancel_run")).min_size(egui::vec2(160.0, 52.0)),
                        )
                        .clicked()
                    {
                        self.try_cancel();
                    }
                    if sending || cancelling {
                        ui.spinner();
                        ui.label(if sending {
                            "Sending…"
                        } else {
                            "Cancelling…"
                        });
                    }
                });
            });
    }

    // -- new-task flow screens (PARITY §3) -----------------------------------
    //
    // Upstream: `NewTaskRouteScreen` (project picker) +
    // `NewTaskContextPickerScreens` (environment / branch / repositories
    // pickers) feeding `NewTaskDraftScreen` (provider/model composer +
    // destination rows). This server has one environment per connection, no
    // multi-repository task folders, and no model catalogue, so those
    // pickers are honest stubs in exactly those spots (see each screen).

    fn show_new_task(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some("‹ Back"), &self.tr("new_task"), false);
        if back {
            self.screen = self.new_task_return;
            return;
        }
        let project = self.new_task_project();
        let providers = self.providers.clone();
        let selected_provider = self.new_task_provider_id.clone();
        let model_suggestions = selected_provider
            .as_deref()
            .map_or_else(Vec::new, |id| models_for_provider(&self.threads, id));
        let creating = self.busy("create-task");
        let read_only = self.read_only();
        let prompt_empty = self.new_task_prompt.trim().is_empty();
        let prompt_len = self.new_task_prompt.len();
        let origin_line = self
            .origin
            .as_ref()
            .map_or_else(|| "Not connected".to_owned(), |o| o.to_string());
        let project_label = match &project {
            Some(p) => format!(
                "{}\n{}",
                if p.name.trim().is_empty() {
                    p.path.as_str()
                } else {
                    p.name.as_str()
                },
                p.path
            ),
            None => "Choose project\nNo project selected yet".to_owned(),
        };
        let branch_label = match &project {
            Some(p) => self
                .new_task_branch
                .label(&p.path, self.branches_current.as_deref()),
            None => "Choose a project first".to_owned(),
        };
        let mut create_clicked = false;

        egui::ScrollArea::vertical()
            .id_salt("new-task")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(self.connection_line());
                if big_button(
                    ui,
                    format!("Environment\n{origin_line}"),
                    true,
                ) {
                    self.screen = Screen::NewTaskEnvironment;
                }
                let mark = if project.is_some() { "✓ " } else { "" };
                if big_button(ui, format!("{mark}Project\n{project_label}"), true) {
                    self.screen = Screen::NewTaskProjects;
                }
                if ui
                    .add_enabled(
                        project.is_some(),
                        egui::Button::new(format!("Branch\n{branch_label}"))
                            .min_size(egui::vec2(ui.available_width(), 52.0)),
                    )
                    .clicked()
                {
                    self.screen = Screen::NewTaskBranches;
                }
                ui.add_space(10.0);
                ui.heading(self.tr("provider"));
                if providers.is_empty() {
                    ui.label("No providers reported by the host. Refresh from Projects.");
                }
                for provider in &providers {
                    let picked = selected_provider.as_deref() == Some(provider.id.as_str());
                    let sub = if provider.available {
                        provider.command.as_str()
                    } else {
                        "Not found on the host — unavailable"
                    };
                    let label = format!(
                        "{} {} ({})\n{sub}",
                        if picked { "✓" } else { "○" },
                        provider.label,
                        provider.id
                    );
                    if ui
                        .add_enabled(
                            provider.available,
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 56.0)),
                        )
                        .clicked()
                    {
                        self.new_task_provider_id = Some(provider.id.clone());
                    }
                }
                if selected_provider.is_some() {
                    ui.label("Model (optional — blank uses the provider's own default)");
                    let provider_default_hint = self.tr("provider_default");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_task_model)
                            .hint_text(provider_default_hint)
                            .desired_width(f32::INFINITY),
                    );
                    if model_suggestions.is_empty() {
                        ui.small(
                            "The host reports no model catalogue. Models already used \
                             on this host with this provider appear here as shortcuts; \
                             otherwise type the provider's model identifier verbatim.",
                        );
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            for model in &model_suggestions {
                                if ui.button(model.as_str()).clicked() {
                                    self.new_task_model = model.clone();
                                }
                            }
                            if ui.button(self.tr("provider_default")).clicked() {
                                self.new_task_model.clear();
                            }
                        });
                    }
                }

                ui.add_space(10.0);
                ui.heading(self.tr("local.title_optional"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_task_title)
                        .hint_text("Defaults to the first line of the task")
                        .desired_width(f32::INFINITY),
                );
                ui.heading(self.tr("task"));
                let describe_task_hint = self.tr("local.describe_task");
                ui.add(
                    egui::TextEdit::multiline(&mut self.new_task_prompt)
                        .hint_text(describe_task_hint)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                if prompt_len > 55_000 {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        format!("{prompt_len} / {} bytes", crate::MAX_PROMPT_BYTES),
                    );
                }

                let write_label = if self.new_task_writable {
                    "✓ Workspace write"
                } else {
                    "Workspace write"
                };
                if big_button(ui, write_label, true) {
                    self.new_task_writable = !self.new_task_writable;
                }
                ui.small("Allow the agent to modify files in the project folder / worktree.");

                if read_only {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 60),
                        "Read-only session — creating tasks is disabled here (the host enforces this too).",
                    );
                }
                ui.add_space(8.0);
                if creating {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Creating task…");
                    });
                } else if big_button(
                    ui,
                    if prompt_empty {
                        "Create task"
                    } else {
                        "Create task & send prompt"
                    },
                    !read_only,
                ) {
                    create_clicked = true;
                }
                ui.small(
                    "The draft lives only in this app session (upstream persists \
                     drafts per device). Creating sends nothing until you tap — \
                     but leaving via Back keeps the text for this session.",
                );
            });
        if create_clicked {
            self.try_create_task();
        }
    }

    fn show_new_task_projects(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("new_task"))), &self.tr("choose_a_project"), true);
        if back {
            self.screen = Screen::NewTask;
            return;
        }
        if refresh {
            self.refresh_lists();
            return;
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.new_task_project_query)
                .hint_text("Search projects")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);
        let all_projects = self.projects.clone();
        let projects = filter_projects(&all_projects, &self.new_task_project_query);
        let selected = self.new_task_project_id;
        let mut chosen: Option<i64> = None;
        if all_projects.is_empty() {
            ui.label(
                "No projects found on this server. Add one below, or from \
                 the host app (web/desktop/CLI), then tap Refresh.",
            );
        } else if projects.is_empty() {
            ui.label("No matching projects — try a different name or path.");
        }
        egui::ScrollArea::vertical()
            .id_salt("new-task-projects")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for project in &projects {
                    let mark = if selected == Some(project.id) {
                        "✓ "
                    } else {
                        ""
                    };
                    let name = if project.name.trim().is_empty() {
                        project.path.as_str()
                    } else {
                        project.name.as_str()
                    };
                    let label = format!("{mark}{name}\n{}", project.path);
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 64.0)),
                        )
                        .clicked()
                    {
                        chosen = Some(project.id);
                    }
                    ui.add_space(8.0);
                }
            });
        ui.small(
            "Cross-environment selection is not supported: this client is \
             connected to one server at a time (see Environment).",
        );
        if big_button(ui, "+ Add project", true) {
            self.open_add_project(Screen::NewTaskProjects);
            return;
        }
        if let Some(project_id) = chosen {
            self.set_new_task_project(project_id);
            self.screen = Screen::NewTask;
        }
    }

    fn show_new_task_branches(&mut self, ui: &mut egui::Ui) {
        let (back, refresh) = self.top_bar(ui, Some("‹ New task"), "Branch", true);
        if back {
            self.screen = Screen::NewTask;
            return;
        }
        let Some(project) = self.new_task_project() else {
            ui.label("Choose a project first.");
            if big_button(ui, "Choose project", true) {
                self.screen = Screen::NewTaskProjects;
            }
            return;
        };
        if refresh {
            self.clear_branch_list();
        }
        if self.branches_project_id != Some(project.id) && !self.busy("branches") {
            self.fetch_branches();
        }
        let loading = self.busy("branches");
        let loaded = self.branches_project_id == Some(project.id);
        let is_repo = self.branches_is_repo;
        let note = self.branches_note.clone();
        let current_dest = self.new_task_branch.clone();
        let branches = filter_branches(&self.branches, &self.new_task_branch_query);
        let query_empty = self.new_task_branch_query.trim().is_empty();
        let mut dest_choice: Option<BranchDestination> = None;

        let current_label =
            BranchDestination::ProjectFolder.label(&project.path, self.branches_current.as_deref());
        let mark = if current_dest == BranchDestination::ProjectFolder {
            "✓ "
        } else {
            ""
        };
        if big_button(
            ui,
            format!("{mark}{current_label}\nRuns in the project folder itself"),
            true,
        ) {
            dest_choice = Some(BranchDestination::ProjectFolder);
        }
        ui.add_space(8.0);

        ui.label("Worktree branch name (new or existing)");
        ui.add(
            egui::TextEdit::singleline(&mut self.new_task_branch_name_input)
                .hint_text("e.g. feat/new-task")
                .desired_width(f32::INFINITY),
        );
        let typed = self.new_task_branch_name_input.trim().to_owned();
        let typed_result = (!typed.is_empty()).then(|| validate_branch_name(&typed));
        if let Some(Err(message)) = &typed_result {
            ui.colored_label(Color32::from_rgb(230, 90, 70), message.as_str());
        }
        let typed_enabled =
            matches!(&typed_result, Some(Ok(_))) && is_repo != Some(false) && !loading;
        let typed_button = if typed.is_empty() {
            "Use typed branch".to_owned()
        } else {
            format!("New worktree on “{typed}”")
        };
        if ui
            .add_enabled(
                typed_enabled,
                egui::Button::new(typed_button).min_size(egui::vec2(ui.available_width(), 52.0)),
            )
            .clicked()
        {
            dest_choice = Some(BranchDestination::Worktree(typed.clone()));
        }
        if is_repo == Some(false) {
            ui.small(
                "This project folder is not a Git repository on the host, so \
                 branch worktrees are unavailable; the task runs in the \
                 project folder.",
            );
        }
        if matches!(&typed_result, Some(Ok(_)))
            && self.branches_current.as_deref() == Some(typed.as_str())
        {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                "That is the branch already checked out in the project folder — \
                 a second worktree on it will be refused by Git. Use “Current \
                 checkout” above instead.",
            );
        }

        ui.add_space(8.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.new_task_branch_query)
                .hint_text("Find a branch")
                .desired_width(f32::INFINITY),
        );
        if loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading branches…");
            });
        }
        if let Some(note) = &note {
            ui.colored_label(Color32::from_rgb(230, 170, 60), note.as_str());
        }
        if loaded && !loading && branches.is_empty() {
            ui.label(if query_empty {
                "No branches available for this project."
            } else {
                "No matching branches."
            });
        }

        egui::ScrollArea::vertical()
            .id_salt("new-task-branches")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for branch in &branches {
                    let mut badges: Vec<String> = Vec::new();
                    if branch.current {
                        badges.push("current".to_owned());
                    }
                    if branch.is_default {
                        badges.push("default".to_owned());
                    }
                    if branch.is_remote {
                        badges.push(
                            branch
                                .remote_name
                                .clone()
                                .unwrap_or_else(|| "remote".to_owned()),
                        );
                    }
                    let (enabled, action, hint): (bool, Option<BranchDestination>, &str) =
                        if branch.current && !branch.is_remote {
                            (
                                true,
                                Some(BranchDestination::ProjectFolder),
                                "runs in the project folder",
                            )
                        } else if !branch.is_remote && branch.worktree_path.is_none() {
                            (
                                true,
                                Some(BranchDestination::Worktree(branch.name.clone())),
                                "new worktree on this branch",
                            )
                        } else if branch.is_remote {
                            (false, None, "remote ref — shown for reference")
                        } else {
                            (false, None, "checked out in another worktree")
                        };
                    if !badges.is_empty() {
                        badges.push(hint.to_owned());
                    }
                    let sub = if badges.is_empty() {
                        hint.to_owned()
                    } else {
                        badges.join(" · ")
                    };
                    let picked = action.as_ref() == Some(&current_dest);
                    let label =
                        format!("{} {}\n{sub}", if picked { "✓" } else { "○" }, branch.name);
                    if ui
                        .add_enabled(
                            enabled,
                            egui::Button::new(RichText::new(label).size(19.0))
                                .min_size(egui::vec2(ui.available_width(), 60.0)),
                        )
                        .clicked()
                        && let Some(action) = action.clone()
                    {
                        dest_choice = Some(action);
                    }
                    ui.add_space(8.0);
                }
            });

        if let Some(destination) = dest_choice {
            self.new_task_branch = destination;
            self.screen = Screen::NewTask;
        }
    }

    fn show_new_task_environment(&mut self, ui: &mut egui::Ui) {
        let (back, _) = self.top_bar(ui, Some(&format!("‹ {}", self.tr("new_task"))), &self.tr("settings_environments"), false);
        if back {
            self.screen = Screen::NewTask;
            return;
        }
        let origin_line = self
            .origin
            .as_ref()
            .map_or_else(|| "Not connected".to_owned(), |o| o.to_string());
        ui.strong(format!("✓ {origin_line}"));
        ui.small("Connected environment");
        ui.add_space(8.0);
        if big_button(ui, "Open Connection settings", true) {
            self.screen = Screen::Connection;
        }
    }
}

/// One parsed chord from the effective keybindings registry: the key
/// plus the raw modifier flags it requires. Matching follows egui's
/// platform-primary semantics (egui `Modifiers.command` mirrors
/// `ctrl` off macOS and is Cmd on macOS), which is exactly the
/// web palette's `modKey` rule: `mod` = Cmd on macOS, Ctrl elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedShortcut {
    key: egui::Key,
    meta: bool,
    ctrl: bool,
    mod_key: bool,
    shift: bool,
    alt: bool,
}

impl ParsedShortcut {
    fn fallback(key: egui::Key) -> Self {
        Self {
            key,
            meta: false,
            ctrl: false,
            mod_key: true,
            shift: false,
            alt: false,
        }
    }

    fn parse(shortcut: &ShortcutView) -> Option<Self> {
        Some(Self {
            key: egui_key_for_name(&shortcut.key)?,
            meta: shortcut.meta_key,
            ctrl: shortcut.ctrl_key,
            mod_key: shortcut.mod_key,
            shift: shortcut.shift_key,
            alt: shortcut.alt_key,
        })
    }

    fn matches(&self, input: &egui::InputState) -> bool {
        let modifiers = input.modifiers;
        let (want_command, want_ctrl) = if cfg!(target_os = "macos") {
            (self.meta || self.mod_key, self.ctrl)
        } else {
            // egui mirrors ctrl into `command` off macOS, so a mod or
            // ctrl chord expects both fields set together.
            (self.ctrl || self.mod_key, self.ctrl || self.mod_key)
        };
        modifiers.command == want_command
            && modifiers.ctrl == want_ctrl
            && modifiers.shift == self.shift
            && modifiers.alt == self.alt
            && input.key_pressed(self.key)
    }
}

fn egui_key_for_name(name: &str) -> Option<egui::Key> {
    use egui::Key;
    let name = name.trim().to_ascii_lowercase();
    Some(match name.as_str() {
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "enter" | "return" => Key::Enter,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "insert" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        "arrowup" | "up" => Key::ArrowUp,
        "arrowdown" | "down" => Key::ArrowDown,
        "arrowleft" | "left" => Key::ArrowLeft,
        "arrowright" | "right" => Key::ArrowRight,
        "a" => Key::A,
        "b" => Key::B,
        "c" => Key::C,
        "d" => Key::D,
        "e" => Key::E,
        "f" => Key::F,
        "g" => Key::G,
        "h" => Key::H,
        "i" => Key::I,
        "j" => Key::J,
        "k" => Key::K,
        "l" => Key::L,
        "m" => Key::M,
        "n" => Key::N,
        "o" => Key::O,
        "p" => Key::P,
        "q" => Key::Q,
        "r" => Key::R,
        "s" => Key::S,
        "t" => Key::T,
        "u" => Key::U,
        "v" => Key::V,
        "w" => Key::W,
        "x" => Key::X,
        "y" => Key::Y,
        "z" => Key::Z,
        "0" => Key::Num0,
        "1" => Key::Num1,
        "2" => Key::Num2,
        "3" => Key::Num3,
        "4" => Key::Num4,
        "5" => Key::Num5,
        "6" => Key::Num6,
        "7" => Key::Num7,
        "8" => Key::Num8,
        "9" => Key::Num9,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    })
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;

    fn shortcut(key: &str, mod_key: bool, shift_key: bool) -> ShortcutView {
        ShortcutView {
            key: key.to_string(),
            mod_key,
            shift_key,
            ..ShortcutView::default()
        }
    }

    #[test]
    fn chord_parsing_keeps_raw_modifier_flags() {
        let parsed = ParsedShortcut::parse(&shortcut("k", true, false)).unwrap();
        assert_eq!(parsed.key, egui::Key::K);
        assert!(parsed.mod_key);
        assert!(!parsed.meta && !parsed.ctrl && !parsed.shift && !parsed.alt);

        let shifted = ParsedShortcut::parse(&shortcut("K", false, true)).unwrap();
        assert_eq!(shifted.key, egui::Key::K);
        assert!(shifted.shift);
        assert!(!shifted.mod_key && !shifted.ctrl && !shifted.meta);
    }

    #[test]
    fn chord_key_names_cover_upstream_spellings() {
        assert_eq!(egui_key_for_name("Escape"), Some(egui::Key::Escape));
        assert_eq!(egui_key_for_name("arrowdown"), Some(egui::Key::ArrowDown));
        assert_eq!(egui_key_for_name("7"), Some(egui::Key::Num7));
        assert_eq!(egui_key_for_name("f5"), Some(egui::Key::F5));
        assert_eq!(egui_key_for_name("hyperdrive"), None);
        assert_eq!(egui_key_for_name(""), None);
    }

    #[test]
    fn fallback_chords_match_the_legacy_hardcoded_gestures() {
        let palette = ParsedShortcut::fallback(egui::Key::K);
        assert_eq!(palette.key, egui::Key::K);
        assert!(palette.mod_key);
        assert!(!palette.shift && !palette.alt);
    }
}
