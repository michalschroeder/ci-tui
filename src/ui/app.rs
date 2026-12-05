//! Application state management for the TUI.
//!
//! This module contains the [`App`] struct which holds all state needed to
//! render the UI and track check execution. It handles navigation, filtering,
//! fix operations, and system stats tracking.
//!
//! # Key Types
//!
//! - [`App`]: Main application state container
//! - [`StatusFilter`]: Filter for displaying checks by status
//! - [`PreCommandState`]: State tracking for pre-commands

use crate::cache::{file_hash, input_paths};
use crate::checks::{CheckToRun, Decision, Severity};
use crate::config::CiConfig;
use crate::git::ChangedFiles;
use crate::runner::{append_output, CheckResult, CheckStatus, PreCommandOutcome, RunnerEvent};
use crate::watch::{SavedCheck, WatchBatch};
use ratatui::layout::{Position, Rect};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// True when `(col, row)` falls inside `area`. Shared by every mouse
/// hit-test (output panel scroll, checks list click) so they all use the
/// same point-in-rect convention.
fn contains_point(area: Rect, col: u16, row: u16) -> bool {
    area.contains(Position { x: col, y: row })
}

/// `first` then `second`, on a new line if `first` does not end with one
fn join_output(first: &str, second: &str) -> String {
    if first.is_empty() || second.is_empty() || first.ends_with('\n') {
        format!("{first}{second}")
    } else {
        format!("{first}\n{second}")
    }
}

/// Maximum number of CPU samples kept for the sparkline. Exceeds any
/// realistic panel width so the graph fills the panel once history builds up
/// (#192); rendering trims to the actual width.
const MAX_HISTORY_SAMPLES: usize = 512;

/// Bytes in one GiB
const BYTES_PER_GIB: f64 = 1_073_741_824.0;

/// Default assumed output-panel height before first render measures it
const DEFAULT_OUTPUT_VISIBLE_LINES: usize = 20;

/// How long a status message stays visible before auto-dismissing
pub const STATUS_MESSAGE_TTL: Duration = Duration::from_secs(3);

/// Filter for which checks to display in the UI
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    /// Show all checks
    All,
    /// Show only failed checks
    Failed,
}

/// Status of a pre-command
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreCommandStatus {
    Pending,
    Running,
    Passed,
    Failed,
    /// Failed with `on_failure: continue`: the group went on as if it passed
    Ignored,
    /// Not run: no check of the group runs (served from the result cache,
    /// or on-demand only), or an earlier pre-command stopped the group / run
    /// (reason in its output); a single run of one of them runs it first
    Skipped,
}

impl PreCommandStatus {
    /// Failed, ignored (`on_failure: continue`) or not: shown under the
    /// Failed filter, keeps its group from auto-collapsing
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed | Self::Ignored)
    }
}

/// What a single check run (retry, on-demand, all files) does about its
/// group's pre-commands, see [`App::claim_group_setup`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSetup {
    /// Nothing to run: no pre-commands, or all passed
    Ready,
    /// Run them first: not (all) passed, and the runner will not run them
    /// (e.g. a group served fully from the result cache)
    Run,
    /// Wait: the runner will run them, or they are running now
    Busy,
}

/// State of a pre-command for UI display
#[derive(Debug, Clone)]
pub struct PreCommandState {
    pub group: String,
    pub name: String,
    pub status: PreCommandStatus,
    pub output: String,
    pub duration_ms: u64,
}

/// A fix command ready to execute
#[derive(Debug, Clone)]
pub struct FixJob {
    /// Check being fixed (provides id, container override and env)
    pub check: CheckToRun,
    /// Resolved fix command with files substituted
    pub command: String,
}

/// State for fix and fix-all operations
#[derive(Debug, Default)]
pub struct FixState {
    /// True while a fix command is running
    pub running: bool,
    /// Result of the last fix command
    pub result: Option<CheckResult>,
    /// True while fix-all is running
    pub all_running: bool,
    /// Results from fix-all operation
    pub all_results: Vec<CheckResult>,
    /// Total number of fixes in fix-all
    pub all_total: usize,
    /// Re-run a check after its fix passed (off with `--no-verify`)
    pub verify: bool,
    /// Checks whose fix verification is running or waits for its turn
    pub verifying: HashSet<String>,
}

/// System monitoring history (updated by background stats worker)
#[derive(Debug)]
pub struct SysStats {
    /// CPU usage history for sparkline (percentage values)
    pub cpu_history: VecDeque<f32>,
    /// Current memory usage in bytes
    pub mem_used_bytes: u64,
    /// Total memory in bytes (0 until first stats sample arrives)
    pub mem_total_bytes: u64,
}

impl Default for SysStats {
    fn default() -> Self {
        Self {
            cpu_history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES + 1),
            mem_used_bytes: 0,
            mem_total_bytes: 0,
        }
    }
}

/// How a status message leaves the footer (any keypress also dismisses it)
///
/// The deadline lives inside `Info` so only info messages can expire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusKind {
    /// Auto-dismisses at `expires_at`
    Info { expires_at: Instant },
    /// Stays until a keypress so failures are not missed
    Error,
    /// Stays until the work it describes finishes. `check_id` names the
    /// check whose result ends it; `None` is not check-owned (git refresh)
    /// and is cleared by its own path, never by a check result.
    Progress { check_id: Option<String> },
}

impl StatusKind {
    /// Info message that auto-dismisses `STATUS_MESSAGE_TTL` from now
    pub fn info() -> Self {
        Self::Info {
            expires_at: Instant::now() + STATUS_MESSAGE_TTL,
        }
    }

    /// Progress message owned by `check_id` (cleared by its result only)
    pub fn progress_for(check_id: impl Into<String>) -> Self {
        Self::Progress {
            check_id: Some(check_id.into()),
        }
    }
}

/// Footer status message
#[derive(Debug, Clone)]
pub struct StatusMessage {
    pub text: String,
    pub kind: StatusKind,
}

/// State of an in-progress or confirmed output search (`/` key)
#[derive(Debug, Clone, Default)]
pub struct SearchState {
    /// Query typed so far (or confirmed on `Enter`)
    pub query: String,
    /// True while the query is still being typed (before `Enter`)
    pub typing: bool,
    /// Logical (unwrapped) line indices in the output that matched the
    /// query, populated when the search is confirmed
    pub matches: Vec<usize>,
}

/// UI view state: selection, scrolling, filtering, toggles, status line
#[derive(Debug)]
pub struct ViewState {
    /// Index of currently selected item in the filtered list
    pub selected_check: usize,
    /// Scroll position in output panel
    pub output_scroll: usize,
    /// Number of visible lines in output area (updated during render)
    pub output_visible_lines: usize,
    /// Current filter for check list
    pub status_filter: StatusFilter,
    /// Whether to show full command in output panel
    pub show_full_command: bool,
    /// Status message shown in the footer
    pub status_message: Option<StatusMessage>,
    /// First visible row of the checks list (kept so the list scrolls only
    /// when the selection leaves the window)
    pub checks_list_offset: usize,
    /// Rendered area of the checks list panel (updated during render, used
    /// for mapping mouse clicks back to a selectable item)
    pub checks_list_area: Rect,
    /// Folded groups (keys): their header shows, their children don't
    pub collapsed_groups: HashSet<String>,
    /// Groups the user folded/unfolded by hand; auto-collapse skips them
    pub manual_folds: HashSet<String>,
    /// Rendered area of the output panel (updated during render, used for
    /// mapping mouse wheel scroll events)
    pub output_area: Rect,
    /// True while the `?` help overlay is shown; swallows all other keys
    pub help_visible: bool,
    /// CPU/MEM graph panel shown (closed by default, `--stats` starts it
    /// open, `m` toggles; kept by `R`). The header shows the figures either way
    pub stats_visible: bool,
    /// Output panel zoomed to the full area minus footer (`z` toggles, `Esc`
    /// leaves); pure view state
    pub output_zoomed: bool,
    /// First visible line of the `?` help overlay (clamped when drawn)
    pub help_scroll: usize,
    /// Output search state (`/` key); `None` when not searching
    pub search: Option<SearchState>,
    /// Keep the output panel pinned to the bottom while the selected check
    /// is running (streamed output). Off after scrolling up / Home / search
    /// jump; on again at the bottom (End) or on selection change.
    pub follow_output: bool,
    /// Selection changed or the selected check failed: on the next render,
    /// scroll a failed check to its first error line (see
    /// [`App::apply_pending_error_jump`])
    pub pending_error_jump: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            selected_check: 0,
            output_scroll: 0,
            output_visible_lines: DEFAULT_OUTPUT_VISIBLE_LINES,
            status_filter: StatusFilter::All,
            show_full_command: false,
            status_message: None,
            checks_list_offset: 0,
            checks_list_area: Rect::default(),
            collapsed_groups: HashSet::new(),
            manual_folds: HashSet::new(),
            output_area: Rect::default(),
            help_visible: false,
            stats_visible: false,
            output_zoomed: false,
            help_scroll: 0,
            search: None,
            follow_output: true,
            pending_error_jump: false,
        }
    }
}

/// Progress state for the current check run
#[derive(Debug)]
pub struct RunState {
    /// Currently executing group name
    pub current_group: Option<String>,
    /// True when all checks have completed
    pub all_finished: bool,
    /// When the run started
    pub started_at: Option<Instant>,
    /// When the run finished
    pub finished_at: Option<Instant>,
    /// Currently running pre-command index
    pub current_pre_command: Option<usize>,
    /// Retry-all git refresh in flight (blocks a second 'R')
    pub refresh_pending: bool,
    /// User pressed a key / clicked / scrolled during this run: skip the
    /// end-of-run auto-select of the first failed check
    pub user_interacted: bool,
    /// Check id -> group whose pre-commands its single run took over,
    /// until its result arrives (see [`App::claim_group_setup`])
    pub setup_claims: HashMap<String, String>,
    /// The main loop handled this run's end (notification sent if enabled)
    pub end_reported: bool,
    /// `--watch` re-runs waiting to start (see [`App::queue_watch`])
    pub watch_queue: Vec<WatchRun>,
    /// Check id -> its latest run's start snapshot (`--watch` only, see
    /// [`App::queue_watch`])
    pub run_snapshots: HashMap<String, Snapshot>,
}

impl RunState {
    /// Fresh run state with the clock started now
    fn started_now() -> Self {
        Self {
            current_group: None,
            all_finished: false,
            started_at: Some(Instant::now()),
            finished_at: None,
            current_pre_command: None,
            refresh_pending: false,
            user_interacted: false,
            setup_claims: HashMap::new(),
            end_reported: false,
            watch_queue: Vec::new(),
            run_snapshots: HashMap::new(),
        }
    }
}

/// A `--watch` re-run waiting to start ([`App::queue_watch`])
#[derive(Debug)]
pub struct WatchRun {
    /// The check as the saves selected it
    pub check: CheckToRun,
    /// Saved files (exec-root-relative) of the batches that queued it, per batch
    /// only the check's inputs ([`App::queue_watch`])
    pub saved: Vec<String>,
    /// The runner still owed the check (pending / queued) when last seen:
    /// this entry waits for that run's end and does not cancel it (a later
    /// batch replaces the entry, which then takes the running path). Then
    /// the run's start snapshot decides ([`App::own_writes`]): its command
    /// was resolved before the save, so a newly matched file is not in it.
    pub runner_owed: bool,
    /// The check's running run was cancelled for this re-run (sent once)
    pub cancel_sent: bool,
}

impl WatchRun {
    pub fn new(check: CheckToRun, saved: Vec<String>) -> Self {
        Self {
            check,
            saved,
            runner_owed: false,
            cancel_sent: false,
        }
    }
}

/// Content hash per resolved file when a check run started; `None` =
/// missing / unreadable ([`App::queue_watch`])
pub type Snapshot = HashMap<PathBuf, Option<u64>>;

/// Snapshot entry of `path`: its current content hash
fn hashed(path: PathBuf) -> (PathBuf, Option<u64>) {
    let hash = file_hash(&path);
    (path, hash)
}

/// Represents an item that can be selected in the checks list
#[derive(Debug, Clone)]
pub enum SelectableItem<'a> {
    /// Group header row (group key); Space/Enter folds it
    Group(&'a str),
    PreCommand(&'a PreCommandState),
    Check(&'a CheckToRun),
}

/// Owned identity of a list row, so a fold that shifts row indices can put
/// the selection back on the same row (borrowed [`SelectableItem`]s cannot
/// outlive the mutation)
#[derive(Debug, Clone)]
enum ItemKey {
    Group(String),
    PreCommand { group: String, name: String },
    Check { group: String, id: String },
}

impl ItemKey {
    fn of(item: &SelectableItem<'_>) -> Self {
        match item {
            SelectableItem::Group(group) => Self::Group(group.to_string()),
            SelectableItem::PreCommand(pc) => Self::PreCommand {
                group: pc.group.clone(),
                name: pc.name.clone(),
            },
            SelectableItem::Check(check) => Self::Check {
                group: check.group().to_string(),
                id: check.id().to_string(),
            },
        }
    }

    fn group(&self) -> &str {
        match self {
            Self::Group(group) | Self::PreCommand { group, .. } | Self::Check { group, .. } => {
                group
            }
        }
    }

    /// Compare against a borrowed row without allocating a key for it
    fn matches(&self, item: &SelectableItem<'_>) -> bool {
        match (self, item) {
            (Self::Group(group), SelectableItem::Group(g)) => group == g,
            (Self::PreCommand { group, name }, SelectableItem::PreCommand(pc)) => {
                *group == pc.group && *name == pc.name
            }
            (Self::Check { id, .. }, SelectableItem::Check(check)) => id == check.id(),
            _ => false,
        }
    }
}

/// Build initial CheckResult for a check based on its state
pub(crate) fn initial_result_for_check(check: &CheckToRun) -> CheckResult {
    match check.decision() {
        Decision::Skipped => CheckResult::skipped(check.id()),
        Decision::OnDemand => CheckResult::on_demand(check.id()),
        Decision::Run => CheckResult::pending(check.id()),
    }
}

/// Build pre-command state list from config for active groups
fn build_pre_commands(
    config: &CiConfig,
    active_groups: &std::collections::HashSet<&str>,
) -> Vec<PreCommandState> {
    let mut pre_commands = Vec::new();
    for (group_name, group_config) in config.groups() {
        if !active_groups.contains(group_name) {
            continue;
        }
        for pre_cmd in &group_config.pre_commands {
            pre_commands.push(PreCommandState {
                group: group_name.to_string(),
                name: pre_cmd.name.clone(),
                status: PreCommandStatus::Pending,
                output: String::new(),
                duration_ms: 0,
            });
        }
    }
    pre_commands
}

/// Application state for the TUI
///
/// Contains all data needed to render the UI and track check execution,
/// including check results, system stats, and UI state.
pub struct App {
    /// CI configuration loaded from YAML
    pub(crate) config: CiConfig,
    /// Files changed compared to base branch
    pub(crate) changed_files: ChangedFiles,
    /// Checks to be executed
    pub checks: Vec<CheckToRun>,
    /// Results indexed by check ID
    pub results: HashMap<String, CheckResult>,
    /// Current git branch name
    pub(crate) current_branch: String,
    /// Active `--only` / `--group` filter, shown in the header
    pub filter_notice: Option<String>,
    /// Render colors; off with `--color never` / `--no-color` / `NO_COLOR`
    /// (text modifiers stay)
    pub color: bool,
    /// `--watch` is on: saves re-run affected checks (shown in the header)
    pub watching: bool,
    /// Where `--watch` snapshot paths resolve (changed, saved and discovered
    /// files alike: the execution root); `None` = no snapshots (no `--watch`)
    pub watch_root: Option<PathBuf>,

    /// Width of the output panel area (updated during render, used for
    /// command-line truncation when counting rendered lines)
    pub(crate) output_area_width: u16,

    /// Cached parsed ANSI text + wrapped line count for the output panel
    /// (see [`crate::ui::dashboard::output_line_count`] and
    /// [`super::dashboard::OutputCache`]). Avoids re-parsing/re-wrapping
    /// output every frame when nothing about it changed (#126).
    pub(crate) output_cache: Option<super::dashboard::OutputCache>,

    /// UI view state: selection, scrolling, filtering, toggles, status line
    pub(crate) view: ViewState,

    /// Progress state for the current check run
    pub run: RunState,

    // Pre-command state
    /// Pre-commands and their status (group, name, status, output)
    pub(crate) pre_commands: Vec<PreCommandState>,

    /// State for fix and fix-all operations
    pub(crate) fix: FixState,

    /// System monitoring history (updated by background stats worker)
    pub(crate) sys: SysStats,

    /// Dirty flag - set when state changes, cleared after render
    /// Used to avoid unnecessary re-renders for better responsiveness
    pub(crate) needs_redraw: bool,
}

/// Number of checks per status bucket
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub passed: usize,
    /// Failed or timed out, `allow_failure` checks excluded
    pub failed: usize,
    /// Failed or timed-out `allow_failure` checks
    pub warnings: usize,
    /// Pending or running
    pub pending: usize,
    pub on_demand: usize,
    /// Nothing to run (`{files}` command with no matching file)
    pub skipped: usize,
    /// Cancelled by the user (neither passed nor failed)
    pub cancelled: usize,
}

impl StatusCounts {
    /// Checks that ran to an outcome (passed, failed, warning or cancelled)
    pub fn completed(&self) -> usize {
        self.passed + self.failed + self.warnings + self.cancelled
    }

    /// Nothing ran and something was left out: all checks skipped or
    /// on-demand
    pub fn nothing_ran(&self) -> bool {
        self.auto_run() == 0 && self.skipped + self.on_demand > 0
    }

    /// Checks the run covers: all but skipped and untriggered on-demand ones
    pub fn auto_run(&self) -> usize {
        self.completed() + self.pending
    }
}

/// What the currently selected check can do — computed once, read many times per frame
#[derive(Debug, Clone, Copy)]
pub struct SelectedCaps {
    pub can_fix: bool,
    pub can_retry: bool,
    pub can_trigger: bool,
    pub can_run_all_files: bool,
    pub can_cancel: bool,
}

impl App {
    /// Create app state; results start pending, skipped or on-demand per check
    pub fn new(
        config: CiConfig,
        changed_files: ChangedFiles,
        checks: Vec<CheckToRun>,
        current_branch: String,
    ) -> Self {
        // Initialize results - skipped for checks with {files} and no matches,
        // on_demand for manual triggers, pending for auto-run
        let results: HashMap<String, CheckResult> = checks
            .iter()
            .map(|check| (check.id().to_string(), initial_result_for_check(check)))
            .collect();

        // Build pre-commands list from config (only for groups that have checks)
        let active_groups: std::collections::HashSet<&str> =
            checks.iter().map(|c| c.group()).collect();
        let pre_commands = build_pre_commands(&config, &active_groups);

        let mut app = Self {
            config,
            changed_files,
            checks,
            results,
            current_branch,
            filter_notice: None,
            color: true,
            watching: false,
            watch_root: None,
            output_area_width: 80,
            output_cache: None,
            view: ViewState::default(),
            run: RunState::started_now(),
            pre_commands,
            fix: FixState::default(),
            sys: SysStats::default(),
            needs_redraw: true, // Initial render needed
        };
        app.skip_unowed_setups();
        app.select_initial_item();
        app
    }

    /// Start on the first check / pre-command rather than the first group
    /// header, so the output panel shows something useful right away
    fn select_initial_item(&mut self) {
        let first = self
            .selectable_items()
            .position(|item| !matches!(item, SelectableItem::Group(_)));
        self.view.selected_check = first.unwrap_or(0);
    }

    /// Reset for retry - update changed files and checks, reset results
    pub fn reset_for_retry(&mut self, changed_files: ChangedFiles, checks: Vec<CheckToRun>) {
        self.changed_files = changed_files;

        // Reset results - skipped for checks with {files} and no matches,
        // on_demand for manual triggers, pending for auto-run
        self.results = checks
            .iter()
            .map(|check| (check.id().to_string(), initial_result_for_check(check)))
            .collect();

        // Reset pre-commands
        let active_groups: std::collections::HashSet<&str> =
            checks.iter().map(|c| c.group()).collect();
        self.pre_commands = build_pre_commands(&self.config, &active_groups);
        self.checks = checks;

        // Reset state; manual folds and the graph panel survive,
        // auto-collapsed groups reopen
        let manual_folds = std::mem::take(&mut self.view.manual_folds);
        let collapsed_groups = self
            .view
            .collapsed_groups
            .iter()
            .filter(|g| manual_folds.contains(*g))
            .cloned()
            .collect();
        self.view = ViewState {
            status_filter: self.view.status_filter,
            output_visible_lines: self.view.output_visible_lines,
            collapsed_groups,
            manual_folds,
            output_zoomed: self.view.output_zoomed,
            stats_visible: self.view.stats_visible,
            ..ViewState::default()
        };
        self.select_initial_item();
        self.run = RunState::started_now();
        self.skip_unowed_setups();
        self.fix = FixState::default();
        // sys stats deliberately survive retries
        self.output_cache = None;
        self.needs_redraw = true;
    }

    /// Show checks served from the result cache as passed without running
    /// (see [`CheckResult::cached`]). Pre-commands of groups left without a
    /// pending check show as skipped: the runner does not run them.
    pub fn mark_cached<'a>(&mut self, check_ids: impl IntoIterator<Item = &'a str>) {
        for id in check_ids {
            self.results.insert(id.to_string(), CheckResult::cached(id));
        }
        self.skip_unowed_setups();
        self.needs_redraw = true;
    }

    /// True while the runner will still run `group`'s pre-commands: the run
    /// is on and a check of the group waits for it
    fn runner_owes_setup(&self, group: &str) -> bool {
        let pending = |c: &&CheckToRun| {
            self.results
                .get(c.id())
                .is_some_and(|r| r.status == CheckStatus::Pending)
        };
        !self.run.all_finished && self.checks_in_group(group).iter().any(pending)
    }

    /// Show pending pre-commands the runner will not run as skipped
    fn skip_unowed_setups(&mut self) {
        let unowed: HashSet<String> = self
            .pre_commands
            .iter()
            .filter(|p| !self.runner_owes_setup(&p.group))
            .map(|p| p.group.clone())
            .collect();
        let idle = |row: &&mut PreCommandState| {
            row.status == PreCommandStatus::Pending && unowed.contains(&row.group)
        };
        for row in self.pre_commands.iter_mut().filter(idle) {
            row.status = PreCommandStatus::Skipped;
        }
    }

    /// Show non-fatal warnings (test discovery, docker preflight) in the
    /// footer; no-op when empty
    pub fn show_warnings(&mut self, warnings: &[String]) {
        if !warnings.is_empty() {
            self.set_status_message(StatusKind::Error, warnings.join("; "));
        }
    }

    /// Store a git-refreshed file list and check (single-check retry)
    pub fn replace_check(&mut self, changed_files: ChangedFiles, check: CheckToRun) {
        self.changed_files = changed_files;
        if let Some(slot) = self.checks.iter_mut().find(|c| c.id() == check.id()) {
            *slot = check;
        }
        // resolved_command is part of OutputCacheKey::Check, so a changed
        // command line invalidates the cache on the next read without a
        // manual clear here.
        self.needs_redraw = true;
    }

    /// Queue `--watch` re-runs of `batch`'s checks (as the saves selected
    /// them) with the saved files that are their inputs, replacing queued
    /// ones of the same id (their saved files kept); the main loop starts
    /// them. Own writes are told apart by content: each run start snapshots
    /// the check's input files ([`Self::snapshot_run_start`], plus the saved
    /// files of the `--watch` re-run it is), and a re-run whose saved files
    /// all hash as in that snapshot is dropped ([`Self::own_writes`]): a
    /// touch, or what the check (a formatter, generated files) or its fix
    /// wrote, which its run saw.
    pub fn queue_watch(&mut self, batch: WatchBatch) {
        let queue = &mut self.run.watch_queue;
        for SavedCheck { check, saved } in batch.checks {
            let same = queue.iter().position(|q| q.check.id() == check.id());
            let replaced = same.map(|idx| queue.remove(idx).saved);
            let mut paths: Vec<String> = saved
                .into_iter()
                .chain(replaced.into_iter().flatten())
                .collect();
            paths.sort();
            paths.dedup();
            queue.push(WatchRun::new(check, paths));
        }
    }

    /// Every saved file of `queued` hashes as in its check's latest run
    /// start snapshot, which holds that run's own selection (a file the
    /// snapshot lacks differs, so a file the run's command left out does):
    /// the run saw them, nothing to re-run for. A file missing or unreadable
    /// both at the start and now is unchanged (a check's transient file).
    /// False without saved files or snapshot.
    pub fn own_writes(&self, queued: &WatchRun) -> bool {
        let (Some(root), Some(snapshot)) = (
            &self.watch_root,
            self.run.run_snapshots.get(queued.check.id()),
        ) else {
            return false;
        };
        let unchanged = |file: &String| {
            let path = root.join(file);
            snapshot
                .get(&path)
                .is_some_and(|hash| *hash == file_hash(&path))
        };
        !queued.saved.is_empty() && queued.saved.iter().all(unchanged)
    }

    /// Add the saved files of the `--watch` re-run that just started
    /// `check_id`, or the saves queued for a run that reads the tree, to its
    /// run start snapshot; paths it already holds are not read again
    pub fn snapshot_saved(&mut self, check_id: &str, saved: &[String]) {
        let (Some(root), Some(snapshot)) =
            (&self.watch_root, self.run.run_snapshots.get_mut(check_id))
        else {
            return;
        };
        let paths = saved.iter().map(|file| root.join(file));
        let new: Vec<PathBuf> = paths.filter(|p| !snapshot.contains_key(p)).collect();
        snapshot.extend(new.into_iter().map(hashed));
    }

    /// A fix or fix-all runs, or a fix verification runs / waits: `--watch`
    /// re-runs wait (fixes edit files; verifications are not cancelled)
    pub fn fixing(&self) -> bool {
        self.fix.running || self.fix.all_running || !self.fix.verifying.is_empty()
    }

    /// A single run of a check in `group` may start without exceeding the
    /// group's concurrency: one at a time for `parallel: false`, else its
    /// `max_parallel`. A sibling the runner still owes takes a slot (it
    /// starts as soon as one frees); a run that ended owes none.
    pub fn group_slot_free(&self, group: &str) -> bool {
        let limit = match self.config.get_group(group) {
            Some(config) if config.parallel => self.config.group_parallel_limit(Some(config)),
            _ => 1,
        };
        let takes_slot = |c: &&CheckToRun| {
            self.results.get(c.id()).is_some_and(|r| match r.status {
                CheckStatus::Running => true,
                CheckStatus::Pending | CheckStatus::Queued => !self.run.all_finished,
                _ => false,
            })
        };
        self.checks_in_group(group)
            .into_iter()
            .filter(takes_slot)
            .count()
            < limit
    }

    /// Get total elapsed time
    pub fn elapsed_time(&self) -> std::time::Duration {
        let Some(started) = self.run.started_at else {
            return std::time::Duration::ZERO;
        };
        self.run
            .finished_at
            .map(|finished| finished.duration_since(started))
            .unwrap_or_else(|| started.elapsed())
    }

    /// Compute all selected-check capabilities with a single selection lookup
    pub fn selected_capabilities(&self) -> SelectedCaps {
        let busy = self.fix.running || self.fix.all_running;
        let selected = self.selected_check();
        let status = selected
            .and_then(|c| self.results.get(c.id()))
            .map(|r| r.status.clone());
        let has_fix = selected.map(|c| c.has_fix()).unwrap_or(false);
        let finished = status.as_ref().is_some_and(CheckStatus::is_finished);
        SelectedCaps {
            can_fix: !busy && status.as_ref().is_some_and(CheckStatus::is_failure) && has_fix,
            can_retry: !busy && finished,
            can_trigger: !busy && status == Some(CheckStatus::OnDemand),
            can_run_all_files: !busy && (finished || status == Some(CheckStatus::OnDemand)),
            can_cancel: matches!(status, Some(CheckStatus::Queued | CheckStatus::Running)),
        }
    }

    /// Get the fix job for the selected check
    pub fn get_selected_fix_command(&self) -> Option<FixJob> {
        Self::fix_job(self.selected_check()?)
    }

    /// Mark fix as started
    pub fn start_fix(&mut self) {
        self.fix.running = true;
        self.fix.result = None;
        // Fix-all results take precedence in the output panel; clear them so
        // this fix's result is shown
        self.fix.all_results.clear();
        self.needs_redraw = true;
    }

    /// Store fix result
    pub fn finish_fix(&mut self, result: CheckResult) {
        self.fix.running = false;
        self.fix.result = Some(result);
        self.needs_redraw = true;
    }

    fn is_fixable(&self, check: &CheckToRun) -> bool {
        self.results
            .get(check.id())
            .is_some_and(|r| r.status.is_failure() && check.has_fix())
    }

    /// Get all failed checks that can be fixed
    pub fn get_fixable_checks(&self) -> Vec<&CheckToRun> {
        self.checks
            .iter()
            .filter(|check| self.is_fixable(check))
            .collect()
    }

    /// Check if there are any checks that can be fixed
    pub fn can_fix_all(&self) -> bool {
        if self.fix.running || self.fix.all_running {
            return false;
        }
        !self.get_fixable_checks().is_empty()
    }

    /// Get fix jobs for all fixable checks
    pub fn get_all_fix_commands(&self) -> Vec<FixJob> {
        self.get_fixable_checks()
            .into_iter()
            .filter_map(Self::fix_job)
            .collect()
    }

    fn fix_job(check: &CheckToRun) -> Option<FixJob> {
        Some(FixJob {
            command: check.resolved_fix_command.clone()?,
            check: check.clone(),
        })
    }

    /// Start fix-all operation
    pub fn start_fix_all(&mut self, total: usize) {
        self.fix.all_running = true;
        self.fix.all_results = Vec::new();
        self.fix.all_total = total;
        self.fix.result = None;
        self.needs_redraw = true;
    }

    /// Add a result from fix-all
    pub fn add_fix_all_result(&mut self, result: CheckResult) {
        self.fix.all_results.push(result);
        self.needs_redraw = true;
    }

    /// Finish fix-all operation
    pub fn finish_fix_all(&mut self) {
        self.fix.all_running = false;
        self.needs_redraw = true;
    }

    /// Mark a retry-all git refresh as in flight and show its progress
    pub fn start_refresh(&mut self) {
        self.run.refresh_pending = true;
        self.set_status_message(
            StatusKind::Progress { check_id: None },
            "Refreshing changed files...",
        );
    }

    /// Work in flight besides the runner: a single check run (retry, 't',
    /// group setup wait), a fix, or a retry-all git refresh
    pub fn busy(&self) -> bool {
        self.fix.running
            || self.fix.all_running
            || self.run.refresh_pending
            || self
                .results
                .values()
                .any(|r| matches!(r.status, CheckStatus::Queued | CheckStatus::Running))
    }

    /// Check if retry-all can start (blocked while fixes edit files)
    pub fn can_retry_all(&self) -> bool {
        !self.fix.running && !self.fix.all_running && !self.run.refresh_pending
    }

    /// Reset a check's result to Running and clear previous output/timing
    fn reset_result_to_running(&mut self, check_id: &str) {
        self.snapshot_run_start(check_id);
        if let Some(result) = self.results.get_mut(check_id) {
            // Untimed until the command starts (`CheckStarted`): refresh
            // and pre-commands don't count
            *result = CheckResult {
                status: CheckStatus::Running,
                ..CheckResult::pending(check_id)
            };
        }
        self.clamp_selection();
    }

    /// State of `group`'s pre-commands for a single check run; ignored
    /// failures count as done (the group went on without them)
    pub fn group_setup(&self, group: &str) -> GroupSetup {
        let mut rows = self.pre_commands.iter().filter(|p| p.group == group);
        let done = |p: &PreCommandState| {
            matches!(
                p.status,
                PreCommandStatus::Passed | PreCommandStatus::Ignored
            )
        };
        if rows.clone().all(done) {
            return GroupSetup::Ready;
        }
        let running = rows.any(|p| p.status == PreCommandStatus::Running);
        let claimed = self.run.setup_claims.values().any(|g| g == group);
        match running || claimed || self.runner_owes_setup(group) {
            true => GroupSetup::Busy,
            false => GroupSetup::Run,
        }
    }

    /// [`Self::group_setup`] for a single run of `check_id`; on
    /// [`GroupSetup::Run`] the run owns the pre-commands (others in the
    /// group wait) until its result arrives
    pub fn claim_group_setup(&mut self, group: &str, check_id: &str) -> GroupSetup {
        let setup = self.group_setup(group);
        if setup == GroupSetup::Run {
            let (check_id, group) = (check_id.to_string(), group.to_string());
            self.run.setup_claims.insert(check_id, group);
        }
        setup
    }

    /// Drop the pre-commands claim of `check_id`'s run (its result arrived).
    /// Rows it left running (cancelled mid-setup) go back to skipped, so the
    /// next single run starts the setup over.
    fn release_group_setup(&mut self, check_id: &str) {
        let Some(group) = self.run.setup_claims.remove(check_id) else {
            return;
        };
        let running =
            |row: &PreCommandState| row.group == group && row.status == PreCommandStatus::Running;
        let current = self.run.current_pre_command;
        if current.is_some_and(|idx| self.pre_commands.get(idx).is_some_and(running)) {
            self.run.current_pre_command = None;
        }
        for row in self.pre_commands.iter_mut().filter(|row| running(row)) {
            row.status = PreCommandStatus::Skipped;
        }
    }

    /// Snapshot `check_id`'s input files as its run starts, unless it is
    /// already running; `--watch` only (reads files: [`Self::queue_watch`]).
    /// Inputs come from the file list the check was selected from
    /// ([`CheckToRun::selected_from`]), not the latest refresh, so for a
    /// runner run the snapshot holds what the run takes. A single re-run (`r`,
    /// `--watch`) snapshots before its refresh, with the saved files it adds
    /// ([`Self::snapshot_saved`]): the safe direction, a file the refresh
    /// adds is not claimed. A run that takes no file list reads the tree, so
    /// it also sees the saves queued for it by now.
    fn snapshot_run_start(&mut self, check_id: &str) {
        let status = self.results.get(check_id).map(|r| &r.status);
        let Some(root) = self
            .watch_root
            .as_ref()
            .filter(|_| status.is_some_and(|s| *s != CheckStatus::Running))
        else {
            return;
        };
        let Some(check) = self.checks.iter().find(|c| c.id() == check_id) else {
            return;
        };
        let paths = input_paths(check, root);
        let snapshot = paths.into_iter().map(hashed).collect();
        let reads_tree = !check.takes_file_list();
        self.run
            .run_snapshots
            .insert(check_id.to_string(), snapshot);
        let queue = &self.run.watch_queue;
        let queued = queue.iter().find(|q| q.check.id() == check_id);
        if let Some(saved) = queued.filter(|_| reads_tree).map(|q| q.saved.clone()) {
            self.snapshot_saved(check_id, &saved);
        }
    }

    /// Mark a check as running (preparing to execute): on-demand 't', or
    /// a fix verification re-run (fix results stay shown)
    pub fn mark_running(&mut self, check_id: &str) {
        self.reset_result_to_running(check_id);
        self.needs_redraw = true;
    }

    /// [`Self::mark_running`] for a fix verification, which holds back
    /// `--watch` re-runs until its result ([`Self::fixing`])
    pub fn mark_verifying(&mut self, check_id: &str) {
        self.mark_running(check_id);
        self.fix.verifying.insert(check_id.to_string());
    }

    /// Reset a single check to running for retry, clearing fix results
    pub fn reset_check_for_retry(&mut self, check_id: &str) {
        self.mark_running(check_id);
        self.fix.result = None;
        self.fix.all_results.clear();
    }

    /// Store a finished check result (runner, retry or run-all-files),
    /// releasing its pre-commands claim
    pub fn set_retry_result(&mut self, result: CheckResult) {
        self.release_group_setup(&result.check_id);
        self.fix.verifying.remove(&result.check_id);
        self.insert_result(result);
        self.clamp_selection();
        self.needs_redraw = true;
    }

    /// Store a finished result. A cancel result carries no output (the
    /// command was killed), so a running check's streamed output is kept
    /// with the result's message appended; a cancel is timed from the live
    /// start (none if cancelled before it). A timeout result already holds
    /// the output streamed until it expired (see
    /// [`crate::runner::execute_command_with_executor`]). A group that is
    /// now fully passed auto-collapses; the selection stays on its row. A
    /// failure of the selected check arms the jump to its first error line.
    fn insert_result(&mut self, mut result: CheckResult) {
        // Captured before the insert: under the Failed filter a status
        // change adds/removes rows, shifting the selected index
        let selected = self.selected_item().map(|item| ItemKey::of(&item));
        let cancelled = result.status == CheckStatus::Cancelled;
        if cancelled {
            self.time_cancel(&mut result);
        }
        if let Some(streamed) = self
            .results
            .get(&result.check_id)
            .filter(|r| cancelled && r.status == CheckStatus::Running)
        {
            result.output = join_output(&streamed.output, &result.output);
            result.error_output = join_output(&streamed.error_output, &result.error_output);
        }
        let selected_failed = result.status.is_failure()
            && matches!(&selected, Some(ItemKey::Check { id, .. }) if *id == result.check_id);
        self.results.insert(result.check_id.clone(), result);
        self.auto_collapse_keeping_selection(selected);
        if selected_failed {
            self.view.pending_error_jump = true;
        }
    }

    /// Time a cancel from the live start (none if cancelled before it)
    fn time_cancel(&self, result: &mut CheckResult) {
        let Some(running) = self.results.get(&result.check_id) else {
            return;
        };
        if let Some(since) = running.live_since() {
            result.duration_ms = since.elapsed().as_millis() as u64;
            result.started_at = running.started_at;
        }
    }

    /// Show a status message in the footer
    pub fn set_status_message(&mut self, kind: StatusKind, text: impl Into<String>) {
        self.view.status_message = Some(StatusMessage {
            text: text.into(),
            kind,
        });
        self.needs_redraw = true;
    }

    /// Clear the status message (any keypress dismisses it)
    pub fn clear_status_message(&mut self) {
        self.view.status_message = None;
        self.needs_redraw = true;
    }

    /// When the current status message auto-dismisses, if ever
    pub fn status_message_deadline(&self) -> Option<Instant> {
        match self.view.status_message.as_ref()?.kind {
            StatusKind::Info { expires_at } => Some(expires_at),
            StatusKind::Error | StatusKind::Progress { .. } => None,
        }
    }

    /// Clear the status message once its deadline has passed
    pub fn expire_status_message(&mut self, now: Instant) {
        if self.status_message_deadline().is_some_and(|d| now >= d) {
            self.clear_status_message();
        }
    }

    /// Clear the progress message owned by `check_id` once its result arrives
    ///
    /// Results of other checks (retry, on-demand) leave it in place.
    pub fn finish_progress(&mut self, check_id: &str) {
        let owned = self.view.status_message.as_ref().is_some_and(
            |m| matches!(&m.kind, StatusKind::Progress { check_id: Some(id) } if id == check_id),
        );
        if owned {
            self.clear_status_message();
        }
    }

    /// Update system stats from background task data
    ///
    /// This is called when the stats background worker sends new data.
    /// The actual sysinfo queries happen in a separate task to avoid
    /// blocking the UI thread.
    pub fn update_stats(&mut self, cpu_usage: f32, mem_used: u64, mem_total: u64) {
        self.sys.mem_used_bytes = mem_used;
        self.sys.mem_total_bytes = mem_total;

        // Add to history (capped) - VecDeque for O(1) pop_front
        self.sys.cpu_history.push_back(cpu_usage);
        if self.sys.cpu_history.len() > MAX_HISTORY_SAMPLES {
            self.sys.cpu_history.pop_front();
        }

        // Also the periodic tick for elapsed timers, so redraw even when hidden
        self.needs_redraw = true;
    }

    /// Latest CPU usage (percent)
    pub fn cpu_usage(&self) -> f32 {
        self.sys.cpu_history.back().copied().unwrap_or(0.0)
    }

    /// A stats sample with memory figures arrived (none before the first
    /// one, or when sysinfo fails)
    pub fn stats_sampled(&self) -> bool {
        !self.sys.cpu_history.is_empty() && self.sys.mem_total_bytes > 0
    }

    /// Latest memory usage (percent)
    pub fn mem_usage(&self) -> f32 {
        match self.sys.mem_total_bytes {
            0 => 0.0,
            total => self.sys.mem_used_bytes as f32 / total as f32 * 100.0,
        }
    }

    /// Used memory in GiB (2^30 bytes)
    pub fn mem_used_gib(&self) -> f64 {
        self.sys.mem_used_bytes as f64 / BYTES_PER_GIB
    }

    /// Total memory in GiB (2^30 bytes)
    pub fn mem_total_gib(&self) -> f64 {
        self.sys.mem_total_bytes as f64 / BYTES_PER_GIB
    }

    /// Keep selection valid: the filtered item list can shrink when a Failed
    /// check changes status while the Failed filter is active. An
    /// out-of-range index made selected_item() return None and blanked the
    /// output panel. Called by every mutator that changes statuses or items.
    fn clamp_selection(&mut self) {
        let max = self.selectable_items().count().saturating_sub(1);
        if self.view.selected_check > max {
            self.view.selected_check = max;
        }
    }

    /// Apply a lifecycle event from the check runner
    pub fn handle_runner_event(&mut self, event: RunnerEvent) {
        // Every event but an invisible output chunk changes what's drawn
        let mut redraw = true;
        match event {
            RunnerEvent::CheckQueued { check_id } => self.on_check_queued(&check_id),
            RunnerEvent::CheckStarted { check_id } => self.on_check_started(&check_id),
            RunnerEvent::CheckOutput {
                check_id,
                stdout,
                stderr,
            } => redraw = self.on_check_output(&check_id, &stdout, &stderr),
            RunnerEvent::CheckFinished { result } => self.insert_result(result),
            RunnerEvent::GroupStarted { group } => {
                self.run.current_group = Some(group);
            }
            RunnerEvent::GroupFinished { .. } => {}
            RunnerEvent::PreCommandStarted { group, name } => {
                self.on_pre_command_started(&group, &name);
            }
            RunnerEvent::PreCommandFinished {
                group,
                name,
                outcome,
                output,
                duration_ms,
            } => {
                self.on_pre_command_finished(&group, &name, outcome, output, duration_ms);
            }
            RunnerEvent::PreCommandSkipped {
                group,
                name,
                reason,
            } => self.on_pre_command_skipped(&group, &name, reason),
            // Footer only; the not-run results follow
            RunnerEvent::RunStopped { group, check_id } => {
                self.show_run_stopped(&group, &check_id);
            }
            RunnerEvent::AllFinished => {
                self.run.all_finished = true;
                self.run.current_group = None;
                self.run.finished_at = Some(Instant::now());
                self.auto_select_first_failed();
            }
        }
        self.needs_redraw |= redraw;
        self.clamp_selection();
    }

    fn on_check_queued(&mut self, check_id: &str) {
        if let Some(result) = self.results.get_mut(check_id) {
            result.status = CheckStatus::Queued;
        }
    }

    fn on_check_started(&mut self, check_id: &str) {
        self.snapshot_run_start(check_id);
        if let Some(result) = self.results.get_mut(check_id) {
            result.status = CheckStatus::Running;
            result.started_at = Some(chrono::Local::now());
            result.running_since = Some(Instant::now());
        }
    }

    /// Any check running with a live timer (drives the redraw tick)
    pub fn has_live_timers(&self) -> bool {
        self.results.values().any(|r| r.live_since().is_some())
    }

    /// Append a streamed chunk to a running check's result, capped at
    /// `max_output_lines` (rolling tail). Late chunks for a check that is no
    /// longer running (finished, or a fix run) are ignored.
    ///
    /// Returns true if the chunk was appended to the selected check, i.e. the
    /// output panel changed and needs a redraw.
    fn on_check_output(&mut self, check_id: &str, stdout: &str, stderr: &str) -> bool {
        let max_lines = self.config.max_output_lines;
        let Some(result) = self
            .results
            .get_mut(check_id)
            .filter(|r| r.status == CheckStatus::Running)
        else {
            return false;
        };
        append_output(&mut result.output, stdout, max_lines);
        append_output(&mut result.error_output, stderr, max_lines);
        let selected = self.selected_check().is_some_and(|c| c.id() == check_id);
        if selected {
            // A rolling-capped append can keep the buffer's length, which the
            // output cache key would miss: drop the cache explicitly
            self.output_cache = None;
        }
        selected
    }

    fn on_pre_command_started(&mut self, group: &str, name: &str) {
        if let Some(idx) = self.pre_command_index(group, name) {
            let row = &mut self.pre_commands[idx];
            row.status = PreCommandStatus::Running;
            // A skip reason or an earlier run's output is stale now
            row.output.clear();
            self.run.current_pre_command = Some(idx);
        }
    }

    /// Index of `group`'s pre-command row `name`
    fn pre_command_index(&self, group: &str, name: &str) -> Option<usize> {
        self.pre_commands
            .iter()
            .position(|p| p.group == group && p.name == name)
    }

    /// A pre-command the runner did not run: an earlier one stopped the
    /// group or the run; `reason` shows as its output
    fn on_pre_command_skipped(&mut self, group: &str, name: &str, reason: String) {
        if let Some(idx) = self.pre_command_index(group, name) {
            let row = &mut self.pre_commands[idx];
            row.status = PreCommandStatus::Skipped;
            row.output = reason;
            row.duration_ms = 0;
        }
    }

    fn on_pre_command_finished(
        &mut self,
        group: &str,
        name: &str,
        outcome: PreCommandOutcome,
        output: String,
        duration_ms: u64,
    ) {
        self.run.current_pre_command = None;
        let Some(idx) = self.pre_command_index(group, name) else {
            return;
        };
        let row = &mut self.pre_commands[idx];
        row.status = match outcome {
            PreCommandOutcome::Passed => PreCommandStatus::Passed,
            PreCommandOutcome::Ignored => PreCommandStatus::Ignored,
            PreCommandOutcome::Failed { .. } => PreCommandStatus::Failed,
        };
        row.output = output;
        row.duration_ms = duration_ms;
    }

    /// Footer for a pre-command failure that stopped a group: the runner's
    /// (`aborts` the run, or skips the group)
    pub fn show_setup_failure(&mut self, group: &str, name: &str, aborts: bool) {
        let outcome = if aborts {
            "run aborted"
        } else {
            "group skipped"
        };
        let text = format!("Pre-command `{name}` ({group}) failed: {outcome}");
        self.set_status_message(StatusKind::Error, text);
    }

    /// Footer for a failed check of `stop_on_failure` `group` that stopped
    /// the full run (the runner's [`RunnerEvent::RunStopped`])
    fn show_run_stopped(&mut self, group: &str, check_id: &str) {
        let text = format!("Check `{check_id}` ({group}) failed: run stopped");
        self.set_status_message(StatusKind::Error, text);
    }

    /// Footer for a single run's check that a failed pre-command of its
    /// group kept from running (`result` is [`CheckResult::not_run`]); none
    /// when no row failed (setup cancelled)
    pub fn show_blocked_single_run(&mut self, result: &CheckResult) {
        let check = self.checks.iter().find(|c| c.id() == result.check_id);
        let Some(group) = check.map(|c| c.group().to_string()) else {
            return;
        };
        let failed = self
            .pre_commands
            .iter()
            .find(|p| p.group == group && p.status == PreCommandStatus::Failed);
        if let Some(row) = failed {
            let text = format!("Pre-command `{}` ({group}) failed: check not run", row.name);
            self.set_status_message(StatusKind::Error, text);
        }
    }

    /// Get the selected check, if a check (not a pre-command) is selected
    pub fn selected_check(&self) -> Option<&CheckToRun> {
        match self.selected_item() {
            Some(SelectableItem::Check(check)) => Some(check),
            _ => None,
        }
    }

    // Navigation - all methods set needs_redraw for immediate visual feedback

    /// Clear fix results and reset command view; shared by all selection
    /// changes (keyboard navigation and mouse click). Also clears any
    /// output search, which is scoped to the previously selected check.
    fn reset_selection_view(&mut self) {
        self.fix.result = None;
        self.fix.all_results.clear();
        self.view.output_scroll = 0;
        self.view.show_full_command = false;
        self.view.search = None;
        self.view.follow_output = true;
        self.view.pending_error_jump = true;
    }

    /// Select the next item (stops at the last one)
    pub fn next_check(&mut self) {
        let max = self.selectable_items().count().saturating_sub(1);
        self.select_item_index((self.view.selected_check + 1).min(max));
    }

    /// Select the previous item (stops at the first one)
    pub fn previous_check(&mut self) {
        self.select_item_index(self.view.selected_check.saturating_sub(1));
    }

    /// Select the first item in the (filtered) list
    pub fn select_first(&mut self) {
        self.select_item_index(0);
    }

    /// Select the last item in the (filtered) list
    pub fn select_last(&mut self) {
        self.select_item_index(self.selectable_items().count().saturating_sub(1));
    }

    /// Indices (in the filtered list) of checks whose result is a failure,
    /// i.e. `CheckStatus::Failed` or `CheckStatus::TimedOut`, allowed
    /// failures included (the failed + warnings counts of
    /// [`Self::count_by_status`]).
    fn failed_indices(&self) -> Vec<usize> {
        self.selectable_items()
            .enumerate()
            .filter_map(|(i, item)| match item {
                SelectableItem::Check(check) => self
                    .results
                    .get(check.id())
                    .filter(|r| r.status.is_failure())
                    .map(|_| i),
                SelectableItem::Group(_) | SelectableItem::PreCommand(_) => None,
            })
            .collect()
    }

    /// Run end: select the first failed pre-command or check (display
    /// order), unfolding its group if folded, unless the user interacted
    /// during the run
    fn auto_select_first_failed(&mut self) {
        if self.run.user_interacted {
            return;
        }
        let Some(key) = self.first_failed_key() else {
            return;
        };
        self.view.collapsed_groups.remove(key.group());
        let idx = self.selectable_items().position(|i| key.matches(&i));
        if let Some(idx) = idx {
            self.select_item_index(idx);
        }
    }

    /// First failed pre-command or check in display order, including rows
    /// hidden by a folded group; an allowed failure only when nothing else
    /// failed
    fn first_failed_key(&self) -> Option<ItemKey> {
        self.first_item_with(Severity::Error)
            .or_else(|| self.first_item_with(Severity::Warning))
    }

    /// First pre-command or check of `severity` in display order
    fn first_item_with(&self, severity: Severity) -> Option<ItemKey> {
        self.groups().into_iter().find_map(|group| {
            self.group_children(group)
                .find(|item| self.item_severity(item) == severity)
                .map(|item| ItemKey::of(&item))
        })
    }

    /// [`Severity`] of a pre-command (failed: error; ignored counts as ok:
    /// no warning) or check row
    fn item_severity(&self, item: &SelectableItem<'_>) -> Severity {
        match item {
            SelectableItem::PreCommand(pc) if pc.status == PreCommandStatus::Failed => {
                Severity::Error
            }
            SelectableItem::Check(check) => self
                .results
                .get(check.id())
                .map_or(Severity::Ok, |r| check.severity(r)),
            _ => Severity::Ok,
        }
    }

    /// Select the next failed/timed-out check, wrapping around. No-op when
    /// no check is currently failed/timed-out.
    pub fn select_next_failed(&mut self) {
        let failed = self.failed_indices();
        let Some(&next) = failed
            .iter()
            .find(|&&i| i > self.view.selected_check)
            .or_else(|| failed.first())
        else {
            return;
        };
        self.select_item_index(next);
    }

    /// Select the previous failed/timed-out check, wrapping around. No-op
    /// when no check is currently failed/timed-out.
    pub fn select_prev_failed(&mut self) {
        let failed = self.failed_indices();
        let Some(&prev) = failed
            .iter()
            .rev()
            .find(|&&i| i < self.view.selected_check)
            .or_else(|| failed.last())
        else {
            return;
        };
        self.select_item_index(prev);
    }

    /// Select item `idx`; every navigation goes through here. Resets the
    /// output view, and folds passed groups the selection just left
    /// (auto-collapse skips the selected group).
    fn select_item_index(&mut self, idx: usize) {
        self.reset_selection_view();
        self.view.selected_check = idx;
        self.needs_redraw = true;
        let selected = self.selected_item().map(|item| ItemKey::of(&item));
        self.auto_collapse_keeping_selection(selected);
    }

    /// Store the checks list's inner (border-excluded) content rect (called
    /// during render), so mouse clicks can be mapped back to a row. Every
    /// row is a [`Self::selectable_items`] entry, so row == item index.
    pub fn set_checks_list_layout(&mut self, content_area: Rect) {
        self.view.checks_list_area = content_area;
    }

    /// Store the output panel's render-time layout in one call so its
    /// derived fields can't drift out of sync with each other: visible line
    /// count and wrapped-text width from the outer (border-inclusive) area,
    /// matching the `PANEL_BORDER_COLS` subtraction used elsewhere, plus the
    /// inner (border-excluded) rect for mouse hit-testing — the same
    /// inner-rect convention as [`Self::set_checks_list_layout`].
    pub fn set_output_layout(&mut self, outer_area: Rect, inner_area: Rect) {
        self.view.output_visible_lines = outer_area.height.saturating_sub(2) as usize;
        self.output_area_width = outer_area.width;
        self.view.output_area = inner_area;
    }

    /// True when `(col, row)` falls inside the rendered output panel
    pub fn is_over_output(&self, col: u16, row: u16) -> bool {
        contains_point(self.view.output_area, col, row)
    }

    /// Select the row (check, pre-command or group header) under a
    /// left-click at `(col, row)`. No-op when the click lands outside the
    /// checks list's content area or below the last row.
    pub fn select_check_at_position(&mut self, col: u16, row: u16) {
        let content_area = self.view.checks_list_area;
        if !contains_point(content_area, col, row) {
            return;
        }
        let idx = (row - content_area.y) as usize + self.view.checks_list_offset;
        if idx < self.selectable_items().count() {
            self.select_item_index(idx);
        }
    }

    /// Scroll the output panel up by `n` rows; turns follow off if the
    /// output is scrollable at all
    pub fn scroll_up(&mut self, n: usize) {
        self.view.output_scroll = self.view.output_scroll.saturating_sub(n);
        self.unfollow_if_scrollable();
        self.needs_redraw = true;
    }

    /// Turn follow off, unless the output fits the panel (a stray scroll
    /// key must not stop following output that is about to grow)
    fn unfollow_if_scrollable(&mut self) {
        if self.compute_max_scroll() > 0 {
            self.view.follow_output = false;
        }
    }

    /// Scroll the output panel down by `n` rows (clamped to the content).
    /// Reaching the bottom turns output follow on.
    pub fn scroll_down(&mut self, n: usize) {
        let max_scroll = self.compute_max_scroll();
        self.view.output_scroll = (self.view.output_scroll + n).min(max_scroll);
        self.view.follow_output = self.view.output_scroll == max_scroll;
        self.needs_redraw = true;
    }

    /// Scroll the output panel to the top (offset 0); turns follow off if
    /// the output is scrollable at all
    pub fn scroll_to_top(&mut self) {
        self.view.output_scroll = 0;
        self.unfollow_if_scrollable();
        self.needs_redraw = true;
    }

    /// Scroll the output panel to the bottom (max scroll, same clamping as
    /// [`Self::scroll_down`]); turns follow on
    pub fn scroll_to_bottom(&mut self) {
        self.view.output_scroll = self.compute_max_scroll();
        self.view.follow_output = true;
        self.needs_redraw = true;
    }

    /// Scroll the output panel so wrapped row `row` is at the top (clamped
    /// to the content) and stop following, e.g. a search match or error line
    pub fn scroll_to_row(&mut self, row: usize) {
        self.view.output_scroll = row.min(self.compute_max_scroll());
        self.view.follow_output = false;
        self.needs_redraw = true;
    }

    /// After a selection change (or the selected check failing), scroll a
    /// failed check to its first error line (follow off). Called each render
    /// once the output cache is built at the current width; consumes the
    /// pending flag. With no error line the view is left as is (a finished
    /// check opens at the top).
    pub(crate) fn apply_pending_error_jump(&mut self) {
        if !std::mem::take(&mut self.view.pending_error_jump) {
            return;
        }
        if let Some(row) = crate::ui::dashboard::first_error_scroll(self) {
            self.scroll_to_row(row);
        }
    }

    /// Pin the output panel to the bottom while following a running check's
    /// streamed output (called each render, after the scroll clamp)
    pub(crate) fn follow_output_tail(&mut self) {
        let running = self
            .selected_check()
            .and_then(|check| self.results.get(check.id()))
            .is_some_and(|r| r.status == CheckStatus::Running);
        if self.view.follow_output && running {
            self.view.output_scroll = self.compute_max_scroll();
        }
    }

    /// Compute maximum scroll offset for whatever the output panel shows.
    /// Capped at `u16::MAX`, the largest offset ratatui can scroll to.
    pub(crate) fn compute_max_scroll(&mut self) -> usize {
        let width = self.output_area_width;
        crate::ui::dashboard::output_line_count(self, width)
            .saturating_sub(self.view.output_visible_lines)
            .min(u16::MAX as usize)
    }

    /// Pull the scroll offset back when the output shrank (retry cleared
    /// it, command collapsed, panel resized), so the panel never goes blank
    pub(crate) fn clamp_output_scroll(&mut self) {
        if self.view.output_scroll > 0 {
            self.view.output_scroll = self.view.output_scroll.min(self.compute_max_scroll());
        }
    }

    /// Set the number of visible lines in output area (called during render)
    pub fn set_output_visible_lines(&mut self, lines: usize) {
        self.view.output_visible_lines = lines;
    }

    /// Toggle between showing all checks and only failed ones
    pub fn toggle_failed_filter(&mut self) {
        self.view.status_filter = match self.view.status_filter {
            StatusFilter::All => StatusFilter::Failed,
            StatusFilter::Failed => StatusFilter::All,
        };
        self.reset_selection_view();
        self.select_initial_item();
        self.needs_redraw = true;
    }

    /// Show all checks (clear the failed filter)
    pub fn show_all(&mut self) {
        self.view.status_filter = StatusFilter::All;
        self.reset_selection_view();
        self.select_initial_item();
        self.needs_redraw = true;
    }

    /// Toggle full vs truncated command (and file list) in the output panel.
    /// No-op on a group header (nothing to expand).
    pub fn toggle_full_command(&mut self) {
        if matches!(self.selected_item(), Some(SelectableItem::Group(_))) {
            return;
        }
        self.view.show_full_command = !self.view.show_full_command;
        self.needs_redraw = true;
    }

    /// Toggle the `?` help overlay. While visible, other keys are swallowed
    /// by the key handler rather than dispatched.
    pub fn toggle_help(&mut self) {
        self.view.help_visible = !self.view.help_visible;
        self.view.help_scroll = 0;
        self.needs_redraw = true;
    }

    /// Scroll the help overlay by `lines` (negative = up); the renderer
    /// clamps the end. `isize::MAX` / `MIN` jump to bottom / top.
    pub fn scroll_help(&mut self, lines: isize) {
        self.view.help_scroll = self.view.help_scroll.saturating_add_signed(lines);
        self.needs_redraw = true;
    }

    /// Whether the CPU/MEM graph panel is shown
    pub fn stats_visible(&self) -> bool {
        self.view.stats_visible
    }

    /// Show / hide the CPU/MEM graph panel (`m` key)
    pub fn toggle_stats(&mut self) {
        self.view.stats_visible = !self.view.stats_visible;
        self.needs_redraw = true;
    }

    /// Zoom / unzoom the output panel (`z` key)
    pub fn toggle_zoom(&mut self) {
        self.view.output_zoomed = !self.view.output_zoomed;
        self.needs_redraw = true;
    }

    /// Leave zoom (`Esc` while zoomed); no-op otherwise
    pub fn leave_zoom(&mut self) {
        if self.view.output_zoomed {
            self.view.output_zoomed = false;
            self.needs_redraw = true;
        }
    }

    /// Close the help overlay (`Esc` while it is shown)
    pub fn close_help(&mut self) {
        self.view.help_visible = false;
        self.needs_redraw = true;
    }

    /// Start an output search (`/` key): future characters build the query
    /// until confirmed (`Enter`) or cancelled (`Esc`)
    pub fn open_search(&mut self) {
        self.view.search = Some(SearchState {
            query: String::new(),
            typing: true,
            matches: Vec::new(),
        });
        self.needs_redraw = true;
    }

    /// Append a typed character to the in-progress search query
    pub fn search_push(&mut self, c: char) {
        if let Some(search) = self.view.search.as_mut().filter(|s| s.typing) {
            search.query.push(c);
            self.needs_redraw = true;
        }
    }

    /// Remove the last character from the in-progress search query
    pub fn search_backspace(&mut self) {
        if let Some(search) = self.view.search.as_mut().filter(|s| s.typing) {
            search.query.pop();
            self.needs_redraw = true;
        }
    }

    /// Cancel search mode and clear any highlight (`Esc`)
    pub fn cancel_search(&mut self) {
        self.view.search = None;
        self.needs_redraw = true;
    }

    /// Count check results per status bucket ([`Severity::Warning`] failures are warnings)
    pub fn count_by_status(&self) -> StatusCounts {
        use CheckStatus as S;
        let mut counts = StatusCounts::default();
        let results = self
            .checks
            .iter()
            .filter_map(|c| self.results.get(c.id()).map(|r| (c, r)));
        for (check, result) in results {
            let bucket = match (check.severity(result), &result.status) {
                (Severity::Error, _) => &mut counts.failed,
                (Severity::Warning, _) => &mut counts.warnings,
                (_, S::Passed) => &mut counts.passed,
                (_, S::Pending | S::Queued | S::Running) => &mut counts.pending,
                (_, S::OnDemand) => &mut counts.on_demand,
                (_, S::Skipped) => &mut counts.skipped,
                (_, S::Cancelled) => &mut counts.cancelled,
                (_, S::Failed | S::TimedOut) => continue,
            };
            *bucket += 1;
        }
        counts
    }

    /// The checks' exit code: [`CHECKS_FAILED`](crate::exit::CHECKS_FAILED)
    /// if any check without `allow_failure` failed (checks a failed group
    /// pre-command blocked included), else
    /// [`SUCCESS`](crate::exit::SUCCESS) (matches simple mode). Pending and
    /// cancelled checks and allowed failures do not fail it. The process
    /// exit code at quit also depends on whether the run settled
    /// (`ui::quit_outcome`).
    pub fn exit_code(&self) -> i32 {
        if self.count_by_status().failed > 0 {
            crate::exit::CHECKS_FAILED
        } else {
            crate::exit::SUCCESS
        }
    }

    /// Groups that have checks, in config (YAML) order
    pub fn groups(&self) -> Vec<&str> {
        // Get groups that have checks, in config order (IndexMap preserves YAML order)
        let active_groups: std::collections::HashSet<&str> =
            self.checks.iter().map(|c| c.group()).collect();

        // Return groups in config order, filtered to only those with checks
        self.config
            .groups()
            .map(|(key, _)| key)
            .filter(|g| active_groups.contains(g))
            .collect()
    }

    /// Checks belonging to `group`, in check order
    pub fn checks_in_group(&self, group: &str) -> Vec<&CheckToRun> {
        self.checks.iter().filter(|c| c.group() == group).collect()
    }

    /// Get the display name for a group (uses custom name if set, otherwise the key)
    pub fn group_display_name<'a>(&'a self, group_key: &'a str) -> &'a str {
        self.config
            .get_group(group_key)
            .map(|g| g.display_name(group_key))
            .unwrap_or(group_key)
    }

    /// Get all selectable items in display order (pre-commands + checks, grouped)
    #[cfg(test)]
    fn get_selectable_items(&self) -> Vec<SelectableItem<'_>> {
        self.selectable_items().collect()
    }

    /// Lazy iterator over selectable items in display order: per group a
    /// header, then its pre-commands and checks unless the group is folded.
    /// A group with no filter-visible children has no header either. The
    /// checks list is built from this, so list rows and selection always
    /// agree (one row per item).
    pub(crate) fn selectable_items(&self) -> impl Iterator<Item = SelectableItem<'_>> {
        self.groups().into_iter().flat_map(move |group| {
            let mut children = self.group_children(group).peekable();
            let header = children
                .peek()
                .is_some()
                .then_some(SelectableItem::Group(group));
            let expanded = !self.is_group_collapsed(group);
            header.into_iter().chain(children.filter(move |_| expanded))
        })
    }

    /// Filter-visible pre-commands and checks of `group`, ignoring folding
    fn group_children<'a>(
        &'a self,
        group: &'a str,
    ) -> impl Iterator<Item = SelectableItem<'a>> + 'a {
        let pre_commands = self
            .pre_commands
            .iter()
            .filter(move |p| p.group == group && self.should_show_pre_command(p))
            .map(SelectableItem::PreCommand);
        let checks = self
            .checks
            .iter()
            .filter(move |c| c.group() == group && self.should_show_check(c))
            .map(SelectableItem::Check);
        pre_commands.chain(checks)
    }

    /// Number of rows a folded `group` hides (shown on its header)
    pub fn group_child_count(&self, group: &str) -> usize {
        self.group_children(group).count()
    }

    /// True when `group` is folded
    pub fn is_group_collapsed(&self, group: &str) -> bool {
        self.view.collapsed_groups.contains(group)
    }

    /// Fold or unfold the selected group (Space/Enter on its header); no-op
    /// on a check or pre-command. A manual toggle opts the group out of
    /// auto-collapse for the rest of the run.
    pub fn toggle_selected_group(&mut self) {
        let Some(SelectableItem::Group(group)) = self.selected_item() else {
            return;
        };
        // The selected header stays put: folding only changes rows below it
        let group = group.to_string();
        if !self.view.collapsed_groups.remove(&group) {
            self.view.collapsed_groups.insert(group.clone());
        }
        self.view.manual_folds.insert(group);
        self.needs_redraw = true;
    }

    /// Auto-collapse passed groups outside the `selected` row's group, then
    /// put the selection back on that row (row indices may have shifted)
    fn auto_collapse_keeping_selection(&mut self, selected: Option<ItemKey>) {
        self.auto_collapse_passed_groups(selected.as_ref().map(ItemKey::group));
        if let Some(key) = selected {
            self.reselect(&key);
        }
    }

    /// Select the row identified by `key`, or its group header when the row
    /// is hidden (a selection change, so the output view resets)
    fn reselect(&mut self, key: &ItemKey) {
        let same_row = self.selectable_items().position(|i| key.matches(&i));
        if let Some(idx) = same_row {
            self.view.selected_check = idx;
            return;
        }
        let header = self
            .selectable_items()
            .position(|i| matches!(i, SelectableItem::Group(g) if g == key.group()));
        if let Some(idx) = header {
            self.reset_selection_view();
            self.view.selected_check = idx;
        }
    }

    /// Fold every group whose checks all finished Passed or Skipped (at
    /// least one Passed; a skipped-only group stays open), unless the user
    /// already folded/unfolded it by hand or the selection is inside it
    /// (never hide the row being watched; the next result or navigation
    /// re-checks it). Only folds: retry-all reopens auto-collapsed groups.
    fn auto_collapse_passed_groups(&mut self, selected_group: Option<&str>) {
        let passed: Vec<String> = self
            .groups()
            .into_iter()
            .filter(|g| {
                selected_group != Some(*g)
                    && !self.view.manual_folds.contains(*g)
                    && !self.is_group_collapsed(g)
                    && self.group_passed(g)
            })
            .map(str::to_string)
            .collect();
        if !passed.is_empty() {
            self.view.collapsed_groups.extend(passed);
            self.needs_redraw = true;
        }
    }

    /// Every check in `group` is Passed or Skipped, at least one Passed, and
    /// no pre-command failed, ignored ones included (a folded group would
    /// hide the failure)
    fn group_passed(&self, group: &str) -> bool {
        let pre_command_failed = self
            .pre_commands
            .iter()
            .any(|p| p.group == group && p.status.is_failure());
        if pre_command_failed {
            return false;
        }
        let checks = self.checks_in_group(group);
        let status = |c: &&CheckToRun| self.results.get(c.id()).map(|r| &r.status);
        checks
            .iter()
            .all(|c| matches!(status(c), Some(CheckStatus::Passed | CheckStatus::Skipped)))
            && checks
                .iter()
                .any(|c| status(c) == Some(&CheckStatus::Passed))
    }

    fn should_show_pre_command(&self, pre_cmd: &PreCommandState) -> bool {
        match self.view.status_filter {
            StatusFilter::All => true,
            StatusFilter::Failed => pre_cmd.status.is_failure(),
        }
    }

    fn should_show_check(&self, check: &CheckToRun) -> bool {
        match self.view.status_filter {
            StatusFilter::All => true,
            StatusFilter::Failed => self
                .results
                .get(check.id())
                .is_some_and(|r| r.status.is_failure()),
        }
    }

    /// Get the currently selected item (pre-command or check)
    pub fn selected_item(&self) -> Option<SelectableItem<'_>> {
        self.selectable_items().nth(self.view.selected_check)
    }

    /// Get the selected pre-command, if one is selected
    pub fn selected_pre_command(&self) -> Option<&PreCommandState> {
        match self.selected_item() {
            Some(SelectableItem::PreCommand(pc)) => Some(pc),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::checks::{CheckFiles, CheckToRun};
    use crate::config::{CheckDefinition, CiConfig};
    use crate::git::ChangedFiles;
    use crate::runner::{CheckResult, CheckStatus};

    pub(crate) fn minimal_config_yaml() -> &'static str {
        r#"
version: 2

docker:
  project_dir: ./infrastructure
  service: php
  shell: bash

git:
  base_branch: development
  fallback_branch: HEAD~1

file_patterns:
  php:
    pattern: '\.php$'

checks:
  fast:
    name: Fast Checks
    parallel: true
    checks:
      php-lint:
        name: PHP syntax check
        command: php-lint {files}
        triggers:
          file_pattern: php

  tests:
    checks:
      phpunit:
        name: PHPUnit Tests
        command: phpunit {files}
        fix_command: phpunit --fix {files}
        triggers:
          file_pattern: php
"#
    }

    fn parse_config() -> CiConfig {
        serde_yaml::from_str(minimal_config_yaml()).expect("Failed to parse config")
    }

    pub(crate) fn make_check(
        id: &str,
        group: &str,
        name: &str,
        has_fix: bool,
        on_demand: bool,
    ) -> CheckToRun {
        CheckToRun {
            id: id.to_string(),
            group: group.to_string(),
            definition: CheckDefinition {
                name: name.to_string(),
                command: format!("{} {{files}}", id),
                service: None,
                fix_command: if has_fix {
                    Some(format!("{} --fix {{files}}", id))
                } else {
                    None
                },
                triggers: None,
                on_demand: false,
                allow_failure: false,
                env: std::collections::HashMap::new(),
                timeout: None,
                error_pattern: None,
            },
            files: if on_demand {
                CheckFiles::OnDemand
            } else {
                CheckFiles::Files(vec!["test.php".to_string()])
            },
            resolved_command: format!("{} test.php", id),
            resolved_fix_command: if has_fix {
                Some(format!("{} --fix test.php", id))
            } else {
                None
            },
            cache_key: None,
            trigger_inputs: Vec::new(),
            selected_from: Default::default(),
        }
    }

    fn make_app() -> App {
        let config = parse_config();
        let changed_files = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: "development".to_string(),
            ..Default::default()
        };
        let checks = vec![
            make_check("php-lint", "fast", "PHP Lint", false, false),
            make_check("phpunit", "tests", "PHPUnit", true, false),
            make_check("behat", "tests", "Behat", false, true),
        ];
        App::new(config, changed_files, checks, "main".to_string())
    }

    /// [`make_app`] with the `--watch` root at `dir`
    fn watch_app(dir: &std::path::Path) -> App {
        let mut app = make_app();
        app.watch_root = Some(dir.to_path_buf());
        app
    }

    fn watch_run(app: &App, id: &str, saved: &[&str]) -> WatchRun {
        let check = app.checks.iter().find(|c| c.id() == id).unwrap().clone();
        WatchRun::new(check, saved.iter().map(|f| f.to_string()).collect())
    }

    /// Own writes: every saved file hashes as at the check's latest run
    /// start (input files snapshotted when the runner starts it); a changed
    /// file, one the snapshot lacks, or no saved file is not
    #[test]
    fn test_own_writes_compare_saved_files_with_run_start_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("test.php"), "a").unwrap();
        let mut app = watch_app(dir.path());
        let started = RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        };
        app.handle_runner_event(started);

        assert!(app.own_writes(&watch_run(&app, "php-lint", &["test.php"])));
        assert!(!app.own_writes(&watch_run(&app, "php-lint", &["other.php"])));
        assert!(!app.own_writes(&watch_run(&app, "php-lint", &[])));
        assert!(!app.own_writes(&watch_run(&app, "phpunit", &["test.php"])));
        std::fs::write(dir.path().join("test.php"), "b").unwrap();
        assert!(!app.own_writes(&watch_run(&app, "php-lint", &["test.php"])));
    }

    /// Saved files of a `--watch` re-run join its start snapshot; without
    /// a `--watch` root nothing is snapshotted
    #[test]
    fn test_snapshot_saved_adds_watch_run_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Gen.php"), "g").unwrap();
        let mut app = watch_app(dir.path());
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        app.mark_running("php-lint");
        let queued = watch_run(&app, "php-lint", &["Gen.php"]);
        assert!(!app.own_writes(&queued));

        app.snapshot_saved("php-lint", &queued.saved);
        assert!(app.own_writes(&queued));

        let mut off = make_app();
        off.mark_running("php-lint");
        assert!(off.run.run_snapshots.is_empty());
    }

    /// A batch for a queued check replaces it, keeping both batches' saved
    /// files
    #[test]
    fn test_queue_watch_unions_saved_files_of_same_check() {
        let mut app = make_app();
        let check = app.checks[0].clone();
        let batch = |saved: &[&str]| WatchBatch {
            checks: vec![SavedCheck {
                check: check.clone(),
                saved: saved.iter().map(|f| f.to_string()).collect(),
            }],
        };

        app.queue_watch(batch(&["b.php", "a.php"]));
        app.queue_watch(batch(&["a.php", "c.php"]));

        let queue = &app.run.watch_queue;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].saved, ["a.php", "b.php", "c.php"]);
    }

    #[test]
    fn test_new_initializes_results() {
        let app = make_app();

        // All checks should have results
        assert_eq!(app.results.len(), 3);

        // Non-on-demand checks should be pending
        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            CheckStatus::Pending
        );
        assert_eq!(
            app.results.get("phpunit").unwrap().status,
            CheckStatus::Pending
        );

        // On-demand checks should be on_demand
        assert_eq!(
            app.results.get("behat").unwrap().status,
            CheckStatus::OnDemand
        );
    }

    #[test]
    fn test_new_initial_state() {
        let app = make_app();

        // Rows: fast header, php-lint, tests header, phpunit, behat;
        // starts on the first check, not the header
        assert_eq!(app.view.selected_check, 1);
        assert_eq!(app.view.output_scroll, 0);
        assert_eq!(app.view.status_filter, StatusFilter::All);
        assert!(!app.run.all_finished);
        assert!(!app.fix.running);
        assert!(app.needs_redraw);
    }

    #[test]
    fn test_navigation_next() {
        let mut app = make_app();

        assert_eq!(app.view.selected_check, 1);
        app.next_check();
        assert_eq!(app.view.selected_check, 2, "lands on the tests header");
        app.next_check();
        app.next_check();
        assert_eq!(app.view.selected_check, 4);

        // Should not go past last item
        app.next_check();
        assert_eq!(app.view.selected_check, 4);
    }

    #[test]
    fn test_navigation_previous() {
        let mut app = make_app();
        app.view.selected_check = 2;

        app.previous_check();
        assert_eq!(app.view.selected_check, 1);
        app.previous_check();
        assert_eq!(app.view.selected_check, 0, "lands on the fast header");

        // Should not go below 0
        app.previous_check();
        assert_eq!(app.view.selected_check, 0);
    }

    #[test]
    fn test_navigation_clears_fix_result() {
        let mut app = make_app();
        app.fix.result = Some(CheckResult::pending("test"));

        app.next_check();

        assert!(app.fix.result.is_none());
    }

    #[test]
    fn test_timed_out_counts_as_failure() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::TimedOut;

        assert_eq!(app.count_by_status().failed, 1);
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);

        app.view.status_filter = StatusFilter::Failed;
        let visible: Vec<_> = app.get_selectable_items();
        assert!(visible
            .iter()
            .any(|i| matches!(i, SelectableItem::Check(c) if c.id() == "phpunit")));

        app.view.status_filter = StatusFilter::All;
        app.view.selected_check = 3; // phpunit
        let caps = app.selected_capabilities();
        assert!(caps.can_retry && caps.can_run_all_files);
    }

    /// [`make_app`] with php-lint and phpunit (has a fix) marked
    /// `allow_failure`
    fn make_allowed_app() -> App {
        let mut app = make_app();
        for check in &mut app.checks {
            check.definition.allow_failure = check.id() != "behat";
        }
        app
    }

    #[test]
    fn test_allowed_failures_count_as_warnings() {
        let mut app = make_allowed_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::TimedOut;

        let counts = app.count_by_status();
        assert_eq!((counts.failed, counts.warnings), (0, 2));
        assert_eq!(counts.completed(), 2);
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
    }

    /// Allowed failures stay failures for the `f` filter, `n` / `N` and
    /// fix eligibility
    #[test]
    fn test_allowed_failures_stay_in_filter_navigation_and_fix() {
        let mut app = make_allowed_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        app.view.selected_check = 1; // php-lint
        app.select_next_failed();
        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
        assert!(app.selected_capabilities().can_fix);

        app.view.status_filter = StatusFilter::Failed;
        let visible: Vec<_> = app.get_selectable_items();
        for id in ["php-lint", "phpunit"] {
            assert!(
                visible
                    .iter()
                    .any(|i| matches!(i, SelectableItem::Check(c) if c.id() == id)),
                "{id}"
            );
        }
    }

    #[test]
    fn test_cancelled_is_not_failure_and_retryable() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Cancelled;

        let counts = app.count_by_status();
        assert_eq!((counts.passed, counts.failed, counts.cancelled), (0, 0, 1));
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);

        let caps = app.selected_capabilities(); // php-lint selected
        assert!(caps.can_retry && caps.can_run_all_files);
        assert!(!caps.can_cancel && !caps.can_fix);
    }

    #[test]
    fn test_only_queued_or_running_check_can_cancel() {
        let mut app = make_app();
        assert!(!app.selected_capabilities().can_cancel, "pending");
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Queued;
        assert!(app.selected_capabilities().can_cancel, "queued");
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Running;
        assert!(app.selected_capabilities().can_cancel, "running");
    }

    #[test]
    fn test_queued_is_neither_finished_nor_failure() {
        assert!(!CheckStatus::Queued.is_finished());
        assert!(!CheckStatus::Queued.is_failure());
        let mut app = make_app();
        let pending = app.count_by_status().pending;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Queued;
        let caps = app.selected_capabilities();
        assert!(!caps.can_retry && !caps.can_fix && !caps.can_run_all_files);
        assert_eq!(app.count_by_status().pending, pending, "counted as pending");
        assert_eq!(app.count_by_status().failed, 0);
    }

    #[test]
    fn test_toggle_failed_filter() {
        let mut app = make_app();

        assert_eq!(app.view.status_filter, StatusFilter::All);
        app.toggle_failed_filter();
        assert_eq!(app.view.status_filter, StatusFilter::Failed);
        app.toggle_failed_filter();
        assert_eq!(app.view.status_filter, StatusFilter::All);
    }

    #[test]
    fn test_show_all_resets_filter() {
        let mut app = make_app();
        app.view.status_filter = StatusFilter::Failed;
        app.view.selected_check = 5;

        app.show_all();

        assert_eq!(app.view.status_filter, StatusFilter::All);
        assert_eq!(app.view.selected_check, 1, "first check, not the header");
    }

    #[test]
    fn test_count_by_status() {
        let mut app = make_app();

        // Initial state: 2 pending, 1 on-demand
        let counts = app.count_by_status();
        assert_eq!(
            counts,
            StatusCounts {
                passed: 0,
                failed: 0,
                warnings: 0,
                pending: 2,
                on_demand: 1,
                skipped: 0,
                cancelled: 0
            }
        );

        // Mark one as passed
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;

        let counts = app.count_by_status();
        assert_eq!(
            counts,
            StatusCounts {
                passed: 1,
                failed: 0,
                warnings: 0,
                pending: 1,
                on_demand: 1,
                skipped: 0,
                cancelled: 0
            }
        );

        // Mark one as failed
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        let counts = app.count_by_status();
        assert_eq!(
            counts,
            StatusCounts {
                passed: 1,
                failed: 1,
                warnings: 0,
                pending: 0,
                on_demand: 1,
                skipped: 0,
                cancelled: 0
            }
        );
    }

    #[test]
    fn test_count_by_status_counts_skipped() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Skipped;
        let counts = app.count_by_status();
        assert_eq!(
            (counts.skipped, counts.pending, counts.on_demand),
            (1, 1, 1)
        );
    }

    #[test]
    fn test_exit_code_zero_when_all_passed() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Passed;

        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
    }

    #[test]
    fn test_exit_code_one_when_any_failed() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
    }

    #[test]
    fn test_can_fix_selected_requires_failed_and_fix_command() {
        let mut app = make_app();

        // Check phpunit which has fix command
        app.view.selected_check = 3; // phpunit

        // Not failed yet - can't fix
        assert!(!app.selected_capabilities().can_fix);

        // Mark as failed
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        // Now can fix
        assert!(app.selected_capabilities().can_fix);
    }

    #[test]
    fn test_can_fix_selected_no_fix_command() {
        let mut app = make_app();

        // Select php-lint which has no fix command
        app.view.selected_check = 1; // php-lint
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;

        // Can't fix because no fix command
        assert!(!app.selected_capabilities().can_fix);
    }

    #[test]
    fn test_can_fix_selected_disabled_during_fix() {
        let mut app = make_app();
        app.view.selected_check = 3; // phpunit
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        app.fix.running = true;

        assert!(!app.selected_capabilities().can_fix);
    }

    #[test]
    fn test_can_trigger_selected() {
        let mut app = make_app();

        // Select behat which is on-demand
        app.view.selected_check = 4;

        assert!(app.selected_capabilities().can_trigger);

        // Select php-lint which is pending
        app.view.selected_check = 1;
        assert!(!app.selected_capabilities().can_trigger);
    }

    #[test]
    fn test_can_retry_selected() {
        let mut app = make_app();
        app.view.selected_check = 1; // php-lint

        // Can't retry pending
        assert!(!app.selected_capabilities().can_retry);

        // Can retry passed
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        assert!(app.selected_capabilities().can_retry);

        // Can retry failed
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        assert!(app.selected_capabilities().can_retry);
    }

    #[test]
    fn test_start_and_finish_fix() {
        let mut app = make_app();

        app.start_fix();
        assert!(app.fix.running);
        assert!(app.fix.result.is_none());

        let result = CheckResult {
            status: CheckStatus::Passed,
            output: "Fixed!".to_string(),
            duration_ms: 100,
            ..CheckResult::pending("phpunit")
        };

        app.finish_fix(result);
        assert!(!app.fix.running);
        assert!(app.fix.result.is_some());
    }

    #[test]
    fn test_get_fixable_checks() {
        let mut app = make_app();

        // No failed checks - empty
        assert!(app.get_fixable_checks().is_empty());

        // phpunit failed with fix command
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        let fixable = app.get_fixable_checks();
        assert_eq!(fixable.len(), 1);
        assert_eq!(fixable[0].id(), "phpunit");

        // php-lint failed but no fix command
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;

        let fixable = app.get_fixable_checks();
        assert_eq!(fixable.len(), 1); // Still just phpunit
    }

    #[test]
    fn test_update_stats() {
        let mut app = make_app();
        app.needs_redraw = false;

        app.update_stats(50.0, 8_000_000_000, 16_000_000_000);

        // #141: the stats tick redraws live elapsed timers
        assert!(app.needs_redraw);
        assert_eq!(app.cpu_usage(), 50.0);
        assert_eq!(app.mem_usage(), 50.0); // 8/16 = 50%
        assert_eq!(app.sys.mem_used_bytes, 8_000_000_000);
        assert_eq!(app.sys.mem_total_bytes, 16_000_000_000);
    }

    #[test]
    fn test_update_stats_history_limit() {
        let mut app = make_app();

        // Add more samples than MAX_HISTORY_SAMPLES
        let total = MAX_HISTORY_SAMPLES + 10;
        for i in 0..total {
            app.update_stats(i as f32, 1000, 2000);
        }

        // Should be capped at MAX_HISTORY_SAMPLES, oldest dropped
        assert_eq!(app.sys.cpu_history.len(), MAX_HISTORY_SAMPLES);
        assert_eq!(app.sys.cpu_history.front().copied(), Some(10.0));
        assert_eq!(app.cpu_usage(), (total - 1) as f32);
        assert_eq!(app.mem_usage(), 50.0);
    }

    #[test]
    fn test_handle_runner_event_check_started() {
        let mut app = make_app();

        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });

        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            CheckStatus::Running
        );
    }

    #[test]
    fn test_handle_runner_event_check_queued() {
        let mut app = make_app();

        app.handle_runner_event(RunnerEvent::CheckQueued {
            check_id: "php-lint".to_string(),
        });

        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            CheckStatus::Queued
        );
    }

    #[test]
    fn test_handle_runner_event_check_finished() {
        let mut app = make_app();

        let result = CheckResult {
            status: CheckStatus::Passed,
            output: "OK".to_string(),
            duration_ms: 500,
            ..CheckResult::pending("php-lint")
        };

        app.handle_runner_event(RunnerEvent::CheckFinished { result });

        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            CheckStatus::Passed
        );
        assert_eq!(app.results.get("php-lint").unwrap().duration_ms, 500);
    }

    #[test]
    fn test_handle_runner_event_all_finished() {
        let mut app = make_app();
        assert!(!app.run.all_finished);

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert!(app.run.all_finished);
        assert!(app.run.finished_at.is_some());
    }

    /// Feed a finished result for `id` with `status` and stdout `output`
    fn finish(app: &mut App, id: &str, status: CheckStatus, output: &str) {
        let mut result = CheckResult::pending(id);
        result.status = status;
        result.output = output.to_string();
        app.handle_runner_event(RunnerEvent::CheckFinished { result });
    }

    /// 30 ok lines, `error: boom` at output line 30, then 60 more lines
    /// (enough that the error line is reachable as a scroll offset)
    fn error_output() -> String {
        format!("{}error: boom\n{}", "ok\n".repeat(30), "tail\n".repeat(60))
    }

    /// Text line of `error: boom`: 6 header lines (command, blank, status,
    /// blank, `Files: test.php`, blank) + its output line
    const ERROR_LINE: usize = 6 + 30;

    /// Draw one full frame (sets panel layout, applies a pending error jump)
    fn render(app: &mut App) {
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| crate::ui::dashboard::render(app, f))
            .expect("draw");
    }

    /// php-lint passed, phpunit failed with `output`, run not finished,
    /// one frame drawn
    fn make_failed_app(output: &str) -> App {
        let mut app = make_app();
        finish(&mut app, "php-lint", CheckStatus::Passed, "ok\n");
        finish(&mut app, "phpunit", CheckStatus::Failed, output);
        render(&mut app);
        app
    }

    #[test]
    fn test_all_finished_jumps_to_allowed_failure_error() {
        let mut app = make_app();
        app.checks[1].definition.allow_failure = true; // phpunit
        finish(&mut app, "php-lint", CheckStatus::Passed, "ok\n");
        finish(&mut app, "phpunit", CheckStatus::Failed, &error_output());
        render(&mut app);

        app.handle_runner_event(RunnerEvent::AllFinished);
        render(&mut app);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
        assert_eq!(app.view.output_scroll, ERROR_LINE, "scrolled to error");
    }

    #[test]
    fn test_all_finished_selects_real_failure_before_allowed_one() {
        let mut app = make_app();
        app.checks[0].definition.allow_failure = true; // php-lint, group fast
        finish(&mut app, "php-lint", CheckStatus::Failed, &error_output());
        finish(&mut app, "phpunit", CheckStatus::Failed, &error_output());
        render(&mut app);

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
    }

    #[test]
    fn test_all_finished_auto_selects_first_failed_check() {
        let mut app = make_failed_app(&error_output());
        assert_eq!(app.selected_check().unwrap().id(), "php-lint");

        app.handle_runner_event(RunnerEvent::AllFinished);
        render(&mut app);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
        assert_eq!(app.view.output_scroll, ERROR_LINE, "scrolled to error");
        assert!(!app.view.follow_output);
    }

    #[test]
    fn test_all_finished_picks_first_failed_in_display_order() {
        let mut app = make_app();
        finish(&mut app, "php-lint", CheckStatus::Failed, "");
        finish(&mut app, "phpunit", CheckStatus::Failed, "");
        app.view.selected_check = 3; // phpunit, set without navigation

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
    }

    #[test]
    fn test_all_finished_skips_auto_select_after_user_input() {
        let mut app = make_failed_app(&error_output());
        app.run.user_interacted = true; // set by the key/mouse handlers

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
    }

    #[test]
    fn test_all_finished_without_failures_keeps_selection() {
        let mut app = make_app();
        finish(&mut app, "php-lint", CheckStatus::Passed, "");
        finish(&mut app, "phpunit", CheckStatus::Passed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
    }

    #[test]
    fn test_retry_all_rearms_auto_select() {
        let mut app = make_failed_app(&error_output());
        app.run.user_interacted = true;
        let checks = app.checks.clone();
        app.reset_for_retry(app.changed_files.clone(), checks);
        finish(&mut app, "phpunit", CheckStatus::Failed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
    }

    /// [`make_app`] plus a `tests` pre-command whose failure was ignored
    /// (`on_failure: continue`)
    fn app_with_ignored_setup() -> App {
        let mut app = make_app();
        app.pre_commands.push(PreCommandState {
            group: "tests".to_string(),
            name: "seed".to_string(),
            status: PreCommandStatus::Ignored,
            output: String::new(),
            duration_ms: 0,
        });
        app
    }

    /// #152: an ignored pre-command is no warning: the run-end jump goes
    /// to a later allowed failure
    #[test]
    fn test_all_finished_skips_ignored_pre_command_for_allowed_failure() {
        let mut app = app_with_ignored_setup();
        app.checks[1].definition.allow_failure = true;
        finish(&mut app, "php-lint", CheckStatus::Passed, "");
        finish(&mut app, "phpunit", CheckStatus::Failed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
    }

    /// #152: all passed and an ignored pre-command: selection stays put
    #[test]
    fn test_all_finished_ignored_pre_command_alone_keeps_selection() {
        let mut app = app_with_ignored_setup();
        let before = app.view.selected_check;
        finish(&mut app, "php-lint", CheckStatus::Passed, "");
        finish(&mut app, "phpunit", CheckStatus::Passed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.view.selected_check, before);
        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
    }

    #[test]
    fn test_all_finished_selects_failed_pre_command_first() {
        let mut app = make_app();
        app.pre_commands.push(PreCommandState {
            group: "tests".to_string(),
            name: "init-db".to_string(),
            status: PreCommandStatus::Failed,
            output: String::new(),
            duration_ms: 0,
        });
        finish(&mut app, "phpunit", CheckStatus::Failed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert_eq!(app.selected_pre_command().unwrap().name, "init-db");
    }

    #[test]
    fn test_all_finished_unfolds_group_holding_first_failure() {
        let mut app = make_app();
        app.view.collapsed_groups.insert("tests".to_string());
        app.view.manual_folds.insert("tests".to_string());
        finish(&mut app, "phpunit", CheckStatus::Failed, "");

        app.handle_runner_event(RunnerEvent::AllFinished);

        assert!(!app.is_group_collapsed("tests"));
        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
    }

    /// The selected check failing (runner result or `r` retry result) opens
    /// it at its first error, even when it was selected while still running
    #[rstest::rstest]
    #[case::runner(|app: &mut App, result: CheckResult| {
        app.handle_runner_event(RunnerEvent::CheckFinished { result })
    })]
    #[case::retry(|app: &mut App, result: CheckResult| app.set_retry_result(result))]
    fn test_selected_check_failing_jumps_to_first_error(
        #[case] deliver: fn(&mut App, CheckResult),
    ) {
        let mut app = make_app();
        app.next_check();
        app.next_check(); // phpunit, still pending
        app.reset_check_for_retry("phpunit"); // running
        render(&mut app);
        assert_eq!(app.view.output_scroll, 0);

        let mut result = CheckResult::pending("phpunit");
        result.status = CheckStatus::Failed;
        result.output = error_output();
        deliver(&mut app, result);
        render(&mut app);

        assert_eq!(app.view.output_scroll, ERROR_LINE);
        assert!(!app.view.follow_output);
    }

    #[test]
    fn test_other_check_failing_does_not_move_view() {
        let mut app = make_failed_app(&error_output()); // php-lint selected
        app.view.pending_error_jump = false;

        finish(&mut app, "behat", CheckStatus::Failed, &error_output());

        assert!(!app.view.pending_error_jump);
    }

    /// Every way of landing on the failed check opens it at its first error
    #[rstest::rstest]
    #[case::jk(|app: &mut App| { app.next_check(); app.next_check(); })]
    #[case::next_failed(|app: &mut App| app.select_next_failed())]
    #[case::click(|app: &mut App| {
        let area = app.view.checks_list_area;
        app.select_check_at_position(area.x, area.y + 3); // row 3: phpunit
    })]
    #[case::failed_filter(|app: &mut App| app.toggle_failed_filter())]
    fn test_selecting_failed_check_scrolls_to_first_error(#[case] select: fn(&mut App)) {
        let mut app = make_failed_app(&error_output());

        select(&mut app);
        render(&mut app);

        assert_eq!(app.selected_check().unwrap().id(), "phpunit");
        assert_eq!(app.view.output_scroll, ERROR_LINE);
        assert!(!app.view.follow_output, "follow off at the error");
    }

    #[test]
    fn test_failed_check_without_error_line_keeps_follow() {
        let mut app = make_failed_app(&"ok\n".repeat(50));

        app.select_next_failed();
        render(&mut app);

        assert_eq!(app.view.output_scroll, 0);
        assert!(app.view.follow_output);
    }

    #[test]
    fn test_passed_check_with_error_text_does_not_jump() {
        let mut app = make_app();
        finish(&mut app, "phpunit", CheckStatus::Passed, &error_output());

        app.next_check();
        app.next_check();
        render(&mut app);

        assert_eq!(app.view.output_scroll, 0);
        assert!(app.view.follow_output);
    }

    #[test]
    fn test_groups_returns_config_order() {
        let app = make_app();
        let groups = app.groups();

        // Should be in config order: fast, tests
        assert_eq!(groups, vec!["fast", "tests"]);
    }

    #[test]
    fn test_checks_in_group() {
        let app = make_app();

        let fast_checks = app.checks_in_group("fast");
        assert_eq!(fast_checks.len(), 1);
        assert_eq!(fast_checks[0].id(), "php-lint");

        let test_checks = app.checks_in_group("tests");
        assert_eq!(test_checks.len(), 2);
    }

    #[test]
    fn test_mark_running() {
        let mut app = make_app();

        // behat is on-demand
        assert_eq!(
            app.results.get("behat").unwrap().status,
            CheckStatus::OnDemand
        );

        app.mark_running("behat");

        assert_eq!(
            app.results.get("behat").unwrap().status,
            CheckStatus::Running
        );
    }

    #[test]
    fn test_reset_check_for_retry() {
        let mut app = make_app();

        // Mark as passed with output
        {
            let result = app.results.get_mut("php-lint").unwrap();
            result.status = CheckStatus::Passed;
            result.output = "Previous output".to_string();
            result.duration_ms = 500;
        }

        app.reset_check_for_retry("php-lint");

        let result = app.results.get("php-lint").unwrap();
        assert_eq!(result.status, CheckStatus::Running);
        assert!(result.output.is_empty());
        assert_eq!(result.duration_ms, 0);
    }

    #[test]
    fn test_cached_checks_count_as_passed() {
        let mut app = make_app();
        app.mark_cached(["php-lint", "phpunit"]);

        let result = &app.results["php-lint"];
        assert!(result.cached);
        assert_eq!(result.status, CheckStatus::Passed);
        assert_eq!(app.count_by_status().passed, 2);
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
    }

    #[test]
    fn test_rerun_of_cached_check_clears_cached() {
        let mut app = make_app();
        app.mark_cached(["php-lint"]);

        app.reset_check_for_retry("php-lint");

        let result = &app.results["php-lint"];
        assert_eq!(result.status, CheckStatus::Running);
        assert!(!result.cached && result.output.is_empty());
    }

    #[test]
    fn test_toggle_full_command() {
        let mut app = make_app();

        assert!(!app.view.show_full_command);
        app.toggle_full_command();
        assert!(app.view.show_full_command);
        app.toggle_full_command();
        assert!(!app.view.show_full_command);
    }

    #[test]
    fn test_scroll_down_and_up() {
        let mut app = make_app();

        // Add some output so we can scroll
        app.results.get_mut("php-lint").unwrap().output =
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10".to_string();

        // Set visible lines smaller than output to allow scrolling (10 lines, 5 visible)
        app.set_output_visible_lines(5);

        assert_eq!(app.view.output_scroll, 0);

        app.scroll_down(3);
        assert_eq!(app.view.output_scroll, 3);

        app.scroll_up(2);
        assert_eq!(app.view.output_scroll, 1);

        // Can't scroll below 0
        app.scroll_up(10);
        assert_eq!(app.view.output_scroll, 0);
    }

    /// `set_checks_list_layout` takes the list's inner content rect (borders
    /// already excluded), so tests click directly against content rows.
    /// `make_app()` rows: fast header, php-lint, tests header, phpunit, behat.
    fn content_area() -> Rect {
        Rect::new(0, 0, 40, 8)
    }

    #[test]
    fn test_click_selects_check_in_list() {
        let mut app = make_app();
        app.set_checks_list_layout(content_area());

        // Content row 3 (after the "tests" header) is phpunit
        app.select_check_at_position(5, 3);

        assert_eq!(app.view.selected_check, 3);
        assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
        assert!(app.needs_redraw);
    }

    #[test]
    fn test_click_on_group_header_row_selects_header() {
        let mut app = make_app();
        app.set_checks_list_layout(content_area());

        // Content row 0 is the "fast" group header
        app.select_check_at_position(5, 0);

        assert_eq!(app.view.selected_check, 0);
        assert!(matches!(
            app.selected_item(),
            Some(SelectableItem::Group("fast"))
        ));
    }

    #[test]
    fn test_click_below_last_row_is_noop() {
        let mut app = make_app();
        app.set_checks_list_layout(content_area());

        // Row 6 is inside the area but past the 5 list rows
        app.select_check_at_position(5, 6);

        assert_eq!(app.view.selected_check, 1, "selection unchanged");
    }

    #[test]
    fn test_click_outside_checks_list_is_noop() {
        let mut app = make_app();
        app.set_checks_list_layout(content_area());

        // Well outside the list area
        app.select_check_at_position(100, 100);

        assert_eq!(
            app.view.selected_check, 1,
            "click outside list must not change selection"
        );
    }

    #[test]
    fn test_click_respects_list_scroll_offset() {
        let mut app = make_app();
        app.set_checks_list_layout(content_area());
        app.view.checks_list_offset = 2; // scrolled past the first header + php-lint

        // Content row 1 now shows row 2 + 1 = phpunit
        app.select_check_at_position(5, 1);
        assert_eq!(app.view.selected_check, 3);
        assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
    }

    #[test]
    fn test_is_over_output() {
        let mut app = make_app();
        app.view.output_area = Rect::new(10, 0, 30, 10);

        assert!(app.is_over_output(15, 5));
        assert!(!app.is_over_output(0, 0));
        assert!(!app.is_over_output(50, 5));
    }

    #[test]
    fn test_scroll_max_includes_rendered_header_lines() {
        let mut app = make_app();
        {
            let r = app.results.get_mut("php-lint").unwrap();
            r.status = CheckStatus::Passed;
            r.output = (1..=20)
                .map(|i| format!("line {}", i))
                .collect::<Vec<_>>()
                .join("\n");
        }
        app.set_output_visible_lines(5);
        app.output_area_width = 80;

        app.scroll_down(1000);

        // Rendered text prepends 6 lines before the 20 output lines:
        // "$ php-lint test.php", blank, "PASSED", blank, "Files: test.php", blank.
        // max scroll = 26 total - 5 visible = 21. The old clamp
        // (stdout-only count) allowed only 20 - 5 = 15.
        assert_eq!(app.view.output_scroll, 21);
    }

    #[test]
    fn test_failed_filter_excludes_passed_pre_commands() {
        let mut app = make_app();

        // Add a pre-command that passed
        app.pre_commands.push(PreCommandState {
            group: "fast".to_string(),
            name: "init-db".to_string(),
            status: PreCommandStatus::Passed,
            output: String::new(),
            duration_ms: 100,
        });

        // Add a pre-command that failed
        app.pre_commands.push(PreCommandState {
            group: "fast".to_string(),
            name: "setup-env".to_string(),
            status: PreCommandStatus::Failed,
            output: "Error".to_string(),
            duration_ms: 50,
        });

        // Mark a check as failed so we have something to filter
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;

        // With All filter, both pre-commands should be visible
        app.view.status_filter = StatusFilter::All;
        let items = app.get_selectable_items();
        let pre_cmd_count = items
            .iter()
            .filter(|i| matches!(i, SelectableItem::PreCommand(_)))
            .count();
        assert_eq!(pre_cmd_count, 2, "All filter should show all pre-commands");

        // With Failed filter, only the failed pre-command should be visible
        app.view.status_filter = StatusFilter::Failed;
        let items = app.get_selectable_items();
        let pre_cmds: Vec<_> = items
            .iter()
            .filter_map(|i| {
                if let SelectableItem::PreCommand(pc) = i {
                    Some(pc)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            pre_cmds.len(),
            1,
            "Failed filter should only show failed pre-commands"
        );
        assert_eq!(
            pre_cmds[0].name, "setup-env",
            "Should only show the failed pre-command"
        );
    }

    #[test]
    fn test_selection_clamped_when_filtered_list_shrinks() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;
        app.view.status_filter = StatusFilter::Failed;
        app.view.selected_check = 3; // phpunit, last row of the filtered list

        // phpunit passes on retry - the filtered list shrinks to 1 item
        let result = CheckResult {
            status: CheckStatus::Passed,
            duration_ms: 10,
            ..CheckResult::pending("phpunit")
        };
        app.handle_runner_event(RunnerEvent::CheckFinished { result });

        assert_eq!(
            app.view.selected_check, 1,
            "selection must be clamped to list length"
        );
        assert!(
            app.selected_item().is_some(),
            "output panel must not go blank after list shrinks"
        );
    }

    #[test]
    fn test_selection_clamped_when_set_retry_result_shrinks_filtered_list() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;
        app.view.status_filter = StatusFilter::Failed;
        app.view.selected_check = 3; // phpunit, last row of the filtered list

        // phpunit passes via set_retry_result - the filtered list shrinks to 1 item
        let result = CheckResult {
            status: CheckStatus::Passed,
            duration_ms: 10,
            ..CheckResult::pending("phpunit")
        };
        app.set_retry_result(result);

        assert_eq!(
            app.view.selected_check, 1,
            "selection must be clamped to list length"
        );
        assert!(
            app.selected_item().is_some(),
            "output panel must not go blank after list shrinks"
        );
    }

    #[test]
    fn test_skipped_no_files_initializes_as_skipped() {
        let config = parse_config();
        let changed_files = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: "development".to_string(),
            ..Default::default()
        };

        // SkippedNoMatch + `{files}` command => skipped_no_files
        let mut check = make_check("php-lint", "fast", "PHP Lint", false, true);
        check.files = CheckFiles::SkippedNoMatch;

        let checks = vec![check];

        let app = App::new(config, changed_files, checks, "main".to_string());

        // Check should be initialized as Skipped status
        let result = app.results.get("php-lint").unwrap();
        assert_eq!(result.status, CheckStatus::Skipped);
        assert_eq!(result.output, "No changes detected");
    }

    #[test]
    fn test_reset_for_retry_keeps_status_filter() {
        let mut app = make_app();
        app.view.status_filter = StatusFilter::Failed;
        let checks = app.checks.clone();
        let changed_files = app.changed_files.clone();

        app.reset_for_retry(changed_files, checks);

        assert_eq!(app.view.status_filter, StatusFilter::Failed);
        assert_eq!(app.view.selected_check, 0);
    }

    /// #291 / #282: `R` keeps the CPU/MEM graph panel as the user left it
    #[rstest::rstest]
    #[case::open(true)]
    #[case::closed(false)]
    fn test_reset_for_retry_keeps_stats_panel(#[case] visible: bool) {
        let mut app = make_app();
        app.view.stats_visible = visible;
        let (changed_files, checks) = (app.changed_files.clone(), app.checks.clone());

        app.reset_for_retry(changed_files, checks);

        assert_eq!(app.stats_visible(), visible);
    }

    /// #291: the graph panel is opt-in
    #[test]
    fn test_stats_panel_closed_by_default() {
        assert!(!ViewState::default().stats_visible);
        assert!(!make_app().stats_visible());
    }

    #[test]
    fn test_show_warnings_joins_into_error_status() {
        let mut app = make_app();
        app.show_warnings(&["w1".to_string(), "w2".to_string()]);

        let msg = app.view.status_message.as_ref().expect("warning shown");
        assert_eq!(msg.text, "w1; w2");
        assert_eq!(msg.kind, StatusKind::Error);
    }

    #[test]
    fn test_show_warnings_empty_sets_no_status() {
        let mut app = make_app();
        app.show_warnings(&[]);
        assert!(app.view.status_message.is_none());
    }

    #[test]
    fn test_can_fix_selected_disabled_during_fix_all() {
        let mut app = make_app();
        app.view.selected_check = 3; // phpunit
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        app.start_fix_all(1);

        assert!(!app.selected_capabilities().can_fix);
    }

    #[test]
    fn test_can_retry_all_disabled_during_fixes() {
        let mut app = make_app();
        assert!(app.can_retry_all());
        app.start_fix();
        assert!(!app.can_retry_all());
        app.fix.running = false;
        app.start_fix_all(1);
        assert!(!app.can_retry_all());
    }

    #[test]
    fn test_can_retry_all_disabled_during_refresh() {
        let mut app = make_app();
        app.start_refresh();
        assert!(!app.can_retry_all());
        app.reset_for_retry(app.changed_files.clone(), app.checks.clone());
        assert!(app.can_retry_all(), "reset clears pending refresh");
    }

    #[test]
    fn test_fix_jobs_carry_check() {
        let mut app = make_app();
        app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;

        let jobs = app.get_all_fix_commands();

        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].check.id(), "phpunit");
        assert_eq!(jobs[0].command, "phpunit --fix test.php");
    }

    #[test]
    fn test_scroll_down_covers_fix_all_results() {
        let mut app = make_app();
        app.set_output_visible_lines(5);
        for i in 0..20 {
            app.fix
                .all_results
                .push(CheckResult::pending(&format!("c{}", i)));
        }

        app.scroll_down(1000);

        // Header line + blank + 20 result lines = 22; 22 - 5 visible = 17
        assert_eq!(app.view.output_scroll, 17);
    }

    #[test]
    fn test_start_fix_clears_fix_all_results() {
        let mut app = make_app();
        app.fix.all_results.push(CheckResult::pending("phpunit"));

        app.start_fix();

        assert!(
            app.fix.all_results.is_empty(),
            "single fix must not be hidden behind old fix-all results"
        );
    }

    #[test]
    fn test_clamp_output_scroll_after_output_shrinks() {
        let mut app = make_app();
        app.set_output_visible_lines(10);
        app.results.get_mut("php-lint").unwrap().output = "line\n".repeat(50);
        app.scroll_down(1000);
        assert!(app.view.output_scroll > 0);

        // Retry clears the output; the header alone fits in 10 rows
        app.reset_check_for_retry("php-lint");
        app.clamp_output_scroll();

        assert_eq!(app.view.output_scroll, 0);
    }

    #[test]
    fn test_scroll_max_counts_wrapped_rows() {
        let mut app = make_app();
        app.set_output_visible_lines(5);
        app.output_area_width = 42; // 40 inner columns
        {
            let r = app.results.get_mut("php-lint").unwrap();
            r.status = CheckStatus::Passed;
            r.output = "x".repeat(200);
        }

        app.scroll_down(1000);

        // 6 header rows + 200 chars wrapped at 40 cols (5 rows) = 11 rows;
        // 11 - 5 visible = 6. Counting text lines gave 7 - 5 = 2.
        assert_eq!(app.view.output_scroll, 6);
    }

    /// #126: the cached line count must reflect appended (streamed) output
    /// on the very next call, not a stale count from before the append.
    #[test]
    fn test_output_line_count_reflects_streamed_append() {
        let mut app = make_app();
        {
            let r = app.results.get_mut("php-lint").unwrap();
            r.status = CheckStatus::Running;
            r.output = "line1\n".to_string();
        }
        let before = crate::ui::dashboard::output_line_count(&mut app, 80);

        app.results
            .get_mut("php-lint")
            .unwrap()
            .output
            .push_str("line2\nline3\n");
        let after = crate::ui::dashboard::output_line_count(&mut app, 80);

        assert!(
            after > before,
            "line count must grow after streamed append, not reuse a stale cached value \
             (before={before}, after={after})"
        );
    }

    /// #126: a panel resize (width change) must invalidate the cache and
    /// rewrap at the new width, not reuse the old width's line count.
    #[test]
    fn test_output_line_count_recomputes_on_width_change() {
        let mut app = make_app();
        {
            let r = app.results.get_mut("php-lint").unwrap();
            r.status = CheckStatus::Passed;
            r.output = "x".repeat(200);
        }

        let wide = crate::ui::dashboard::output_line_count(&mut app, 100);
        let narrow = crate::ui::dashboard::output_line_count(&mut app, 40);

        assert!(
            narrow > wide,
            "narrower width must rewrap into more lines, not reuse the wide-width cached count \
             (wide={wide}, narrow={narrow})"
        );
    }

    pub(crate) fn output_event(check_id: &str, stdout: &str, stderr: &str) -> RunnerEvent {
        RunnerEvent::CheckOutput {
            check_id: check_id.to_string(),
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn test_check_output_appends_to_running_result() {
        let mut app = make_app();
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });

        app.handle_runner_event(output_event("php-lint", "a\n", ""));
        app.handle_runner_event(output_event("php-lint", "b\n", "warn\n"));

        let result = &app.results["php-lint"];
        assert_eq!(result.output, "a\nb\n");
        assert_eq!(result.error_output, "warn\n");
    }

    #[test]
    fn test_check_output_ignored_for_non_running_check() {
        let mut app = make_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.results.get_mut("php-lint").unwrap().output = "final".to_string();

        app.handle_runner_event(output_event("php-lint", "late\n", "late\n"));
        app.handle_runner_event(output_event("unknown", "x\n", ""));

        let result = &app.results["php-lint"];
        assert_eq!(result.output, "final");
        assert_eq!(result.error_output, "");
    }

    #[test]
    fn test_check_output_capped_by_max_output_lines() {
        let mut app = make_app();
        app.config.max_output_lines = 2;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Running;

        app.handle_runner_event(output_event("php-lint", "1\n2\n3\n", "e1\ne2\ne3\n"));

        let result = &app.results["php-lint"];
        assert_eq!(result.output, "… 1 lines truncated\n2\n3\n");
        assert_eq!(result.error_output, "… 1 lines truncated\ne2\ne3\n");
    }

    #[test]
    fn test_check_output_redraws_only_for_selected_check() {
        let mut app = make_app();
        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
        for id in ["php-lint", "phpunit"] {
            app.results.get_mut(id).unwrap().status = CheckStatus::Running;
        }

        app.needs_redraw = false;
        app.handle_runner_event(output_event("phpunit", "x\n", ""));
        assert!(!app.needs_redraw, "hidden check's chunk: no redraw");
        assert_eq!(app.results["phpunit"].output, "x\n", "still appended");

        app.handle_runner_event(output_event("php-lint", "y\n", ""));
        assert!(app.needs_redraw, "selected check's chunk redraws");

        app.needs_redraw = false;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;
        app.handle_runner_event(output_event("php-lint", "late\n", ""));
        assert!(!app.needs_redraw, "ignored late chunk: no redraw");
    }

    /// App with php-lint selected, running, and 50 lines of output in a
    /// 5-line panel (scrollable)
    fn make_following_app() -> App {
        let mut app = make_app();
        app.set_output_visible_lines(5);
        app.output_area_width = 80;
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });
        app.handle_runner_event(output_event("php-lint", &"line\n".repeat(50), ""));
        app
    }

    #[test]
    fn test_follow_output_pins_running_check_to_bottom() {
        let mut app = make_following_app();
        assert!(app.view.follow_output, "follow is on by default");

        app.follow_output_tail();
        let bottom = app.view.output_scroll;
        assert!(bottom > 0);

        app.handle_runner_event(output_event("php-lint", &"more\n".repeat(10), ""));
        app.follow_output_tail();
        assert_eq!(app.view.output_scroll, bottom + 10, "stays at new bottom");
    }

    #[test]
    fn test_follow_output_not_applied_when_check_finished() {
        let mut app = make_following_app();
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Passed;

        app.follow_output_tail();

        assert_eq!(app.view.output_scroll, 0);
    }

    #[test]
    fn test_scroll_up_and_top_turn_follow_off() {
        let mut app = make_following_app();
        app.follow_output_tail();
        let bottom = app.view.output_scroll;

        app.scroll_up(1);
        assert!(!app.view.follow_output);
        app.handle_runner_event(output_event("php-lint", "more\n", ""));
        app.follow_output_tail();
        assert_eq!(app.view.output_scroll, bottom - 1, "not pinned once off");

        app.scroll_to_bottom();
        assert!(app.view.follow_output, "End turns follow back on");
        app.scroll_to_top();
        assert!(!app.view.follow_output, "Home turns follow off");
    }

    #[test]
    fn test_scroll_up_keeps_follow_when_output_fits() {
        let mut app = make_app();
        app.set_output_visible_lines(50);
        app.output_area_width = 80;
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });
        app.handle_runner_event(output_event("php-lint", "short\n", ""));

        app.scroll_up(1);
        assert!(app.view.follow_output, "nothing to scroll: follow stays on");
        app.scroll_to_top();
        assert!(app.view.follow_output, "nothing to scroll: follow stays on");
    }

    /// Running php-lint with streamed stdout and stderr
    fn make_streamed_app() -> App {
        let mut app = make_app();
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });
        app.handle_runner_event(output_event("php-lint", "partial\n", "warn\n"));
        app
    }

    /// Runner result of [`make_streamed_app`]'s check timing out: the
    /// output it streamed, the reason last
    fn timed_out_result() -> CheckResult {
        CheckResult {
            status: CheckStatus::TimedOut,
            output: "partial\n".to_string(),
            error_output: "warn\ntimed out after 1s".to_string(),
            ..CheckResult::pending("php-lint")
        }
    }

    /// #379: the timeout result holds the streamed output, so it is not
    /// joined to it a second time
    #[test]
    fn test_timeout_keeps_streamed_output() {
        let mut app = make_streamed_app();

        app.handle_runner_event(RunnerEvent::CheckFinished {
            result: timed_out_result(),
        });

        let result = &app.results["php-lint"];
        assert_eq!(result.status, CheckStatus::TimedOut);
        assert_eq!(result.output, "partial\n");
        assert_eq!(result.error_output, "warn\ntimed out after 1s");
    }

    #[test]
    fn test_cancel_keeps_streamed_output() {
        let mut app = make_streamed_app();

        app.handle_runner_event(RunnerEvent::CheckFinished {
            result: CheckResult::cancelled("php-lint"),
        });

        let result = &app.results["php-lint"];
        assert_eq!(result.status, CheckStatus::Cancelled);
        assert_eq!(result.output, "partial\ncancelled by user");
        assert_eq!(result.error_output, "warn\n");
    }

    #[test]
    fn test_retry_timeout_and_cancel_keep_streamed_output() {
        let mut app = make_streamed_app();
        app.set_retry_result(timed_out_result());
        assert_eq!(app.results["php-lint"].output, "partial\n");

        let mut app = make_streamed_app();
        app.set_retry_result(CheckResult::cancelled("php-lint"));
        assert_eq!(app.results["php-lint"].output, "partial\ncancelled by user");
    }

    /// #141: a cancel is timed from the live start, not the queue / setup
    /// wait before it
    #[test]
    fn test_cancel_timed_from_live_start() {
        let mut app = make_streamed_app();
        let running = app.results.get_mut("php-lint").unwrap();
        running.running_since = Instant::now().checked_sub(std::time::Duration::from_secs(2));

        app.set_retry_result(CheckResult::cancelled("php-lint"));

        let result = &app.results["php-lint"];
        assert!(
            (2_000..10_000).contains(&result.duration_ms),
            "{}",
            result.duration_ms
        );
        assert!(result.started_at.is_some());
    }

    /// Cancelled while queued: never ran, so no time
    #[test]
    fn test_cancel_while_queued_is_untimed() {
        let mut app = make_app();
        app.handle_runner_event(RunnerEvent::CheckQueued {
            check_id: "php-lint".to_string(),
        });

        app.handle_runner_event(RunnerEvent::CheckFinished {
            result: CheckResult::cancelled("php-lint"),
        });

        let result = &app.results["php-lint"];
        assert_eq!(result.duration_ms, 0);
        assert_eq!(result.started_at, None);
    }

    /// #141: a retry shows running but is untimed until its command starts
    #[test]
    fn test_retry_untimed_until_started() {
        let mut app = make_app();

        app.reset_check_for_retry("php-lint");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert!(!app.has_live_timers());

        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "php-lint".to_string(),
        });
        assert!(app.has_live_timers());
    }

    #[test]
    fn test_finished_result_replaces_streamed_output() {
        let mut app = make_streamed_app();

        app.handle_runner_event(RunnerEvent::CheckFinished {
            result: CheckResult {
                status: CheckStatus::Failed,
                output: "final\n".to_string(),
                ..CheckResult::pending("php-lint")
            },
        });

        assert_eq!(app.results["php-lint"].output, "final\n");
        assert_eq!(app.results["php-lint"].error_output, "");
    }

    #[test]
    fn test_scroll_down_to_bottom_turns_follow_on() {
        let mut app = make_following_app();
        app.scroll_to_top();

        app.scroll_down(1);
        assert!(!app.view.follow_output, "not at bottom yet");

        app.scroll_down(1000);
        assert!(app.view.follow_output, "reaching bottom turns follow on");
    }

    #[test]
    fn test_selection_change_turns_follow_on() {
        let mut app = make_following_app();
        app.scroll_up(1);
        assert!(!app.view.follow_output);

        app.next_check();

        assert!(app.view.follow_output);
    }

    #[test]
    fn test_replace_check_updates_check_and_files() {
        let mut app = make_app();
        let mut check = app.checks[0].clone();
        check.resolved_command = "php-lint new.php".to_string();
        let files = ChangedFiles {
            files: vec!["new.php".to_string()],
            base_ref: "development".to_string(),
            ..Default::default()
        };

        app.replace_check(files, check);

        assert_eq!(app.checks[0].resolved_command, "php-lint new.php");
        assert_eq!(app.changed_files.files, vec!["new.php".to_string()]);
    }

    mod needs_redraw_tests {
        use super::*;

        #[test]
        fn test_needs_redraw_true_on_new_app() {
            let app = make_app();
            assert!(app.needs_redraw, "New app should need initial render");
        }

        #[test]
        fn test_needs_redraw_can_be_cleared() {
            let mut app = make_app();
            app.needs_redraw = false;
            assert!(!app.needs_redraw, "needs_redraw should be clearable");
        }

        #[test]
        fn test_needs_redraw_set_after_mutations() {
            type Case = (&'static str, fn(&mut App));
            let cases: Vec<Case> = vec![
                ("next_check", |a| a.next_check()),
                ("previous_check", |a| a.previous_check()),
                ("scroll_up", |a| a.scroll_up(1)),
                ("scroll_down", |a| a.scroll_down(1)),
                ("toggle_failed_filter", |a| a.toggle_failed_filter()),
                ("show_all", |a| a.show_all()),
                ("toggle_full_command", |a| a.toggle_full_command()),
                ("clear_status_message", |a| a.clear_status_message()),
                ("start_fix", |a| a.start_fix()),
                ("finish_fix", |a| {
                    a.finish_fix(CheckResult {
                        status: CheckStatus::Passed,
                        duration_ms: 10,
                        ..CheckResult::pending("phpunit")
                    })
                }),
                ("mark_running", |a| a.mark_running("behat")),
                ("reset_check_for_retry", |a| {
                    a.reset_check_for_retry("phpunit")
                }),
                ("set_retry_result", |a| {
                    a.set_retry_result(CheckResult {
                        status: CheckStatus::Passed,
                        duration_ms: 10,
                        ..CheckResult::pending("phpunit")
                    })
                }),
            ];
            for (name, mutate) in cases {
                let mut app = make_app();
                app.needs_redraw = false;
                mutate(&mut app);
                assert!(app.needs_redraw, "{} should set needs_redraw", name);
            }
        }

        #[test]
        fn test_set_and_clear_status_message() {
            let mut app = make_app();
            app.set_status_message(StatusKind::info(), "Test message");
            assert_eq!(
                app.view.status_message.as_ref().map(|m| m.text.as_str()),
                Some("Test message")
            );
            app.clear_status_message();
            assert!(app.view.status_message.is_none());
        }

        #[test]
        fn test_status_message_expires_after_ttl() {
            let mut app = make_app();
            app.set_status_message(StatusKind::info(), "Test message");
            let deadline = app.status_message_deadline().expect("info expires");

            app.expire_status_message(deadline - Duration::from_millis(1));
            assert!(app.view.status_message.is_some(), "not yet expired");

            app.expire_status_message(deadline);
            assert!(app.view.status_message.is_none(), "expired at deadline");
        }

        #[test]
        fn test_error_and_progress_messages_do_not_expire() {
            let mut app = make_app();
            for kind in [StatusKind::Error, StatusKind::progress_for("phpunit")] {
                app.set_status_message(kind.clone(), "sticky");
                assert!(app.status_message_deadline().is_none());
                app.expire_status_message(Instant::now() + STATUS_MESSAGE_TTL * 10);
                assert!(app.view.status_message.is_some(), "{:?} must stay", kind);
            }
        }

        #[test]
        fn test_toggle_help_shows_and_hides_overlay() {
            let mut app = make_app();
            assert!(!app.view.help_visible);
            app.toggle_help();
            assert!(app.view.help_visible);
            app.needs_redraw = false;
            app.toggle_help();
            assert!(!app.view.help_visible);
            assert!(app.needs_redraw);
        }

        #[test]
        fn test_close_help_is_idempotent() {
            let mut app = make_app();
            app.toggle_help();
            app.close_help();
            assert!(!app.view.help_visible);
            app.close_help();
            assert!(!app.view.help_visible);
        }

        #[test]
        fn test_select_first_and_last() {
            let mut app = make_app();
            app.view.selected_check = 1;

            app.select_last();
            assert_eq!(app.view.selected_check, 4);

            app.select_first();
            assert_eq!(app.view.selected_check, 0);
        }

        #[test]
        fn test_select_first_last_clear_search() {
            let mut app = make_app();
            app.view.selected_check = 1;
            app.open_search();

            app.select_last();
            assert!(app.view.search.is_none(), "changing check clears search");
        }

        #[test]
        fn test_scroll_to_top_and_bottom() {
            let mut app = make_app();
            app.results.get_mut("php-lint").unwrap().output = "line\n".repeat(50);
            app.set_output_visible_lines(5);
            app.scroll_to_bottom();
            assert!(app.view.output_scroll > 0);

            app.scroll_to_top();
            assert_eq!(app.view.output_scroll, 0);
        }

        #[test]
        fn test_select_next_prev_failed_wraps() {
            let mut app = make_app();
            app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
            app.results.get_mut("phpunit").unwrap().status = CheckStatus::TimedOut;
            // behat (index 4) stays on_demand, not failed

            app.view.selected_check = 1; // on php-lint (failed)
            app.select_next_failed();
            assert_eq!(app.view.selected_check, 3, "moves to next failed (phpunit)");

            app.select_next_failed();
            assert_eq!(
                app.view.selected_check, 1,
                "wraps back to first failed (php-lint)"
            );

            app.select_prev_failed();
            assert_eq!(app.view.selected_check, 3, "wraps to last failed (phpunit)");
        }

        #[test]
        fn test_select_next_failed_noop_when_none_failed() {
            let mut app = make_app();
            app.view.selected_check = 1;

            app.select_next_failed();
            app.select_prev_failed();

            assert_eq!(app.view.selected_check, 1, "no-op when nothing failed");
        }

        #[test]
        fn test_search_open_push_backspace_cancel() {
            let mut app = make_app();
            assert!(app.view.search.is_none());

            app.open_search();
            let search = app.view.search.as_ref().expect("search open");
            assert!(search.typing);
            assert_eq!(search.query, "");

            app.search_push('f');
            app.search_push('o');
            app.search_push('o');
            assert_eq!(app.view.search.as_ref().unwrap().query, "foo");

            app.search_backspace();
            assert_eq!(app.view.search.as_ref().unwrap().query, "fo");

            app.cancel_search();
            assert!(app.view.search.is_none());
        }

        #[test]
        fn test_search_push_ignored_when_not_typing() {
            let mut app = make_app();
            app.open_search();
            app.view.search.as_mut().unwrap().typing = false;

            app.search_push('x');

            assert_eq!(app.view.search.as_ref().unwrap().query, "");
        }

        #[test]
        fn test_search_cleared_when_selection_changes() {
            let mut app = make_app();
            app.open_search();
            assert!(app.view.search.is_some());

            app.next_check();

            assert!(app.view.search.is_none(), "next_check clears search");
        }

        #[test]
        fn test_finish_progress_clears_only_matching_check_progress() {
            let mut app = make_app();
            app.set_status_message(StatusKind::Error, "failed");
            app.finish_progress("phpunit");
            assert!(app.view.status_message.is_some(), "error survives");

            app.set_status_message(StatusKind::progress_for("phpunit"), "working...");
            app.finish_progress("phpstan");
            assert!(app.view.status_message.is_some(), "other check keeps it");
            app.finish_progress("phpunit");
            assert!(app.view.status_message.is_none(), "own check clears it");

            app.start_refresh();
            app.finish_progress("phpunit");
            assert!(app.view.status_message.is_some(), "refresh not check-owned");
        }
    }

    mod fold_tests {
        use super::*;

        /// Result with `status` for `check_id`
        fn finished(check_id: &str, status: CheckStatus) -> CheckResult {
            CheckResult {
                status,
                ..CheckResult::pending(check_id)
            }
        }

        /// Group key of each row, `^` prefixed for headers
        fn rows(app: &App) -> Vec<String> {
            app.selectable_items()
                .map(|item| match item {
                    SelectableItem::Group(g) => format!("^{g}"),
                    SelectableItem::PreCommand(pc) => pc.name.clone(),
                    SelectableItem::Check(c) => c.id().to_string(),
                })
                .collect()
        }

        fn selected_header(app: &App) -> Option<&str> {
            match app.selected_item() {
                Some(SelectableItem::Group(g)) => Some(g),
                _ => None,
            }
        }

        #[test]
        fn test_group_headers_are_selectable_rows() {
            let mut app = make_app();
            assert_eq!(
                rows(&app),
                ["^fast", "php-lint", "^tests", "phpunit", "behat"]
            );

            app.select_first();
            assert_eq!(selected_header(&app), Some("fast"));
            assert!(app.selected_check().is_none());

            app.next_check(); // php-lint
            app.next_check();
            assert_eq!(selected_header(&app), Some("tests"), "j lands on header");

            app.select_last();
            app.previous_check();
            app.previous_check();
            assert_eq!(selected_header(&app), Some("tests"), "k lands on header");
        }

        #[test]
        fn test_toggle_selected_group_folds_and_unfolds() {
            let mut app = make_app();
            app.view.selected_check = 2; // tests header

            app.toggle_selected_group();
            assert!(app.is_group_collapsed("tests"));
            assert_eq!(rows(&app), ["^fast", "php-lint", "^tests"]);
            assert_eq!(app.group_child_count("tests"), 2, "count for (n) marker");
            assert_eq!(selected_header(&app), Some("tests"), "stays on header");

            app.toggle_selected_group();
            assert!(!app.is_group_collapsed("tests"));
            assert_eq!(rows(&app).len(), 5);
        }

        #[test]
        fn test_fold_hides_pre_commands_too() {
            let mut app = make_app();
            app.pre_commands.push(PreCommandState {
                group: "tests".to_string(),
                name: "init-db".to_string(),
                status: PreCommandStatus::Passed,
                output: String::new(),
                duration_ms: 0,
            });
            app.view.selected_check = 2; // tests header

            app.toggle_selected_group();

            assert_eq!(rows(&app), ["^fast", "php-lint", "^tests"]);
            assert_eq!(app.group_child_count("tests"), 3);
        }

        #[test]
        fn test_toggle_on_check_is_noop() {
            let mut app = make_app(); // php-lint selected
            app.toggle_selected_group();

            assert!(app.view.collapsed_groups.is_empty());
            assert!(app.view.manual_folds.is_empty());
            assert_eq!(rows(&app).len(), 5);
        }

        #[test]
        fn test_auto_collapse_when_group_passed() {
            let mut app = make_app();
            app.view.selected_check = 3; // phpunit, outside fast
            finish(&mut app, "php-lint", CheckStatus::Passed, "");
            assert!(app.is_group_collapsed("fast"));

            // behat on-demand: tests group not finished
            finish(&mut app, "phpunit", CheckStatus::Passed, "");
            assert!(!app.is_group_collapsed("tests"));
        }

        #[test]
        fn test_auto_collapse_counts_skipped_as_passed() {
            let mut app = make_app();
            app.results.get_mut("behat").unwrap().status = CheckStatus::Skipped;

            app.set_retry_result(finished("phpunit", CheckStatus::Passed));

            assert!(app.is_group_collapsed("tests"), "retry result too");
        }

        #[test]
        fn test_no_auto_collapse_for_failed_or_skipped_only_group() {
            let mut app = make_app();
            finish(&mut app, "php-lint", CheckStatus::Failed, "");
            assert!(!app.is_group_collapsed("fast"));

            let mut app = make_app();
            finish(&mut app, "php-lint", CheckStatus::Skipped, "");
            assert!(!app.is_group_collapsed("fast"), "needs one Passed");
        }

        #[test]
        fn test_no_auto_collapse_for_allowed_failure() {
            let mut app = make_app();
            app.checks[0].definition.allow_failure = true; // php-lint
            app.view.selected_check = 3; // phpunit, outside fast
            finish(&mut app, "php-lint", CheckStatus::Failed, "");
            assert!(!app.is_group_collapsed("fast"));
        }

        #[test]
        fn test_manual_toggle_wins_over_auto_collapse() {
            let mut app = make_app();
            app.view.selected_check = 0; // fast header
            app.toggle_selected_group();
            app.toggle_selected_group(); // back open, by hand

            finish(&mut app, "php-lint", CheckStatus::Passed, "");

            assert!(!app.is_group_collapsed("fast"));
        }

        #[test]
        fn test_auto_collapse_skips_group_of_selection() {
            let mut app = make_app(); // php-lint selected
            app.fix.result = Some(CheckResult::pending("php-lint"));

            app.set_retry_result(finished("php-lint", CheckStatus::Passed));

            assert!(!app.is_group_collapsed("fast"), "watched row stays visible");
            assert_eq!(app.selected_check().map(|c| c.id()), Some("php-lint"));
            assert!(app.fix.result.is_some(), "view state untouched");

            // Selection moved away: the next result folds it
            app.view.selected_check = 3; // phpunit
            finish(&mut app, "phpunit", CheckStatus::Failed, "");
            assert!(app.is_group_collapsed("fast"));
            assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
        }

        #[test]
        fn test_no_auto_collapse_when_pre_command_failed() {
            let mut app = make_app();
            app.pre_commands.push(PreCommandState {
                group: "fast".to_string(),
                name: "init".to_string(),
                status: PreCommandStatus::Failed,
                output: String::new(),
                duration_ms: 0,
            });
            app.view.selected_check = 4; // phpunit, outside fast

            finish(&mut app, "php-lint", CheckStatus::Passed, "");

            assert!(!app.is_group_collapsed("fast"));
        }

        #[test]
        fn test_failed_filter_result_keeps_selection_on_same_row() {
            let mut app = make_app();
            app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
            app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;
            app.toggle_failed_filter();
            assert_eq!(rows(&app), ["^fast", "php-lint", "^tests", "phpunit"]);
            app.view.selected_check = 3; // phpunit

            // php-lint row and its header vanish: phpunit shifts to index 1
            app.set_retry_result(finished("php-lint", CheckStatus::Passed));

            assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
        }

        #[test]
        fn test_fold_above_keeps_selection_on_same_row() {
            let mut app = make_app();
            app.view.selected_check = 3; // phpunit

            finish(&mut app, "php-lint", CheckStatus::Passed, ""); // fast folds

            assert_eq!(app.view.selected_check, 2, "index shifts up by one");
            assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
        }

        #[test]
        fn test_navigating_out_folds_passed_group() {
            let mut app = make_app(); // php-lint selected
            finish(&mut app, "php-lint", CheckStatus::Passed, "");
            assert!(!app.is_group_collapsed("fast"), "still watched");

            app.next_check(); // tests header
            app.next_check(); // phpunit

            assert!(app.is_group_collapsed("fast"), "folds once left");
            assert_eq!(rows(&app), ["^fast", "^tests", "phpunit", "behat"]);
            assert_eq!(app.selected_check().map(|c| c.id()), Some("phpunit"));
        }

        #[test]
        fn test_retry_all_keeps_manual_folds_only() {
            let mut app = make_app();
            app.view.selected_check = 2; // tests header
            app.toggle_selected_group(); // tests folded by hand
            app.view.collapsed_groups.insert("fast".to_string()); // auto

            app.reset_for_retry(app.changed_files.clone(), app.checks.clone());

            assert!(app.is_group_collapsed("tests"));
            assert!(app.view.manual_folds.contains("tests"));
            assert!(!app.is_group_collapsed("fast"), "auto fold reopens");
        }

        #[test]
        fn test_header_selected_disables_check_actions() {
            let mut app = make_app();
            app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
            app.view.selected_check = 0; // fast header

            let caps = app.selected_capabilities();
            assert!(!caps.can_fix && !caps.can_retry && !caps.can_trigger);
            assert!(!caps.can_run_all_files && !caps.can_cancel);
            assert!(app.get_selected_fix_command().is_none());

            app.toggle_full_command();
            assert!(!app.view.show_full_command, "e is a no-op on a header");
        }

        #[test]
        fn test_next_failed_skips_folded_group() {
            let mut app = make_app();
            app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
            app.results.get_mut("phpunit").unwrap().status = CheckStatus::Failed;
            app.view.selected_check = 2; // tests header
            app.toggle_selected_group();

            app.select_first();
            app.select_next_failed();
            assert_eq!(app.selected_check().map(|c| c.id()), Some("php-lint"));
            app.select_next_failed();
            assert_eq!(
                app.selected_check().map(|c| c.id()),
                Some("php-lint"),
                "hidden phpunit is skipped"
            );
            app.select_prev_failed();
            assert_eq!(app.selected_check().map(|c| c.id()), Some("php-lint"));
            assert!(app.is_group_collapsed("tests"), "stays folded");
        }
    }
}
