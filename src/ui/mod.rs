//! Terminal UI using ratatui for interactive check execution.
//!
//! This module implements the main TUI event loop and coordinates between
//! user input, check execution, and rendering. It provides lifecycle-event
//! feedback during check execution with keyboard-driven navigation; check
//! output is streamed live while a check runs (runner and retry /
//! on-demand / run-all-files tasks), auto-following the tail.
//!
//! # Architecture
//!
//! - **Keyboard input**: Handled on dedicated OS thread for responsiveness
//! - **Check execution**: Runs in Tokio tasks with event streaming
//! - **System stats**: Collected in background task to avoid UI blocking
//! - **Event loop**: Uses `tokio::select!` with `biased;` for keyboard priority
//!
//! # Submodules
//!
//! - [`app`]: Application state management
//! - [`dashboard`]: Rendering logic using ratatui widgets
//! - [`external`]: Output in `$PAGER` / `$EDITOR` (`o` / `O`) and log saving (`w`)
//! - [`interrupt`]: SIGINT quits like `q`, except while a viewer runs
//! - [`notify`]: End-of-run bell + desktop notification (`notify` / `--notify`)

pub mod app;
pub mod dashboard;
pub mod external;
pub mod interrupt;
pub mod notify;

use crate::cache::{stamp_keys, ResultCache};
use crate::checks::{select_checks, CheckToRun, Decision, Selected, Severity};
use crate::config::CiConfig;
use crate::git::{current_branch, get_changed_files, get_staged_files, ChangedFiles};
use crate::runner::{
    run_check_with_command_with_executor, CancelRegistry, CancelSwitch, CheckResult, CheckRunner,
    CheckStatus, OutputSink, PreCommandOutcome, RealCommandExecutor, RunnerEvent, SetupFailure,
};
use crate::watch::WatchBatch;
use anyhow::Result;
use app::{App, GroupSetup, StatusKind};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use external::Viewer;
use ratatui::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::{self, stdout};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use sysinfo::System;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

// Constants for timing and performance tuning
/// Interval between system stats updates (CPU, memory)
const STATS_UPDATE_INTERVAL: Duration = Duration::from_millis(500);
/// Redraw tick for running checks' live elapsed timers (tenths resolution)
const LIVE_TIMER_INTERVAL: Duration = Duration::from_millis(100);
/// Keyboard poll timeout - responsive enough for shutdown, not too CPU intensive
const KEYBOARD_POLL_TIMEOUT: Duration = Duration::from_millis(50);
/// Channel capacity for system stats
const STATS_CHANNEL_CAPACITY: usize = 4;
/// Channel capacity for runner events
const RUNNER_CHANNEL_CAPACITY: usize = 100;
/// Channel capacity for background task events
const TASK_CHANNEL_CAPACITY: usize = 16;
/// Lines to scroll per PageUp/PageDown press
const PAGE_SCROLL_LINES: usize = 10;
/// Lines to scroll per mouse wheel tick (smaller than a page scroll)
const MOUSE_SCROLL_LINES: usize = 3;

/// System stats data sent from background task
#[derive(Debug, Clone)]
pub struct SystemStats {
    pub cpu_usage: f32,
    pub mem_used: u64,
    pub mem_total: u64,
}

/// Messages for the event loop - all state transitions go through explicit Message variants
#[derive(Debug)]
enum Message {
    KeyPress(KeyEvent),
    /// Terminal resized - redraw with the new layout
    Resize,
    Mouse(MouseEvent),
    RunnerEvent(RunnerEvent),
    SystemStats(SystemStats),
    Task(TaskEvent),
    /// Status message auto-dismiss deadline reached
    StatusExpired,
    /// Live elapsed timers advanced
    Tick,
    /// `--watch`: checks a batch of saves affects ([`crate::watch`])
    Watch(WatchBatch),
    /// SIGINT outside a viewer ([`interrupt`]): quit like `q`
    Interrupt,
}

/// Events from spawned background tasks (fix, fix-all, retry, refresh)
#[derive(Debug)]
enum TaskEvent {
    /// Single fix command finished
    FixResult(CheckResult),
    /// One fix-all command finished
    FixAllResult(CheckResult),
    /// The whole fix-all loop finished (sent unconditionally after the loop)
    FixAllDone,
    /// Git refresh for a single retry found the updated check
    CheckRefreshed {
        changed_files: ChangedFiles,
        check: Box<CheckToRun>,
    },
    /// Check dropped out after git refresh; carries its previous result
    CheckNotApplicable(CheckResult),
    /// Git refresh failed ([`git_refresh_failed`] message); the retry runs
    /// with the previous file list
    GitRefreshFailed(String),
    /// Retry / on-demand result
    RetryResult(CheckResult),
    /// Result the result cache does not record: a run-all-files run (its
    /// command is not the one the check's key covers), or a single run
    /// whose group pre-commands failed (the check did not run)
    UnrecordedResult(CheckResult),
    /// Live output chunk ([`RunnerEvent::CheckOutput`]) of a task-run check
    Output(RunnerEvent),
    /// Git refresh for retry-all finished; restart the runner
    RetryAllReady {
        changed_files: ChangedFiles,
        checks: Vec<CheckToRun>,
        /// Test discovery warnings from the refresh
        warnings: Vec<String>,
    },
}

/// Read keyboard, mouse and resize events and send them through a channel
///
/// This runs on a dedicated OS thread for responsiveness under high CPU load.
fn keyboard_loop(shutdown: Arc<AtomicBool>, tx: mpsc::UnboundedSender<Event>) {
    while !shutdown.load(Ordering::Relaxed) {
        if !event::poll(KEYBOARD_POLL_TIMEOUT).unwrap_or(false) {
            continue;
        }
        let event = match event::read() {
            // Filter for Press events only (Windows sends Press+Release)
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => Event::Key(key),
            Ok(event @ Event::Resize(..)) => event,
            // Only the mouse kinds handle_mouse_event acts on; drop Moved/Drag/Up
            // and other buttons here rather than churning the event channel
            Ok(
                event @ Event::Mouse(MouseEvent {
                    kind:
                        MouseEventKind::Down(MouseButton::Left)
                        | MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown,
                    ..
                }),
            ) => event,
            _ => continue,
        };
        // If send fails, receiver is dropped - exit thread
        if tx.send(event).is_err() {
            break;
        }
    }
}

/// Spawn a dedicated OS thread for keyboard input handling
///
/// CRITICAL: This uses std::thread (NOT tokio::spawn) to ensure keyboard events
/// are processed by the OS scheduler independently of Tokio's task scheduling.
/// Under high CPU load from Docker containers, Tokio tasks may be starved,
/// but OS threads will still be scheduled by the kernel.
///
/// The thread polls for keyboard events and sends them through an unbounded
/// channel to the main event loop. Using unbounded ensures we never drop
/// keyboard events due to backpressure.
fn spawn_keyboard_thread(
    shutdown: Arc<AtomicBool>,
) -> (mpsc::UnboundedReceiver<Event>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();

    let handle = thread::Builder::new()
        .name("keyboard-input".to_string())
        .spawn(move || keyboard_loop(shutdown, tx))
        .expect("Failed to spawn keyboard thread");

    (rx, handle)
}

/// The keyboard thread and its stop flag; stopped while a viewer owns the
/// terminal, then started afresh
struct KeyboardThread {
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl KeyboardThread {
    fn start() -> (Self, mpsc::UnboundedReceiver<Event>) {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (rx, handle) = spawn_keyboard_thread(Arc::clone(&shutdown));
        let thread = Self {
            shutdown,
            handle: Some(handle),
        };
        (thread, rx)
    }

    /// Stop reading and wait for the thread (at most one poll); idempotent
    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawn a background task that collects system stats without blocking the UI
///
/// This runs sysinfo queries in a separate task and sends results via channel.
/// The UI thread never blocks on syscalls for memory/CPU stats.
fn spawn_stats_worker(tx: mpsc::Sender<SystemStats>) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Stats are optional: without sysinfo the header just shows none
        let Ok(mut system) = System::new() else {
            return;
        };
        let mut interval = tokio::time::interval(STATS_UPDATE_INTERVAL);

        loop {
            interval.tick().await;

            // These sysinfo calls can be slow under high load, but they run
            // in this background task rather than blocking the UI thread
            system.refresh_cpu_usage();
            system.refresh_memory();

            let cpu_usage: f32 = system.cpus().iter().map(|cpu| cpu.usage()).sum::<f32>()
                / system.cpus().len().max(1) as f32;

            let stats = SystemStats {
                cpu_usage,
                mem_used: system.used_memory(),
                mem_total: system.total_memory(),
            };

            // Non-blocking send - skip if channel is full
            let _ = tx.try_send(stats);
        }
    })
}

/// Redraw tick for live elapsed timers. Own, not the stats worker's:
/// sysinfo stalls under high CPU load
fn live_timer_tick() -> tokio::time::Interval {
    let mut tick = tokio::time::interval(LIVE_TIMER_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick
}

/// Action result from handle_message
enum Action {
    Continue,
    Quit,
    /// Suspend the TUI and show a check's output in `$PAGER` / `$EDITOR`
    OpenViewer(ViewerRequest),
    RestartRunner {
        new_changed_files: ChangedFiles,
        new_checks: Vec<CheckToRun>,
        warnings: Vec<String>,
    },
}

/// What `o` / `O` open: the selected check's plain-text log in `viewer`
struct ViewerRequest {
    viewer: Viewer,
    check_id: String,
    text: String,
}

/// Shared handles for spawned async tasks (Arcs for cheap cloning)
#[derive(Clone)]
struct TaskCtx {
    /// Project root (the config's dir): `.ci-tui/` logs
    project_root: Arc<PathBuf>,
    /// Command execution, git change detection and test discovery root (repo
    /// root in local mode, project root in docker mode)
    exec_root: Arc<PathBuf>,
    /// Config; `config.runner` is where commands execute (docker or local host)
    config: Arc<CiConfig>,
    /// Cancel switches shared with the runner ('s' key)
    cancels: CancelRegistry,
    /// Refreshed checks get result cache keys ([`ResultCache::keys_checks`])
    keyed: bool,
}

impl TaskCtx {
    /// Context sharing the runner's `cancels`
    fn new(
        project_root: PathBuf,
        exec_root: &Path,
        config: Arc<CiConfig>,
        cancels: &CancelRegistry,
        keyed: bool,
    ) -> Self {
        Self {
            project_root: Arc::new(project_root),
            exec_root: Arc::new(exec_root.to_path_buf()),
            config,
            cancels: cancels.clone(),
            keyed,
        }
    }

    /// Run `command` as `check` (check's container override and env apply),
    /// streaming live output to `sink`. The only runner call site here.
    async fn run(&self, check: &CheckToRun, command: &str, sink: &OutputSink) -> CheckResult {
        run_check_with_command_with_executor(
            check,
            command,
            &self.exec_root,
            &self.config.runner,
            &RealCommandExecutor,
            self.config.max_output_lines,
            sink,
        )
        .await
    }

    /// [`Self::run_streaming`], after the group's pre-commands with `setup`
    /// (see [`GroupSetup::Run`]). `None` when one stopped the group (an
    /// ignored `on_failure: continue` failure does not): the check did not
    /// run, its failed result went to `tx` as
    /// [`TaskEvent::UnrecordedResult`] (a cached pass stays).
    async fn run_after_setup(
        &self,
        check: &CheckToRun,
        command: &str,
        setup: bool,
        tx: &mpsc::Sender<TaskEvent>,
    ) -> Option<CheckResult> {
        if let Err(failure) = self.run_setup(check.group(), setup, tx).await {
            let result = CheckResult::blocked(check.id(), failure.group_reason());
            let _ = tx.send(TaskEvent::UnrecordedResult(result)).await;
            return None;
        }
        Some(self.run_streaming(check, command, tx).await)
    }

    /// [`Self::run`], streaming live output to `tx` as [`TaskEvent::Output`]
    /// (all chunks are sent before this returns, so before the result),
    /// after a `CheckStarted` that starts the live timer
    async fn run_streaming(
        &self,
        check: &CheckToRun,
        command: &str,
        tx: &mpsc::Sender<TaskEvent>,
    ) -> CheckResult {
        let started = RunnerEvent::CheckStarted {
            check_id: check.id().to_string(),
        };
        let _ = tx.send(TaskEvent::Output(started)).await;
        let (out_tx, mut out_rx) = mpsc::channel(RUNNER_CHANNEL_CAPACITY);
        let run = async move {
            // Sink dropped at the end of this block, ending `forward`
            let sink = OutputSink::new(check.id(), out_tx);
            self.run(check, command, &sink).await
        };
        let (result, ()) = tokio::join!(run, forward_output(&mut out_rx, tx));
        result
    }

    /// With `setup`, run `group`'s pre-commands, their events to `tx` as
    /// [`TaskEvent::Output`]; the failure when one stopped the group
    async fn run_setup(
        &self,
        group: &str,
        setup: bool,
        tx: &mpsc::Sender<TaskEvent>,
    ) -> std::result::Result<(), SetupFailure> {
        if !setup {
            return Ok(());
        }
        let (out_tx, mut out_rx) = mpsc::channel(RUNNER_CHANNEL_CAPACITY);
        let runner = CheckRunner::new(Arc::clone(&self.config), &self.exec_root);
        // `out_tx` dropped at the end of this block, ending `forward`
        let setup = async move { runner.run_group_setup(group, &out_tx).await };
        let (outcome, ()) = tokio::join!(setup, forward_output(&mut out_rx, tx));
        outcome
    }

    /// [`Self::run_after_setup`] unless cancelled with 's' through `switch`;
    /// sends the result (then `Cancelled`) to `tx` as `done(result)`
    async fn run_cancellable(
        &self,
        check: &CheckToRun,
        command: &str,
        setup: bool,
        switch: CancelSwitch,
        tx: &mpsc::Sender<TaskEvent>,
        done: fn(CheckResult) -> TaskEvent,
    ) {
        let run = self.run_after_setup(check, command, setup, tx);
        if let Some(result) = switch.run(run).await {
            let _ = tx.send(done(result)).await;
        }
    }

    /// Checks `changed_files` selects (with `only`, just that one), with
    /// fresh result cache keys. Blocking: keys read the files.
    fn select(&self, changed_files: &ChangedFiles, only: Option<&str>) -> Selected {
        let mut selected = select_checks(&self.config, changed_files, &self.exec_root, false);
        selected
            .checks
            .retain(|c| only.is_none_or(|id| c.id() == id));
        if self.keyed {
            let checks = &mut selected.checks;
            stamp_keys(checks, &self.config, changed_files, &self.exec_root);
        }
        selected
    }

    /// Re-detect changed files and matching checks ([`Self::select`]).
    /// Blocking (git + file system): call from `spawn_blocking`.
    /// `--files` lists are kept as-is (no git base to diff against); only
    /// the checks are re-determined. `--staged` re-reads the git index.
    /// When git fails, `previous` is kept (none would skip every check).
    fn refresh(&self, previous: ChangedFiles, only: Option<&str>) -> Refreshed {
        let redetected = (!previous.is_cli_files()).then(|| self.redetect(&previous));
        let (changed_files, git_error) = match redetected {
            None => (previous, None),
            Some(Ok(changed)) => (changed, None),
            Some(Err(e)) => (previous, Some(git_refresh_failed(&e))),
        };
        let selected = self.select(&changed_files, only);
        Refreshed {
            changed_files,
            selected,
            git_error,
        }
    }

    /// Git re-detection for [`Self::refresh`], minus `ignore_patterns`: the
    /// index for `--staged`, else a diff against the previous base ref. In
    /// the exec root, like main's initial detection (paths relative to it).
    fn redetect(&self, previous: &ChangedFiles) -> Result<ChangedFiles> {
        let mut changed = if previous.is_staged() {
            get_staged_files(&self.exec_root)
        } else {
            get_changed_files(&self.exec_root, &previous.base_ref)
        }?;
        changed.apply_ignore_patterns(self.config.compiled_ignore_patterns());
        Ok(changed)
    }

    /// [`Self::refresh`] on the blocking pool; errs only if it panicked
    async fn refresh_async(
        &self,
        previous: ChangedFiles,
        only: Option<String>,
    ) -> Result<Refreshed> {
        let ctx = self.clone();
        Ok(tokio::task::spawn_blocking(move || ctx.refresh(previous, only.as_deref())).await?)
    }
}

/// [`TaskCtx::refresh`] result
struct Refreshed {
    changed_files: ChangedFiles,
    selected: Selected,
    /// Git re-detection failed ([`git_refresh_failed`] message);
    /// `changed_files` is the previous list
    git_error: Option<String>,
}

impl Refreshed {
    /// Files and checks, or the git error
    fn ok(self) -> Result<(ChangedFiles, Selected), String> {
        match self.git_error {
            Some(message) => Err(message),
            None => Ok((self.changed_files, self.selected)),
        }
    }
}

/// Forward runner output events to `tx` as [`TaskEvent::Output`] until all
/// senders are dropped
async fn forward_output(rx: &mut mpsc::Receiver<RunnerEvent>, tx: &mpsc::Sender<TaskEvent>) {
    while let Some(event) = rx.recv().await {
        let _ = tx.send(TaskEvent::Output(event)).await;
    }
}

/// Spawns background tasks and owns them, so retry-all can abort them all
struct Tasks {
    tx: mpsc::Sender<TaskEvent>,
    set: JoinSet<()>,
    ctx: TaskCtx,
}

impl Tasks {
    /// Create a task spawner and the receiver for its events. Replacing it
    /// on retry-all drops late results from tasks started before the reset.
    fn new(ctx: TaskCtx) -> (Self, mpsc::Receiver<TaskEvent>) {
        let (tx, rx) = mpsc::channel(TASK_CHANNEL_CAPACITY);
        let tasks = Self {
            tx,
            set: JoinSet::new(),
            ctx,
        };
        (tasks, rx)
    }

    /// Spawn `f(ctx, tx)` as a tracked task
    fn spawn<F, Fut>(&mut self, f: F)
    where
        F: FnOnce(TaskCtx, mpsc::Sender<TaskEvent>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        // Reap finished tasks so the set does not grow without bound
        while self.set.try_join_next().is_some() {}
        self.set.spawn(f(self.ctx.clone(), self.tx.clone()));
    }

    /// Spawn a fix run of `command` for `check`. Output is not streamed
    /// (the fix result shows once done).
    fn spawn_fix(&mut self, check: CheckToRun, command: String) {
        self.spawn(|ctx, tx| async move {
            let sink = OutputSink::none();
            let result = ctx.run(&check, &command, &sink).await;
            let _ = tx.send(TaskEvent::FixResult(result)).await;
        });
    }

    /// Spawn a task running `command` as `check` (after its group's
    /// pre-commands with `setup`), streaming its output, cancellable with
    /// 's'; reports the result as `done(result)` (a failed setup as
    /// [`TaskEvent::UnrecordedResult`]).
    fn spawn_check(
        &mut self,
        check: CheckToRun,
        command: String,
        setup: bool,
        done: fn(CheckResult) -> TaskEvent,
    ) {
        let switch = self.ctx.cancels.register(check.id());
        self.spawn(|ctx, tx| async move {
            ctx.run_cancellable(&check, &command, setup, switch, &tx, done)
                .await;
        });
    }
}

/// Run `check` after a git refresh (and its group's pre-commands with
/// `setup`). `previous` is restored if the check no longer applies to the
/// refreshed file list. With `auto_only` (`--watch`), a check the refresh
/// leaves on-demand / skipped shows that instead of running, and one that
/// does not run automatically itself keeps `previous` when the refresh
/// fails. `None` when the check no longer applies (or no longer runs
/// automatically with `auto_only`) or its setup failed (see
/// [`TaskCtx::run_after_setup`])
async fn refresh_and_run(
    ctx: &TaskCtx,
    tx: &mpsc::Sender<TaskEvent>,
    check: CheckToRun,
    previous: CheckResult,
    changed_files: ChangedFiles,
    setup: bool,
    auto_only: bool,
) -> Option<CheckResult> {
    let only = Some(check.id().to_string());
    let refreshed = ctx.refresh_async(changed_files, only).await;
    let refreshed = refreshed.map_err(|e| git_refresh_failed(&e));
    let check = match refreshed.and_then(Refreshed::ok) {
        Ok((changed_files, selected)) => {
            let Some(new_check) = selected.checks.into_iter().find(|c| c.id() == check.id()) else {
                let _ = tx.send(TaskEvent::CheckNotApplicable(previous)).await;
                return None;
            };
            let _ = tx
                .send(TaskEvent::CheckRefreshed {
                    changed_files,
                    check: Box::new(new_check.clone()),
                })
                .await;
            if auto_only && new_check.decision() != Decision::Run {
                let result = app::initial_result_for_check(&new_check);
                let _ = tx.send(TaskEvent::UnrecordedResult(result)).await;
                return None;
            }
            new_check
        }
        // Git refresh failed - run with the existing check, unless that one
        // does not run automatically (`--watch`: a deletion-only match)
        Err(message) => {
            let _ = tx.send(TaskEvent::GitRefreshFailed(message)).await;
            if auto_only && check.decision() != Decision::Run {
                let _ = tx.send(TaskEvent::UnrecordedResult(previous)).await;
                return None;
            }
            check
        }
    };
    let command = &check.resolved_command;
    ctx.run_after_setup(&check, command, setup, tx).await
}

/// Restore terminal to normal state (called on exit and panic)
///
/// Errors are intentionally ignored because this is called during cleanup
/// and panic handling - we must attempt restoration regardless of errors.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture);
}

/// Restores the terminal when dropped. Covers any early return via `?`
/// between terminal setup and the explicit cleanup at the end of `run()`
/// (e.g. `Terminal::new` or a mid-loop `terminal.draw` failing) that would
/// otherwise leave the shell in raw mode / alt screen / mouse capture.
/// `restore_terminal` is idempotent (errors ignored), so it running again
/// on the normal success path is harmless.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Enter the TUI's terminal modes on stdout. The guard restores the
/// terminal when dropped, also on a setup failure after raw mode is on.
fn setup_terminal() -> io::Result<(TerminalGuard, Terminal<CrosstermBackend<io::Stdout>>)> {
    let guard = TerminalGuard;
    let mut stdout = io::stdout();
    enter_tui(&mut stdout)?;
    Ok((guard, Terminal::new(CrosstermBackend::new(stdout))?))
}

/// `--watch` batches receiver ([`crate::watch`]) and, if `watch`, the
/// watcher on `exec_root` feeding it (dropping it stops watching); errors
/// when the watcher cannot start
fn start_watch(
    watch: bool,
    config: &Arc<CiConfig>,
    exec_root: &Path,
) -> Result<(
    Option<crate::watch::Watch>,
    mpsc::UnboundedReceiver<WatchBatch>,
)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let start = || crate::watch::start(Arc::clone(config), exec_root.to_path_buf(), tx);
    Ok((watch.then(start).transpose()?, rx))
}

/// Copy text to clipboard using OSC 52 escape sequence
/// Works in most modern terminals: iTerm2, kitty, alacritty, Windows Terminal, etc.
fn copy_to_clipboard(text: &str) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let encoded = STANDARD.encode(text);
    // OSC 52 sequence: \x1b]52;c;{base64}\x07
    print!("\x1b]52;c;{}\x07", encoded);
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

/// Enter the TUI's terminal modes: raw mode, alternate screen, mouse capture
fn enter_tui(w: &mut impl io::Write) -> io::Result<()> {
    enable_raw_mode()?;
    execute!(w, EnterAlternateScreen, EnableMouseCapture)
}

/// Leave the modes [`enter_tui`] set
fn leave_tui(w: &mut impl io::Write) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(w, LeaveAlternateScreen, DisableMouseCapture)
}

/// A pager / editor running on the blocking pool while the TUI is suspended
type ViewerTask = (Viewer, JoinHandle<Result<(), String>>);

/// Write `request`'s log into the session's private viewer dir (created on
/// first use, removed at TUI exit)
fn viewer_file(
    dir: &mut Option<tempfile::TempDir>,
    request: &ViewerRequest,
) -> io::Result<PathBuf> {
    if dir.is_none() {
        *dir = Some(external::viewer_dir()?);
    }
    let dir = dir.as_ref().expect("just created");
    external::write_viewer_file(dir.path(), &request.check_id, &request.text)
}

/// Suspend the TUI and run `viewer` on `path` in the background, so the
/// main loop keeps draining check events (a stalled channel would block
/// running checks). The caller stops the keyboard thread first so keys
/// reach the viewer.
fn start_viewer(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    viewer: Viewer,
    path: PathBuf,
) -> io::Result<ViewerTask> {
    leave_tui(terminal.backend_mut())?;
    terminal.show_cursor()?;
    let command = viewer.command();
    let task = tokio::task::spawn_blocking(move || external::run_viewer(&command, &path));
    Ok((viewer, task))
}

/// Restore the TUI after the viewer exited; a failed run (not found,
/// non-zero exit) becomes an error status message. `Err` only when the
/// terminal cannot be restored.
fn finish_viewer(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    viewer: Viewer,
    outcome: Result<Result<(), String>, tokio::task::JoinError>,
) -> io::Result<()> {
    enter_tui(terminal.backend_mut())?;
    // Drop input buffered for the viewer (e.g. read ahead by crossterm
    // before it started), so it cannot replay into the TUI (a `q` meant for
    // `less` quitting ci-tui)
    while event::poll(Duration::ZERO).unwrap_or(false) {
        let _ = event::read();
    }
    terminal.clear()?;
    if let Err(message) = outcome.unwrap_or_else(|e| Err(e.to_string())) {
        let label = viewer.label();
        app.set_status_message(StatusKind::Error, format!("{label} failed: {message}"));
    }
    Ok(())
}

/// Install panic hook to restore terminal on panic
fn install_panic_hook() {
    let original_hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        restore_terminal();
        original_hook(panic_info);
    }));
}

/// Start a new check runner and return its handle and event receiver
fn start_runner(
    config: &CiConfig,
    exec_root: &Path,
    checks: Vec<CheckToRun>,
    cancels: &CancelRegistry,
) -> (JoinHandle<Result<()>>, mpsc::Receiver<RunnerEvent>) {
    let (event_tx, event_rx) = mpsc::channel::<RunnerEvent>(RUNNER_CHANNEL_CAPACITY);
    let runner = CheckRunner::new(config.clone(), exec_root).with_cancels(cancels.clone());

    let handle = tokio::spawn(async move { runner.run_checks(checks, event_tx).await });

    (handle, event_rx)
}

#[cfg(debug_assertions)]
fn warn_slow_keyboard(start: std::time::Instant) {
    let elapsed = start.elapsed();
    if elapsed > std::time::Duration::from_millis(1) {
        eprintln!("WARN: Keyboard response took {:?}", elapsed);
    }
}

/// The selected check's id and plain-text log, or the status message why
/// there is none (group header / pre-command row, no output yet)
fn selected_log(app: &App) -> Result<(String, String), &'static str> {
    let check = app
        .selected_check()
        .ok_or("Select a check to use its output")?;
    app.results
        .get(check.id())
        .and_then(|result| external::check_log_text(&check.resolved_command, result))
        .map(|text| (check.id().to_string(), text))
        .ok_or("No output yet for this check")
}

/// Handle 'o' / 'O' key: open the selected check's output in `viewer`
/// (the main loop suspends the TUI for it)
fn handle_open_output(app: &mut App, viewer: Viewer) -> Action {
    match selected_log(app) {
        Ok((check_id, text)) => Action::OpenViewer(ViewerRequest {
            viewer,
            check_id,
            text,
        }),
        Err(message) => {
            app.set_status_message(StatusKind::info(), message);
            Action::Continue
        }
    }
}

/// Handle 'w' key: save the selected check's output to
/// `.ci-tui/logs/<check>.log` under the project root
fn handle_save_log(app: &mut App, tasks: &Tasks) -> Action {
    let (check_id, text) = match selected_log(app) {
        Ok(log) => log,
        Err(message) => {
            app.set_status_message(StatusKind::info(), message);
            return Action::Continue;
        }
    };
    let root = tasks.ctx.project_root.as_path();
    match external::save_log(root, &check_id, &text) {
        Ok(path) => {
            let shown = path.strip_prefix(root).unwrap_or(&path);
            app.set_status_message(
                StatusKind::info(),
                format!("Saved log to {}", shown.display()),
            );
        }
        Err(e) => app.set_status_message(StatusKind::Error, format!("Save log failed: {e}")),
    }
    Action::Continue
}

/// Handle 'r' key: retry selected check with git refresh
fn handle_retry_selected(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.selected_capabilities().can_retry {
        return Action::Continue;
    }
    let Some(check) = app.selected_check() else {
        return Action::Continue;
    };
    let check = check.clone();
    let Some(setup) = claim_setup(app, &check) else {
        return Action::Continue;
    };
    spawn_refreshed_run(app, tasks, check, setup, false);
    Action::Continue
}

/// Re-run `check` like 'r' (its group setup claimed: `setup` runs the
/// pre-commands first). Marks it running now (also blocks a second start),
/// cancellable with 's' (during the refresh too); git refresh runs off the
/// event loop so large repos do not freeze the UI. A user run ('r') also
/// clears fix results; an `auto_only` one (`--watch`) leaves them.
fn spawn_refreshed_run(
    app: &mut App,
    tasks: &mut Tasks,
    check: CheckToRun,
    setup: bool,
    auto_only: bool,
) {
    let previous = app
        .results
        .get(check.id())
        .cloned()
        .unwrap_or_else(|| CheckResult::pending(check.id()));
    let changed_files = app.changed_files.clone();
    let switch = tasks.ctx.cancels.register(check.id());
    if auto_only {
        app.mark_running(check.id());
    } else {
        app.reset_check_for_retry(check.id());
    }
    tasks.spawn(|ctx, tx| async move {
        let run = refresh_and_run(&ctx, &tx, check, previous, changed_files, setup, auto_only);
        // None: not applicable or failed setup, already reported
        if let Some(result) = switch.run(run).await {
            let _ = tx.send(TaskEvent::RetryResult(result)).await;
        }
    });
}

/// Start the `--watch` re-runs queued in `app` ([`App::queue_watch`]) that
/// can start, like 'r' (git refresh, then the check; recorded in the result
/// cache). They run the check as the saves selected it, so a failed refresh
/// runs that one, not the listed one (maybe on-demand / skipped); one the
/// saves left skipped (only deletions matched) then keeps its result. None
/// start while a fix or its verification runs ([`App::fixing`]). A check
/// the runner still owes (pending, queued) stays queued through the
/// runner's run, which this entry does not cancel (a later batch replaces
/// it and takes the running path), until that run finished (then treated
/// like a finished one: the run's command predates the save, so a newly
/// matched file re-runs) or the run ends with it still pending (then
/// started). A running or finished one whose saved files all hash as when
/// its latest run started is dropped (the run saw them, or its own writes,
/// a touch: [`App::own_writes`]); checked after a fix and its verification,
/// so a fix's writes compare against the verification run. A running one
/// is cancelled (once) and stays queued until its result arrives, so that
/// stale result cannot land on the new run. One whose
/// group has no free slot ([`App::group_slot_free`]) or whose pre-commands
/// are busy stays queued. A check this run does not list is dropped: the
/// list holds every check the config can select.
fn start_watch_runs(app: &mut App, tasks: &mut Tasks) {
    if app.fixing() {
        return;
    }
    for mut queued in std::mem::take(&mut app.run.watch_queue) {
        let Some(result) = app.results.get(queued.check.id()) else {
            continue;
        };
        match result.status {
            CheckStatus::Pending if app.run.all_finished => {}
            CheckStatus::Pending | CheckStatus::Queued => {
                queued.runner_owed = true;
                app.run.watch_queue.push(queued);
                continue;
            }
            // Held until the run ended or the owed run finished: its run
            // may not cover the save (compared then) and this entry does
            // not cancel it; a failed pre-command kept the runner from
            // running it, so that run never saw the save
            _ if queued.runner_owed
                && !app.run.all_finished
                && (result.status == CheckStatus::Running || result.not_run) =>
            {
                app.run.watch_queue.push(queued);
                continue;
            }
            _ if !queued.cancel_sent && app.own_writes(&queued) => continue,
            CheckStatus::Running => {
                cancel_once(&mut queued, &tasks.ctx.cancels);
                app.run.watch_queue.push(queued);
                continue;
            }
            _ => {}
        }
        let (group, id) = (
            queued.check.group().to_string(),
            queued.check.id().to_string(),
        );
        let setup = match app.group_slot_free(&group) {
            true => app.claim_group_setup(&group, &id),
            false => GroupSetup::Busy,
        };
        match setup {
            GroupSetup::Busy => app.run.watch_queue.push(queued),
            setup => {
                spawn_refreshed_run(app, tasks, queued.check, setup == GroupSetup::Run, true);
                app.snapshot_saved(&id, &queued.saved);
            }
        }
    }
}

/// Cancel the running check of `queued`, once per queued re-run
fn cancel_once(queued: &mut app::WatchRun, cancels: &CancelRegistry) {
    if !queued.cancel_sent {
        cancels.cancel(queued.check.id());
        queued.cancel_sent = true;
    }
}

/// `msg` may let a queued `--watch` re-run start: a batch, a task event
/// (not an output chunk), or a runner event that frees a check, a group
/// slot or a group setup
fn wakes_watch(msg: &Message) -> bool {
    match msg {
        Message::Watch(_) => true,
        Message::RunnerEvent(event) | Message::Task(TaskEvent::Output(event)) => matches!(
            event,
            RunnerEvent::CheckFinished { .. }
                | RunnerEvent::PreCommandFinished { .. }
                | RunnerEvent::GroupFinished { .. }
                | RunnerEvent::AllFinished
        ),
        Message::Task(_) => true,
        _ => false,
    }
}

/// Checks whose fix passed in `event`, to verify ([`app::FixState::verify`]):
/// a single fix ('x') at its result, fix-all ('X') once done
fn fixes_to_verify(app: &App, event: &TaskEvent) -> Vec<String> {
    if !app.fix.verify {
        return Vec::new();
    }
    let results = match event {
        TaskEvent::FixResult(result) => std::slice::from_ref(result),
        TaskEvent::FixAllDone => &app.fix.all_results,
        _ => return Vec::new(),
    };
    results
        .iter()
        .filter(|r| r.status == CheckStatus::Passed)
        .map(|r| r.check_id.clone())
        .collect()
}

/// Re-run the fixed checks `check_ids` that are not running again: marked
/// running now (the fix result stays shown), run by [`run_verifications`],
/// results recorded like 'r'. No git refresh: a fix does not change which
/// checks apply. The first check of a group whose pre-commands are due runs
/// them for the group; skipped while they are busy ([`claim_setup`]).
fn verify_fixes(app: &mut App, tasks: &mut Tasks, check_ids: Vec<String>) {
    let mut jobs = Vec::new();
    let mut setup_groups = HashSet::new();
    for id in check_ids {
        let finished = app.results.get(&id).is_some_and(|r| r.status.is_finished());
        let check = app.checks.iter().find(|c| c.id() == id);
        let Some(check) = check.filter(|_| finished).cloned() else {
            continue;
        };
        let setup = match setup_groups.contains(check.group()) {
            true => Some(false),
            false => claim_setup(app, &check),
        };
        let Some(setup) = setup else {
            continue;
        };
        if setup {
            setup_groups.insert(check.group().to_string());
        }
        let switch = tasks.ctx.cancels.register(check.id());
        app.mark_verifying(check.id());
        jobs.push((check, setup, switch));
    }
    if !jobs.is_empty() {
        tasks.spawn(|ctx, tx| run_verifications(ctx, tx, jobs));
    }
}

/// [`verify_fixes`] task: one check at a time in `jobs` order, so groups'
/// `parallel: false` / `max_parallel` hold. All are cancellable with 's'
/// from the start (waiting too).
async fn run_verifications(
    ctx: TaskCtx,
    tx: mpsc::Sender<TaskEvent>,
    jobs: Vec<(CheckToRun, bool, CancelSwitch)>,
) {
    let turn = tokio::sync::Semaphore::new(1);
    let no_setup = std::sync::Mutex::new(HashMap::new());
    let mut runs: Vec<_> = jobs
        .into_iter()
        .map(|(check, setup, switch)| {
            Box::pin(verify_one(
                &ctx, &tx, check, setup, switch, &turn, &no_setup,
            ))
        })
        .collect();
    // Join all; first polled in `jobs` order, so queued in that order on the
    // fair `turn`
    std::future::poll_fn(|cx| {
        runs.retain_mut(|run| std::future::Future::poll(run.as_mut(), cx).is_pending());
        match runs.is_empty() {
            true => std::task::Poll::Ready(()),
            false => std::task::Poll::Pending,
        }
    })
    .await;
}

/// One verification of [`run_verifications`]: once it has the `turn`, its
/// group's pre-commands with `setup`, then `check`. When those failed or
/// were cancelled, the group is in `no_setup` with the reason: its later
/// checks fail without running.
async fn verify_one(
    ctx: &TaskCtx,
    tx: &mpsc::Sender<TaskEvent>,
    check: CheckToRun,
    setup: bool,
    switch: CancelSwitch,
    turn: &tokio::sync::Semaphore,
    no_setup: &std::sync::Mutex<HashMap<String, String>>,
) {
    let group = check.group();
    // `Some` while the check is blocked: `Some(None)` until its setup
    // finished (cancelled, if it stays so), else the reason
    let mut blocked = setup.then_some(None);
    let run = async {
        let _turn = turn.acquire().await;
        if let Some(broken) = no_setup.lock().unwrap().get(group) {
            blocked = Some(Some(broken.clone()));
            return None;
        }
        if let Err(failure) = ctx.run_setup(group, setup, tx).await {
            blocked = Some(Some(failure.group_reason()));
            return None;
        }
        blocked = None;
        Some(ctx.run_streaming(&check, &check.resolved_command, tx).await)
    };
    let result = switch.run(run).await;
    let reason = blocked.map(|r| r.unwrap_or_else(|| SetupFailure::cancelled_reason(group)));
    if let Some(reason) = &reason {
        let mut no_setup = no_setup.lock().unwrap();
        no_setup
            .entry(group.to_string())
            .or_insert_with(|| reason.clone());
    }
    let event = match result {
        Some(result) => TaskEvent::RetryResult(result),
        None => {
            let reason = reason.unwrap_or_default();
            TaskEvent::UnrecordedResult(CheckResult::blocked(check.id(), reason))
        }
    };
    let _ = tx.send(event).await;
}

/// Handle 't' key: trigger on-demand test
fn handle_trigger_on_demand(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.selected_capabilities().can_trigger {
        return Action::Continue;
    }
    let Some(check) = app.selected_check() else {
        return Action::Continue;
    };
    let check = check.clone();
    let Some(setup) = claim_setup(app, &check) else {
        return Action::Continue;
    };
    app.mark_running(check.id());
    let command = check.resolved_command.clone();
    tasks.spawn_check(check, command, setup, TaskEvent::RetryResult);
    Action::Continue
}

/// Handle 'A' key: run selected check for all files
fn handle_run_all_files(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.selected_capabilities().can_run_all_files {
        return Action::Continue;
    }
    let Some(check) = app.selected_check() else {
        return Action::Continue;
    };
    let check = check.clone();
    let all_files_cmd = check.get_command_for_all_files();
    let Some(setup) = claim_setup(app, &check) else {
        return Action::Continue;
    };
    app.reset_check_for_retry(check.id());
    app.set_status_message(
        StatusKind::progress_for(check.id()),
        "Running for all files...",
    );
    tasks.spawn_check(check, all_files_cmd, setup, TaskEvent::UnrecordedResult);
    Action::Continue
}

/// Claim the group's pre-commands for a single run of `check`: `Some(true)`
/// runs them first. `None` while the runner is due to run them or they are
/// running (the footer says so): the check must not run before its setup.
fn claim_setup(app: &mut App, check: &CheckToRun) -> Option<bool> {
    match app.claim_group_setup(check.group(), check.id()) {
        GroupSetup::Busy => {
            let group = check.group();
            let text = format!("Pre-commands of group `{group}` pending: try again once they ran");
            app.set_status_message(StatusKind::info(), text);
            None
        }
        setup => Some(setup == GroupSetup::Run),
    }
}

/// Handle 's' key: cancel the selected running check. Its runner or retry
/// task then reports `Cancelled`; other checks keep running.
fn handle_cancel_selected(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.selected_capabilities().can_cancel {
        return Action::Continue;
    }
    if let Some(check) = app.selected_check() {
        tasks.ctx.cancels.cancel(check.id());
    }
    Action::Continue
}

/// Status message for a failed git refresh (`r` / `R` / `--watch`)
fn git_refresh_failed(err: &anyhow::Error) -> String {
    format!("Git refresh failed: {err:#} - retrying with previous file list")
}

/// Handle 'R' key: retry all checks after a git refresh (runs off the event loop)
fn handle_retry_all(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.can_retry_all() {
        return Action::Continue;
    }
    let previous = app.changed_files.clone();
    let base_ref = previous.base_ref.clone();
    app.start_refresh();
    tasks.spawn(|ctx, tx| async move {
        let (changed_files, Selected { checks, warnings }) =
            match ctx.refresh_async(previous, None).await {
                // The reset clears status messages: a git error goes first
                // in the warnings
                Ok(mut refreshed) => {
                    let warnings = &mut refreshed.selected.warnings;
                    warnings.splice(0..0, refreshed.git_error);
                    (refreshed.changed_files, refreshed.selected)
                }
                // Refresh panicked - restart with no changed files
                Err(e) => {
                    let changed_files = ChangedFiles {
                        base_ref,
                        ..Default::default()
                    };
                    let mut selected = ctx.select(&changed_files, None);
                    selected.warnings.insert(0, git_refresh_failed(&e));
                    (changed_files, selected)
                }
            };
        let _ = tx
            .send(TaskEvent::RetryAllReady {
                changed_files,
                checks,
                warnings,
            })
            .await;
    });
    Action::Continue
}

/// Handle 'x' key: run fix for selected check
fn handle_fix_selected(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.selected_capabilities().can_fix {
        return Action::Continue;
    }
    let Some(job) = app.get_selected_fix_command() else {
        return Action::Continue;
    };
    app.start_fix();
    tasks.spawn_fix(job.check, job.command);
    Action::Continue
}

/// Handle 'X' key: run fix for all failed checks
fn handle_fix_all(app: &mut App, tasks: &mut Tasks) -> Action {
    if !app.can_fix_all() {
        return Action::Continue;
    }
    let fix_commands = app.get_all_fix_commands();
    if fix_commands.is_empty() {
        return Action::Continue;
    }
    app.start_fix_all(fix_commands.len());
    tasks.spawn(|ctx, tx| async move {
        for job in fix_commands {
            let result = ctx.run(&job.check, &job.command, &OutputSink::none()).await;
            let _ = tx.send(TaskEvent::FixAllResult(result)).await;
        }
        // Always signal completion, decoupled from per-result send success.
        // Previously completion rode on an is_last flag on the final result;
        // a failed send left fix_all_running=true and disabled r/t/x/X forever.
        let _ = tx.send(TaskEvent::FixAllDone).await;
    });
    Action::Continue
}

/// Handle a key press while the `?` help overlay is shown: `?`/`Esc` close
/// it, j/k/arrows/PgUp/PgDn/Home/End scroll it, everything else is swallowed
/// (no normal action dispatches).
fn handle_help_key_event(app: &mut App, key: KeyEvent) -> Action {
    match key.code {
        KeyCode::Char('?') => app.toggle_help(),
        KeyCode::Esc | KeyCode::Char('q') => app.close_help(),
        KeyCode::Down | KeyCode::Char('j') => app.scroll_help(1),
        KeyCode::Up | KeyCode::Char('k') => app.scroll_help(-1),
        KeyCode::PageDown => app.scroll_help(PAGE_SCROLL_LINES as isize),
        KeyCode::PageUp => app.scroll_help(-(PAGE_SCROLL_LINES as isize)),
        KeyCode::Home => app.scroll_help(isize::MIN),
        KeyCode::End => app.scroll_help(isize::MAX),
        _ => {}
    }
    Action::Continue
}

/// Handle a key press while an output search (`/`) is open, whether still
/// typing or confirmed (highlight visible). While typing, every key is
/// intercepted (characters build the query, Ctrl / Alt ones swallowed
/// untyped, `Enter` confirms, `Backspace` edits, `Esc` cancels). Once
/// confirmed, only `Esc` (clear highlight) is intercepted; anything else
/// returns `None` so the caller falls through to normal handling (list nav,
/// retry, etc. keep acting while a highlight is shown).
fn handle_search_key_event(app: &mut App, key: KeyEvent) -> Option<Action> {
    let typing = app.view.search.as_ref()?.typing;
    if !typing {
        return match key.code {
            KeyCode::Esc => {
                app.cancel_search();
                Some(Action::Continue)
            }
            _ => None,
        };
    }
    match key.code {
        KeyCode::Esc => app.cancel_search(),
        KeyCode::Enter => dashboard::confirm_search(app),
        KeyCode::Backspace => app.search_backspace(),
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            app.search_push(c)
        }
        _ => {}
    }
    Some(Action::Continue)
}

/// Selection/scroll navigation keys: list jump (g/G, n/N, arrows/jk) and
/// output scroll (PageUp/Down, Home/End, J/K, Ctrl-d/u). Returns `false` for
/// anything it doesn't handle, so the caller can fall through to actions.
fn handle_nav_key_event(app: &mut App, key: KeyEvent) -> bool {
    match (key.code, key.modifiers) {
        (KeyCode::Up | KeyCode::Char('k'), _) => app.previous_check(),
        (KeyCode::Down | KeyCode::Char('j'), _) => app.next_check(),
        (KeyCode::Char('g'), KeyModifiers::NONE) => app.select_first(),
        (KeyCode::Char('G'), KeyModifiers::SHIFT) => app.select_last(),
        (KeyCode::Char('n'), KeyModifiers::NONE) => app.select_next_failed(),
        (KeyCode::Char('N'), KeyModifiers::SHIFT) => app.select_prev_failed(),
        (KeyCode::PageUp, _) => app.scroll_up(PAGE_SCROLL_LINES),
        (KeyCode::PageDown, _) => app.scroll_down(PAGE_SCROLL_LINES),
        (KeyCode::Home, _) => app.scroll_to_top(),
        (KeyCode::End, _) => app.scroll_to_bottom(),
        (KeyCode::Char('J'), KeyModifiers::SHIFT) => app.scroll_down(1),
        (KeyCode::Char('K'), KeyModifiers::SHIFT) => app.scroll_up(1),
        (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            app.scroll_down(app.view.output_visible_lines / 2)
        }
        (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            app.scroll_up(app.view.output_visible_lines / 2)
        }
        _ => return false,
    }
    true
}

/// Handle a key event and return the action for the main loop
fn handle_key_event(app: &mut App, key: KeyEvent, tasks: &mut Tasks) -> Action {
    // Ctrl-C quits from anywhere: help overlay and search prompt included
    if (key.code, key.modifiers) == (KeyCode::Char('c'), KeyModifiers::CONTROL) {
        return Action::Quit;
    }
    if app.view.help_visible {
        return handle_help_key_event(app, key);
    }
    if let Some(action) = handle_search_key_event(app, key) {
        return action;
    }
    if handle_nav_key_event(app, key) {
        return Action::Continue;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), _) => Action::Quit,
        (KeyCode::Char('?'), _) => {
            app.toggle_help();
            Action::Continue
        }
        (KeyCode::Char('/'), _) => {
            app.open_search();
            Action::Continue
        }
        (KeyCode::Char('m'), KeyModifiers::NONE) => {
            app.toggle_stats();
            Action::Continue
        }
        (KeyCode::Char('z'), KeyModifiers::NONE) => {
            app.toggle_zoom();
            Action::Continue
        }
        // Search `Esc` is handled earlier; this one leaves zoom
        (KeyCode::Esc, _) => {
            app.leave_zoom();
            Action::Continue
        }
        (KeyCode::Char('f'), _) => {
            app.toggle_failed_filter();
            Action::Continue
        }
        (KeyCode::Char('a'), _) => {
            app.show_all();
            Action::Continue
        }
        // Fold/unfold on a group header; no-op on checks and pre-commands.
        // Enter while typing a search never reaches here (confirms search).
        (KeyCode::Char(' ') | KeyCode::Enter, KeyModifiers::NONE) => {
            app.toggle_selected_group();
            Action::Continue
        }
        (KeyCode::Char('r'), KeyModifiers::NONE) => handle_retry_selected(app, tasks),
        (KeyCode::Char('t'), KeyModifiers::NONE) => handle_trigger_on_demand(app, tasks),
        (KeyCode::Char('s'), KeyModifiers::NONE) => handle_cancel_selected(app, tasks),
        (KeyCode::Char('A'), KeyModifiers::SHIFT) => handle_run_all_files(app, tasks),
        (KeyCode::Char('c'), KeyModifiers::NONE) => {
            if let Some(check) = app.selected_check() {
                copy_to_clipboard(&check.resolved_command);
                app.set_status_message(StatusKind::info(), "Command copied to clipboard");
            }
            Action::Continue
        }
        (KeyCode::Char('e'), KeyModifiers::NONE) => {
            app.toggle_full_command();
            Action::Continue
        }
        (KeyCode::Char('R'), KeyModifiers::SHIFT) => handle_retry_all(app, tasks),
        (KeyCode::Char('x'), KeyModifiers::NONE) => handle_fix_selected(app, tasks),
        (KeyCode::Char('X'), KeyModifiers::SHIFT) => handle_fix_all(app, tasks),
        (KeyCode::Char('o'), KeyModifiers::NONE) => handle_open_output(app, Viewer::Pager),
        (KeyCode::Char('O'), KeyModifiers::SHIFT) => handle_open_output(app, Viewer::Editor),
        (KeyCode::Char('w'), KeyModifiers::NONE) => handle_save_log(app, tasks),
        _ => Action::Continue,
    }
}

/// Handle a mouse event: wheel scroll over the output panel, left-click to
/// select a row (check, pre-command or group header) in the checks list. Anything else (clicks/scroll outside
/// those panels, other buttons) is ignored.
fn handle_mouse_event(app: &mut App, mouse: MouseEvent) -> Action {
    if app.view.help_visible {
        return Action::Continue;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp if app.is_over_output(mouse.column, mouse.row) => {
            app.scroll_up(MOUSE_SCROLL_LINES);
        }
        MouseEventKind::ScrollDown if app.is_over_output(mouse.column, mouse.row) => {
            app.scroll_down(MOUSE_SCROLL_LINES);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            app.select_check_at_position(mouse.column, mouse.row);
        }
        _ => {}
    }
    Action::Continue
}

/// Apply an event from a background task
fn handle_task_event(app: &mut App, event: TaskEvent) -> Action {
    match event {
        TaskEvent::FixResult(result) => app.finish_fix(result),
        TaskEvent::FixAllResult(result) => app.add_fix_all_result(result),
        TaskEvent::FixAllDone => app.finish_fix_all(),
        TaskEvent::CheckRefreshed {
            changed_files,
            check,
        } => app.replace_check(changed_files, *check),
        TaskEvent::CheckNotApplicable(previous) => {
            app.set_retry_result(previous);
            app.set_status_message(
                StatusKind::Error,
                "Check no longer applicable after refresh",
            );
        }
        TaskEvent::GitRefreshFailed(message) => app.set_status_message(StatusKind::Error, message),
        TaskEvent::Output(event) => app.handle_runner_event(event),
        TaskEvent::RetryResult(result) | TaskEvent::UnrecordedResult(result) => {
            let check_id = result.check_id.clone();
            let blocked = result.not_run.then(|| result.clone());
            app.set_retry_result(result);
            app.finish_progress(&check_id);
            if let Some(result) = blocked {
                app.show_blocked_single_run(&result);
            }
        }
        TaskEvent::RetryAllReady {
            changed_files,
            checks,
            warnings,
        } => {
            return Action::RestartRunner {
                new_changed_files: changed_files,
                new_checks: checks,
                warnings,
            }
        }
    }
    Action::Continue
}

/// Records finished checks in the result cache on its own thread, in
/// arrival order: file hashing and the write stay off the event loop.
/// Dropping it waits until every queued result is recorded.
struct Recorder {
    /// Queue; `None` once dropped, ending the thread
    tx: Option<std::sync::mpsc::Sender<(CheckToRun, CheckResult)>>,
    thread: Option<thread::JoinHandle<()>>,
    /// Write error (at most one: the cache is then off)
    errors: std::sync::mpsc::Receiver<io::Error>,
}

impl Recorder {
    fn start(mut cache: ResultCache) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<(CheckToRun, CheckResult)>();
        let (error_tx, errors) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            rx.into_iter()
                .filter_map(|(check, result)| cache.record(&check, &result).err())
                .for_each(|e| drop(error_tx.send(e)));
        });
        Self {
            tx: Some(tx),
            thread: Some(thread),
            errors,
        }
    }

    /// Queue the check result in `msg` (runner, retry or on-demand; not a
    /// run-all-files one), with the check as `app` has it now. A write
    /// error of an earlier result shows in the footer; it never stops the
    /// run.
    fn record(&self, app: &mut App, msg: &Message) {
        if let Ok(e) = self.errors.try_recv() {
            app.set_status_message(StatusKind::Error, format!("Result cache not saved: {e}"));
        }
        let (Message::RunnerEvent(RunnerEvent::CheckFinished { result })
        | Message::Task(TaskEvent::RetryResult(result))) = msg
        else {
            return;
        };
        // Only status, `cached` and `not_run` count: leave the output behind
        let result = CheckResult {
            status: result.status.clone(),
            cached: result.cached,
            not_run: result.not_run,
            ..CheckResult::pending(&result.check_id)
        };
        let check = app.checks.iter().find(|c| c.id() == result.check_id);
        if let (Some(tx), Some(check)) = (&self.tx, check) {
            let _ = tx.send((check.clone(), result));
        }
    }

    /// Stop queueing and wait until every queued result is recorded
    fn flush(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Show checks `cache` finds unchanged since their last pass as cached in
/// `app`; returns the others, for the runner. Only the initial run uses
/// this: retries and on-demand runs always execute.
fn skip_cached(app: &mut App, cache: &ResultCache, checks: Vec<CheckToRun>) -> Vec<CheckToRun> {
    let (cached, runnable) = cache.split_fresh(checks);
    app.mark_cached(cached.iter().map(CheckToRun::id));
    runnable
}

/// Handle a message from the event loop and update app state
/// All state changes go through this function via &mut App
fn handle_message(app: &mut App, msg: Message, tasks: &mut Tasks) -> Action {
    // Any user input during the run cancels the run-end auto-select (only
    // click/scroll mouse events get here: the input thread filters the rest)
    if matches!(msg, Message::KeyPress(_) | Message::Mouse(_)) {
        app.run.user_interacted = true;
    }
    let wakes_watch = wakes_watch(&msg);
    let action = match msg {
        Message::KeyPress(key) => {
            // Keyboard response timing instrumentation
            #[cfg(debug_assertions)]
            let start = std::time::Instant::now();

            // Any key dismisses the status message, then still acts
            // (cleared first so the handler may set a fresh message)
            if app.view.status_message.is_some() {
                app.clear_status_message();
            }

            // Dispatch to key handler
            let action = handle_key_event(app, key, tasks);

            #[cfg(debug_assertions)]
            warn_slow_keyboard(start);

            action
        }
        Message::Resize => {
            app.needs_redraw = true;
            Action::Continue
        }
        Message::Mouse(mouse) => handle_mouse_event(app, mouse),
        Message::RunnerEvent(event) => {
            if let RunnerEvent::PreCommandFinished {
                group,
                name,
                outcome: PreCommandOutcome::Failed { aborts },
                ..
            } = &event
            {
                app.show_setup_failure(group, name, *aborts);
            }
            app.handle_runner_event(event);
            Action::Continue
        }
        Message::SystemStats(stats) => {
            app.update_stats(stats.cpu_usage, stats.mem_used, stats.mem_total);
            Action::Continue
        }
        Message::Task(event) => {
            let fixed = fixes_to_verify(app, &event);
            let action = handle_task_event(app, event);
            verify_fixes(app, tasks, fixed);
            action
        }
        Message::StatusExpired => {
            app.expire_status_message(std::time::Instant::now());
            Action::Continue
        }
        Message::Interrupt => Action::Quit,
        Message::Tick => {
            app.needs_redraw = true;
            Action::Continue
        }
        Message::Watch(batch) => {
            app.queue_watch(batch);
            Action::Continue
        }
    };
    // Queued `--watch` re-runs start once nothing holds them back
    if wakes_watch && !app.run.watch_queue.is_empty() {
        start_watch_runs(app, tasks);
    }
    action
}

/// TUI options from the CLI. Color follows the process-wide
/// switch ([`crate::color::enabled`]) set from `--color` / `--no-color` / `NO_COLOR`.
pub struct TuiOptions {
    /// Active `--only` / `--group` filter, shown in the header
    pub filter_notice: Option<String>,
    /// Start with the CPU/MEM graph panel open (`--stats`; closed by default)
    pub show_stats: bool,
    /// Result cache: skips unchanged checks at start, records finished runs
    pub cache: ResultCache,
    /// Bell + desktop notification when a full run finishes (config
    /// `notify` or `--notify`)
    pub notify: bool,
    /// Quit when the run finishes (`--exit-on-finish`); exit code as for `q`
    pub exit_on_finish: bool,
    /// Re-run a check after its fix ('x' / 'X') passed (off with `--no-verify`)
    pub verify: bool,
    /// Re-run checks affected by file saves (`--watch`)
    pub watch: bool,
}

impl TuiOptions {
    /// From the CLI flags; `notify` from config (`--notify` already merged)
    pub fn new(
        cli: &crate::cli::Cli,
        config: &CiConfig,
        filter_notice: Option<String>,
        cache: ResultCache,
    ) -> Self {
        Self {
            filter_notice,
            show_stats: cli.stats,
            cache,
            notify: config.notify,
            exit_on_finish: cli.exit_on_finish,
            verify: !cli.no_verify,
            watch: cli.watch,
        }
    }
}

/// App state for the TUI on the current branch, with `options` applied;
/// `roots` = (project root, exec root)
fn new_app(
    config: &CiConfig,
    changed_files: ChangedFiles,
    checks: &[CheckToRun],
    (project_root, exec_root): (&Path, &Path),
    options: &TuiOptions,
) -> App {
    let branch_name = current_branch(project_root).unwrap_or_else(|_| "unknown".to_string());
    let mut app = App::new(config.clone(), changed_files, checks.to_vec(), branch_name);
    app.filter_notice = options.filter_notice.clone();
    app.color = crate::color::enabled();
    app.view.stats_visible = options.show_stats;
    app.fix.verify = options.verify;
    app.watching = options.watch;
    // Saved, changed and discovered paths all resolve under the exec root
    app.watch_root = options.watch.then(|| exec_root.to_path_buf());
    app
}

/// The run is over and nothing else changes its outcome: the runner sent
/// `AllFinished` (full runs only: initial, 'R', 'a'; a restart resets it),
/// no retry / on-demand run / fix / 'R' refresh is in flight ([`App::busy`])
/// and no viewer owns the terminal
fn run_settled(app: &App, viewer_open: bool) -> bool {
    app.run.all_finished && !app.busy() && !viewer_open
}

/// Once per run, when it settled: the end-of-run notification to the TUI's
/// terminal if `notify` is on (best effort)
fn report_run_end(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    notify: bool,
    viewer_open: bool,
) {
    if app.run.end_reported || !run_settled(app, viewer_open) {
        return;
    }
    app.run.end_reported = true;
    if notify {
        let message = format!("ci-tui: {}", finished_text(app, &app.count_by_status()));
        let _ = notify::emit(terminal.backend_mut(), &message);
    }
}

/// Process exit code at quit and whether the quit interrupted the run (`q`
/// / Ctrl-C / SIGINT before it settled; stderr then says `Interrupted`):
/// [`App::exit_code`], but [`INTERRUPTED`](crate::exit::INTERRUPTED)
/// instead of a pass when interrupted
fn quit_outcome(app: &App) -> (i32, bool) {
    // Keys (and SIGINT) are off while a viewer runs: never open at quit
    let interrupted = !run_settled(app, false);
    let code = match app.exit_code() {
        crate::exit::SUCCESS if interrupted => crate::exit::INTERRUPTED,
        code => code,
    };
    (code, interrupted)
}

/// `--exit-on-finish` quit due: the run settled (checked each loop turn, so
/// it quits once a viewer exits or in-flight work ends)
fn exit_due(app: &App, exit_on_finish: bool, viewer_open: bool) -> bool {
    exit_on_finish && run_settled(app, viewer_open)
}

/// Run the TUI; returns the process exit code ([`quit_outcome`]: 1 if any check
/// failed, 130 when quit before the run settled).
/// `startup_warnings` (test discovery, docker preflight) are shown in the footer until a
/// keypress, since stderr is hidden behind the alternate screen.
/// `options.filter_notice` (`--only` / `--group`) stays in the header.
///
/// The caller must drop the tokio runtime before exiting: that drops the
/// aborted runner/task futures, whose guards kill still-running commands.
pub async fn run(
    config: CiConfig,
    changed_files: ChangedFiles,
    checks: Vec<CheckToRun>,
    project_root: PathBuf,
    exec_root: PathBuf,
    startup_warnings: Vec<String>,
    options: TuiOptions,
) -> Result<i32> {
    // `--watch` fails here, before the terminal is touched (exit 3)
    let config_arc = Arc::new(config.clone());
    let (_watch, mut watch_rx) = start_watch(options.watch, &config_arc, &exec_root)?;

    // Install panic hook to restore terminal on panic
    install_panic_hook();
    // SIGINT quits like `q`, not while a viewer runs (see `interrupt`)
    let mut interrupts = interrupt::Interrupts::register();

    // Setup terminal; the guard restores it on any early return below
    let (_terminal_guard, mut terminal) = setup_terminal()?;

    let roots = (project_root.as_path(), exec_root.as_path());
    let mut app = new_app(&config, changed_files, &checks, roots, &options);
    app.show_warnings(&startup_warnings);
    let checks = skip_cached(&mut app, &options.cache, checks);

    // Start the runner in background ('s' cancels through `cancels`)
    let cancels = CancelRegistry::default();
    let (mut runner_handle, mut event_rx) = start_runner(&config, &exec_root, checks, &cancels);

    // Spawner for fix/retry/refresh tasks and the receiver for their events
    let keyed = options.cache.keys_checks();
    let ctx = TaskCtx::new(project_root, &exec_root, config_arc, &cancels, keyed);
    let (mut tasks, mut task_rx) = Tasks::new(ctx);
    let recorder = Recorder::start(options.cache);

    // Start background stats worker - runs sysinfo queries without blocking UI
    let (stats_tx, mut stats_rx) = mpsc::channel::<SystemStats>(STATS_CHANNEL_CAPACITY);
    let stats_handle = spawn_stats_worker(stats_tx);

    // Start dedicated OS thread for keyboard input
    // CRITICAL: Using std::thread ensures keyboard events are processed by the OS
    // scheduler even when Tokio is starved of CPU time by Docker containers.
    let (mut keyboard, mut input_rx) = KeyboardThread::start();
    // `o` / `O`: the running viewer (TUI suspended) and its temp dir
    let mut viewer_task: Option<ViewerTask> = None;
    let mut viewer_dir: Option<tempfile::TempDir> = None;
    let mut live_tick = live_timer_tick();

    // Main event loop - uses tokio::select! for event-driven responsiveness
    //
    // Architecture for responsive keyboard handling under high CPU load:
    // 1. biased; ensures keyboard events are checked first (highest priority)
    // 2. Each channel becomes a select! branch - wakes on any event
    // 3. All state transitions go through handle_message with explicit Message enum
    // 4. Render only if state changed (dirty flag)
    // Ends early with `--exit-on-finish` once the run finished (deferred
    // while a viewer runs)
    while !exit_due(&app, options.exit_on_finish, viewer_task.is_some()) {
        // Status message auto-dismiss deadline (disabled branch when None)
        let status_deadline = app.status_message_deadline();

        // Wait for the next event from any channel
        // biased; ensures keyboard is checked first for immediate responsiveness
        let msg = tokio::select! {
            biased;

            // Keyboard (and resize) events have highest priority. Off while
            // a viewer runs: keys the old thread read belong to the viewer.
            Some(event) = input_rx.recv(), if viewer_task.is_none() => match event {
                Event::Key(key) => Message::KeyPress(key),
                Event::Mouse(mouse) => Message::Mouse(mouse),
                _ => Message::Resize,
            },

            // `kill -INT`: quit like `q` (one sent while a viewer runs waits
            // here; the terminal's Ctrl-C there is the viewer's, ignored)
            () = interrupts.recv(), if interrupts.armed() && viewer_task.is_none() => {
                Message::Interrupt
            }

            // Viewer exited: restore the TUI, read keys again, repaint as
            // after a resize (the terminal may have been resized meanwhile)
            outcome = async { (&mut viewer_task.as_mut().expect("guarded").1).await },
                if viewer_task.is_some() =>
            {
                let (viewer, _) = viewer_task.take().expect("guarded");
                finish_viewer(&mut terminal, &mut app, viewer, outcome)?;
                (keyboard, input_rx) = KeyboardThread::start();
                Message::Resize
            }

            // Status message TTL (ahead of busy channels so it cannot starve)
            _ = tokio::time::sleep_until(
                status_deadline.unwrap_or_else(std::time::Instant::now).into()
            ), if status_deadline.is_some() => Message::StatusExpired,

            // Live elapsed timers, only while a check runs
            _ = live_tick.tick(), if app.has_live_timers() => Message::Tick,

            // Runner lifecycle/status events
            Some(event) = event_rx.recv() => Message::RunnerEvent(event),

            // System stats from background worker
            Some(stats) = stats_rx.recv() => Message::SystemStats(stats),

            // Fix / retry / refresh task events
            Some(event) = task_rx.recv() => Message::Task(event),

            // `--watch`: checks affected by saved files
            Some(batch) = watch_rx.recv(), if options.watch => Message::Watch(batch),

            // All channels closed - exit
            else => break,
        };

        // Handle the message and get the action
        recorder.record(&mut app, &msg);
        match handle_message(&mut app, msg, &mut tasks) {
            Action::Quit => break,
            Action::RestartRunner {
                new_changed_files,
                new_checks,
                warnings,
            } => {
                // Abort old runner and background tasks (dropping their
                // futures kills process groups / `docker run` containers),
                // then start fresh. The new channel drops late results from
                // tasks started before the reset.
                runner_handle.abort();
                tasks.set.abort_all();
                (tasks, task_rx) = Tasks::new(tasks.ctx.clone());
                app.reset_for_retry(new_changed_files, new_checks.clone());
                app.show_warnings(&warnings);
                let (new_handle, new_rx) = start_runner(&config, &exec_root, new_checks, &cancels);
                runner_handle = new_handle;
                event_rx = new_rx;
            }
            Action::OpenViewer(request) => match viewer_file(&mut viewer_dir, &request) {
                Ok(path) => {
                    // Stop reading keys (waits out one poll) so they reach
                    // the viewer; restarted when it exits
                    keyboard.stop();
                    viewer_task = Some(start_viewer(&mut terminal, request.viewer, path)?);
                }
                Err(e) => app.set_status_message(StatusKind::Error, format!("Temp file: {e}")),
            },
            Action::Continue => {}
        }
        // Before the `--exit-on-finish` check in the loop condition
        report_run_end(
            &mut terminal,
            &mut app,
            options.notify,
            viewer_task.is_some(),
        );

        // Render if state changed (not while a viewer owns the terminal)
        if app.needs_redraw && viewer_task.is_none() {
            terminal.draw(|f| dashboard::render(&mut app, f))?;
            app.needs_redraw = false;
        }
    }

    // Cleanup - stop the keyboard thread (waits out one poll).
    // Aborted futures kill their commands when dropped: here, or at the
    // latest when main drops the runtime (before process exit).
    keyboard.stop();
    runner_handle.abort();
    tasks.set.abort_all();
    stats_handle.abort();
    let _ = runner_handle.await;
    while tasks.set.join_next().await.is_some() {}

    quit(terminal, &app)
}

/// Last step of every quit (`q`, Ctrl-C, SIGINT, `--exit-on-finish`):
/// restore the terminal, print the summary, plus `Interrupted` on stderr
/// for a quit before the run settled; returns the [`quit_outcome`] code
fn quit(mut terminal: Terminal<CrosstermBackend<io::Stdout>>, app: &App) -> Result<i32> {
    // Restore terminal: use the backend's own stdout handle to ensure
    // LeaveAlternateScreen goes through the same IO path as all TUI writes.
    leave_tui(terminal.backend_mut())?;
    terminal.show_cursor()?;
    // Drop terminal before printing to ensure all backend IO is flushed
    drop(terminal);

    let (code, interrupted) = quit_outcome(app);
    print_summary(app);
    if interrupted {
        crate::color::ceprint!("\nInterrupted\n");
    }
    // Non-zero exit on failure / quit mid-run so `ci-tui && git push` is
    // safe (terminal already restored)
    Ok(code)
}

/// Run outcome line: same wording as the finished dashboard header
fn finished_text(app: &App, counts: &app::StatusCounts) -> String {
    let elapsed = dashboard::format_elapsed(app.elapsed_time());
    dashboard::finished_status_text(counts, &elapsed)
}

/// Print [`quit_summary`] (plain with color off)
fn print_summary(app: &App) {
    println!("{}", crate::color::paint(&quit_summary(app), app.color));
}

/// Final summary: same wording as the dashboard header, colored green (all
/// passed), gray (nothing ran), yellow (some warnings / cancelled / pending) or red (exit code
/// 1: a check or group pre-command failed), then the failed checks' ids in
/// list order (`(allowed)` for [`Severity::Warning`] ones)
fn quit_summary(app: &App) -> String {
    let counts = app.count_by_status();
    let text = finished_text(app, &counts);
    let color = if app.exit_code() != crate::exit::SUCCESS {
        31
    } else if counts.nothing_ran() {
        37
    } else if counts.warnings > 0 || counts.cancelled > 0 || counts.pending > 0 {
        33
    } else {
        32
    };
    let mut out = format!("\n\x1b[{}m{}\x1b[0m", color, text);
    for check in &app.checks {
        let note = match app.results.get(check.id()).map(|r| check.severity(r)) {
            Some(Severity::Error) => "",
            Some(Severity::Warning) => " (allowed)",
            _ => continue,
        };
        out.push_str(&format!("\n  - {}{note}", check.id()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OnFailure;

    fn test_config() -> CiConfig {
        serde_yaml::from_str(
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
    checks:
      php-lint:
        name: PHP syntax check
        command: php-lint {files}
        triggers:
          file_pattern: php
"#,
        )
        .expect("Failed to parse test config")
    }

    /// Build a task spawner for handle_message tests. Both roots point
    /// at a nonexistent path so git operations fail deterministically.
    fn make_test_tasks(config: &CiConfig) -> (Tasks, mpsc::Receiver<TaskEvent>) {
        Tasks::new(TaskCtx {
            project_root: Arc::new(PathBuf::from("/nonexistent-ci-tui-test-path")),
            exec_root: Arc::new(PathBuf::from("/nonexistent-ci-tui-test-path")),
            config: Arc::new(config.clone()),
            cancels: CancelRegistry::default(),
            keyed: false,
        })
    }

    /// Task spawner running commands with `config` in `root`
    fn make_test_tasks_in(config: CiConfig, root: &Path) -> (Tasks, mpsc::Receiver<TaskEvent>) {
        Tasks::new(TaskCtx {
            project_root: Arc::new(root.to_path_buf()),
            exec_root: Arc::new(root.to_path_buf()),
            config: Arc::new(config),
            cancels: CancelRegistry::default(),
            keyed: false,
        })
    }

    fn make_test_app(config: &CiConfig) -> App {
        make_test_app_with_checks(config, vec![])
    }

    fn make_test_app_with_checks(config: &CiConfig, checks: Vec<CheckToRun>) -> App {
        let changed_files = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: "development".to_string(),
            ..Default::default()
        };
        App::new(config.clone(), changed_files, checks, "main".to_string())
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::empty(),
        }
    }

    fn make_test_check(id: &str, group: &str) -> crate::checks::CheckToRun {
        crate::checks::CheckToRun {
            id: id.to_string(),
            group: group.to_string(),
            definition: crate::config::CheckDefinition {
                name: id.to_string(),
                command: format!("{} {{files}}", id),
                service: None,
                fix_command: None,
                triggers: None,
                on_demand: false,
                allow_failure: false,
                env: std::collections::HashMap::new(),
                timeout: None,
                error_pattern: None,
            },
            files: crate::checks::CheckFiles::Files(vec!["src/Foo.php".to_string()]),
            resolved_command: format!("{} src/Foo.php", id),
            resolved_fix_command: None,
            cache_key: None,
            trigger_inputs: Vec::new(),
            selected_from: Default::default(),
        }
    }

    #[tokio::test]
    async fn test_retry_selected_git_failure_sets_status_message() {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Passed;
        let (mut tasks, mut rx) = make_test_tasks(&config); // exec_root does not exist -> git fails

        let action = handle_retry_selected(&mut app, &mut tasks);

        assert!(matches!(action, Action::Continue));
        // Marked running right away; git refresh happens in the background
        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            crate::runner::CheckStatus::Running
        );
        let event = rx.recv().await.expect("refresh task must report");
        assert!(matches!(event, TaskEvent::GitRefreshFailed(_)));
        handle_task_event(&mut app, event);
        assert!(
            app.view.status_message.is_some(),
            "git refresh failure must surface a status message"
        );
    }

    #[tokio::test]
    async fn test_retry_all_refreshes_in_background() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, mut rx) = make_test_tasks(&config);

        let action = handle_retry_all(&mut app, &mut tasks);
        assert!(matches!(action, Action::Continue));

        let event = rx.recv().await.expect("refresh task must report");
        let action = handle_task_event(&mut app, event);
        assert!(matches!(action, Action::RestartRunner { .. }));
    }

    #[tokio::test]
    async fn test_retry_all_git_failure_keeps_file_list_and_says_why() {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.changed_files = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: "main".to_string(),
            ..Default::default()
        };
        let (mut tasks, mut rx) = make_test_tasks(&config); // exec_root does not exist -> git fails

        handle_retry_all(&mut app, &mut tasks);

        let event = rx.recv().await.expect("refresh task must report");
        let TaskEvent::RetryAllReady {
            changed_files,
            checks,
            warnings,
        } = event
        else {
            panic!("expected RetryAllReady, got {:?}", event);
        };
        assert_eq!(changed_files.files, vec!["src/Foo.php".to_string()]);
        assert!(
            checks.iter().any(|c| c.id() == "php-lint"),
            "checks of the previous files still run"
        );
        assert_refresh_failed(&warnings[0]);
    }

    /// `text` is a [`git_refresh_failed`] message
    fn assert_refresh_failed(text: &str) {
        let (prefix, suffix) = (
            "Git refresh failed: ",
            " - retrying with previous file list",
        );
        assert!(text.starts_with(prefix) && text.ends_with(suffix), "{text}");
    }

    fn cli_files() -> ChangedFiles {
        ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: crate::git::CLI_FILES_BASE_REF.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_retry_all_in_files_mode_keeps_file_list() {
        let config = test_config();
        let mut app = App::new(config.clone(), cli_files(), vec![], "main".to_string());
        let (mut tasks, mut rx) = make_test_tasks(&config); // git would fail here

        handle_retry_all(&mut app, &mut tasks);

        let event = rx.recv().await.expect("refresh task must report");
        let TaskEvent::RetryAllReady {
            changed_files,
            checks,
            ..
        } = event
        else {
            panic!("expected RetryAllReady, got {:?}", event);
        };
        assert_eq!(changed_files.files, vec!["src/Foo.php".to_string()]);
        assert_eq!(changed_files.base_ref, crate::git::CLI_FILES_BASE_REF);
        assert_eq!(checks.len(), 1, "php-lint must still match the file");
    }

    /// Git env vars set by hooks (e.g. pre-commit) that redirect git to the
    /// outer repo's index / dir instead of the test's tempdir repo.
    const OUTER_GIT_ENV: [&str; 4] = ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE", "GIT_PREFIX"];

    /// Run `git args` in `dir` with [`OUTER_GIT_ENV`] cleared, panicking on failure.
    fn git(dir: &std::path::Path, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        for var in OUTER_GIT_ENV {
            cmd.env_remove(var);
        }
        let status = cmd
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git must be installed");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn test_refresh_in_staged_mode_rereads_index() {
        // `refresh` runs git with the process env; skip when a hook redirects it
        if OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some()) {
            eprintln!("skipped: outer git env set (running inside a git hook)");
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("Staged.php"), "<?php").unwrap();
        std::fs::write(repo.path().join("Unstaged.php"), "<?php").unwrap();
        git(repo.path(), &["add", "Staged.php"]);
        let (mut tasks, _rx) = make_test_tasks(&test_config());
        tasks.ctx.exec_root = Arc::new(repo.path().to_path_buf());
        let previous = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: crate::git::STAGED_BASE_REF.to_string(),
            ..Default::default()
        };

        let (changed_files, _) = tasks.ctx.refresh(previous, None).ok().unwrap();

        assert_eq!(changed_files.files, vec!["Staged.php".to_string()]);
        assert!(changed_files.is_staged());
    }

    /// Refresh lists from the exec root like main's detection: a config in
    /// `svc/` sees only `svc/` project-relative in docker mode (exec root
    /// `svc`), the whole repo repo-relative in local mode (exec root: repo)
    #[rstest::rstest]
    #[case::docker("svc", &["src/a.php"], &["src/b.php"])]
    #[case::local("", &["other/c.php", "svc/src/a.php"], &["other/c.php", "svc/src/b.php"])]
    fn test_refresh_lists_paths_relative_to_exec_root(
        #[case] exec_dir: &str,
        #[case] changed: &[&str],
        #[case] staged: &[&str],
    ) {
        if OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some()) {
            eprintln!("skipped: outer git env set (running inside a git hook)");
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(dir.join("svc/src")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(dir.join("svc/src/b.php"), "<?php").unwrap();
        git(dir, &["add", "."]);
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(
            dir,
            &[&identity[..], &["commit", "-q", "-m", "base"]].concat(),
        );
        std::fs::write(dir.join("svc/src/a.php"), "<?php").unwrap();
        std::fs::write(dir.join("other/c.php"), "<?php").unwrap();
        let (mut tasks, _rx) = make_test_tasks(&test_config());
        tasks.ctx.exec_root = Arc::new(dir.join(exec_dir));
        let refresh = |base_ref: &str| {
            let previous = ChangedFiles {
                files: vec![],
                base_ref: base_ref.to_string(),
                ..Default::default()
            };
            let (changed_files, _) = tasks.ctx.refresh(previous, None).ok().unwrap();
            changed_files.files
        };

        assert_eq!(refresh("main"), changed);
        std::fs::write(dir.join("svc/src/b.php"), "<?php // staged").unwrap();
        git(dir, &["add", "svc/src/b.php", "other/c.php"]);
        assert_eq!(refresh(crate::git::STAGED_BASE_REF), staged);
    }

    #[tokio::test]
    async fn test_retry_selected_in_files_mode_skips_git() {
        let config = test_config();
        let checks = vec![make_test_check("php-lint", "fast")];
        let mut app = App::new(config.clone(), cli_files(), checks, "main".to_string());
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Passed;
        let (mut tasks, mut rx) = make_test_tasks(&config); // git would fail here

        handle_retry_selected(&mut app, &mut tasks);

        let event = rx.recv().await.expect("refresh task must report");
        assert!(
            matches!(event, TaskEvent::CheckRefreshed { .. }),
            "--files mode must not report a git refresh failure, got {:?}",
            event
        );
    }

    #[test]
    fn test_check_not_applicable_restores_previous_result() {
        let config = test_config();
        let changed_files = ChangedFiles {
            files: vec!["src/Foo.php".to_string()],
            base_ref: "development".to_string(),
            ..Default::default()
        };
        let checks = vec![make_test_check("php-lint", "fast")];
        let mut app = App::new(config, changed_files, checks, "main".to_string());
        let mut previous = CheckResult::pending("php-lint");
        previous.status = crate::runner::CheckStatus::Passed;

        handle_task_event(&mut app, TaskEvent::CheckNotApplicable(previous));

        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            crate::runner::CheckStatus::Passed
        );
        assert!(app.view.status_message.is_some());
    }

    #[tokio::test]
    async fn test_abort_all_stops_spawned_tasks() {
        let config = test_config();
        let (mut tasks, mut rx) = make_test_tasks(&config);
        tasks.spawn(|_, tx| async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let _ = tx.send(TaskEvent::FixAllDone).await;
        });

        tasks.set.abort_all();
        while tasks.set.join_next().await.is_some() {}
        drop(tasks);

        assert!(rx.recv().await.is_none(), "aborted task must not send");
    }

    #[tokio::test]
    async fn test_status_expired_clears_due_message() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        app.set_status_message(StatusKind::info(), "Command copied to clipboard");
        app.view.status_message.as_mut().unwrap().kind = StatusKind::Info {
            expires_at: std::time::Instant::now(),
        };
        handle_message(&mut app, Message::StatusExpired, &mut tasks);
        assert!(app.view.status_message.is_none(), "due message cleared");

        app.set_status_message(StatusKind::info(), "fresh");
        handle_message(&mut app, Message::StatusExpired, &mut tasks);
        assert!(
            app.view.status_message.is_some(),
            "stale wakeup keeps fresh message"
        );
    }

    #[tokio::test]
    async fn test_retry_all_ignores_second_press_while_refreshing() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_retry_all(&mut app, &mut tasks);
        handle_retry_all(&mut app, &mut tasks);

        assert_eq!(
            tasks.set.len(),
            1,
            "second R must not spawn another refresh"
        );
    }

    #[tokio::test]
    async fn test_run_all_files_progress_cleared_only_by_own_result() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        );
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Passed;
        let (mut tasks, _rx) = make_test_tasks(&config);
        assert_eq!(app.selected_check().map(|c| c.id()), Some("php-lint"));

        handle_run_all_files(&mut app, &mut tasks);
        let text = |app: &App| app.view.status_message.as_ref().map(|m| m.text.clone());
        assert_eq!(text(&app).as_deref(), Some("Running for all files..."));

        // Edge case: another check's retry/on-demand result arrives first
        handle_task_event(
            &mut app,
            TaskEvent::RetryResult(CheckResult::pending("phpstan")),
        );
        assert_eq!(
            text(&app).as_deref(),
            Some("Running for all files..."),
            "unrelated result must not clear progress"
        );

        handle_task_event(
            &mut app,
            TaskEvent::RetryResult(CheckResult::pending("php-lint")),
        );
        assert!(app.view.status_message.is_none(), "own result clears it");
    }

    #[test]
    fn test_refresh_progress_survives_retry_result() {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.start_refresh();

        handle_task_event(
            &mut app,
            TaskEvent::RetryResult(CheckResult::pending("php-lint")),
        );

        assert_eq!(
            app.view.status_message.as_ref().map(|m| m.text.as_str()),
            Some("Refreshing changed files...")
        );
    }

    /// `app` with the help overlay open, or a search typing / confirmed
    fn key_mode(app: &mut App, mode: &str) {
        match mode {
            "help" => app.toggle_help(),
            "search_typing" => app.open_search(),
            "search_confirmed" => {
                app.open_search();
                app.view.search.as_mut().unwrap().typing = false;
            }
            _ => unreachable!("{mode}"),
        }
    }

    #[rstest::rstest]
    #[case::help("help")]
    #[case::search_typing("search_typing")]
    #[case::search_confirmed("search_confirmed")]
    fn test_ctrl_c_quits_from_anywhere(#[case] mode: &str) {
        let config = test_config();
        let mut app = make_test_app(&config);
        key_mode(&mut app, mode);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let key = press(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let action = handle_key_event(&mut app, key, &mut tasks);
        assert!(matches!(action, Action::Quit), "Ctrl-C did not quit");
    }

    #[test]
    fn test_q_closes_help_instead_of_quitting() {
        let config = test_config();
        let mut app = make_test_app(&config);
        key_mode(&mut app, "help");
        let (mut tasks, _rx) = make_test_tasks(&config);
        let key = press(KeyCode::Char('q'), KeyModifiers::NONE);
        let action = handle_key_event(&mut app, key, &mut tasks);
        assert!(matches!(action, Action::Continue), "q quit with help open");
        assert!(!app.view.help_visible, "q did not close the help");
    }

    #[test]
    fn test_q_while_typing_a_search_is_text() {
        let config = test_config();
        let mut app = make_test_app(&config);
        key_mode(&mut app, "search_typing");
        let (mut tasks, _rx) = make_test_tasks(&config);
        let key = press(KeyCode::Char('q'), KeyModifiers::NONE);
        let action = handle_key_event(&mut app, key, &mut tasks);
        assert!(matches!(action, Action::Continue));
        assert_eq!(app.view.search.as_ref().unwrap().query, "q");
    }

    /// Open a search, press `keys` in order, return the query typed so far
    fn search_query_after(keys: &[KeyEvent]) -> String {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        key_mode(&mut app, "search_typing");
        for key in keys {
            handle_key_event(&mut app, *key, &mut tasks);
        }
        app.view.search.as_ref().unwrap().query.clone()
    }

    fn chars(text: &str) -> Vec<KeyEvent> {
        text.chars()
            .map(|c| press(KeyCode::Char(c), KeyModifiers::NONE))
            .collect()
    }

    #[test]
    fn test_ctrl_keys_are_not_typed_into_a_search() {
        let mut keys = chars("hel");
        keys.push(press(KeyCode::Char('d'), KeyModifiers::CONTROL));
        keys.push(press(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(search_query_after(&keys), "hel");
    }

    #[test]
    fn test_alt_keys_are_not_typed_into_a_search() {
        let mut keys = chars("hel");
        keys.push(press(KeyCode::Char('x'), KeyModifiers::ALT));
        keys.push(press(
            KeyCode::Char('X'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert_eq!(search_query_after(&keys), "hel");
    }

    #[test]
    fn test_shifted_and_plain_keys_are_typed_into_a_search() {
        let keys = [
            press(KeyCode::Char('H'), KeyModifiers::SHIFT),
            press(KeyCode::Char('q'), KeyModifiers::NONE),
        ];
        assert_eq!(search_query_after(&keys), "Hq");
    }

    #[test]
    fn test_ctrl_key_while_typing_a_search_is_swallowed() {
        let config = test_config();
        let mut app = make_test_app(&config);
        key_mode(&mut app, "search_typing");
        app.view.output_scroll = 5;
        let (mut tasks, _rx) = make_test_tasks(&config);
        let key = press(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let action = handle_key_event(&mut app, key, &mut tasks);
        assert!(matches!(action, Action::Continue));
        let search = app.view.search.as_ref().unwrap();
        assert!(search.typing, "Ctrl-D ended the search typing");
        assert_eq!(search.query, "", "Ctrl-D was typed into the search");
        assert_eq!(app.view.output_scroll, 5, "Ctrl-D scrolled the output");
    }

    #[tokio::test]
    async fn test_quit_key_works_while_status_message_shown() {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.set_status_message(StatusKind::info(), "Command copied to clipboard");
        let (mut tasks, _rx) = make_test_tasks(&config);

        let key = press(KeyCode::Char('q'), KeyModifiers::NONE);
        let action = handle_message(&mut app, Message::KeyPress(key), &mut tasks);

        assert!(
            matches!(action, Action::Quit),
            "q must quit even while a status message is displayed"
        );
    }

    #[tokio::test]
    async fn test_ctrl_c_works_while_status_message_shown() {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.set_status_message(StatusKind::info(), "some message");
        let (mut tasks, _rx) = make_test_tasks(&config);

        let key = press(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let action = handle_message(&mut app, Message::KeyPress(key), &mut tasks);

        assert!(matches!(action, Action::Quit));
    }

    #[tokio::test]
    async fn test_other_key_dismisses_status_message() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        );
        app.set_status_message(StatusKind::info(), "some message");
        let (mut tasks, _rx) = make_test_tasks(&config);

        let key = press(KeyCode::Char('j'), KeyModifiers::NONE);
        let action = handle_message(&mut app, Message::KeyPress(key), &mut tasks);

        assert!(matches!(action, Action::Continue));
        assert!(
            app.view.status_message.is_none(),
            "non-quit key clears the message"
        );
        assert_eq!(
            app.selected_check().map(|c| c.id()),
            Some("phpstan"),
            "key still acts while dismissing the message"
        );
    }

    /// #141: the live timer tick redraws
    #[tokio::test]
    async fn test_tick_redraws() {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.needs_redraw = false;
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_message(&mut app, Message::Tick, &mut tasks);

        assert!(app.needs_redraw);
    }

    /// Spawn a task holding a cancellable registration for `check_id`; it
    /// reports a cancelled result once cancelled
    fn spawn_cancellable(tasks: &mut Tasks, check_id: &'static str) {
        tasks.spawn(move |ctx, tx| async move {
            let run = std::future::pending::<CheckResult>();
            let result = ctx.cancels.register(check_id).run(run).await;
            let _ = tx.send(TaskEvent::RetryResult(result)).await;
        });
    }

    #[tokio::test]
    async fn test_cancel_key_cancels_running_check() {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Running;
        let (mut tasks, mut rx) = make_test_tasks(&config);
        spawn_cancellable(&mut tasks, "php-lint");
        tokio::task::yield_now().await; // let the task register

        let key = press(KeyCode::Char('s'), KeyModifiers::NONE);
        let action = handle_key_event(&mut app, key, &mut tasks);

        assert!(matches!(action, Action::Continue));
        let event = rx.recv().await.expect("cancelled task must report");
        handle_task_event(&mut app, event);
        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            crate::runner::CheckStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn test_cancel_key_ignores_non_running_check() {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Passed;
        let (mut tasks, mut rx) = make_test_tasks(&config);
        spawn_cancellable(&mut tasks, "php-lint");
        tokio::task::yield_now().await;

        let key = press(KeyCode::Char('s'), KeyModifiers::NONE);
        handle_key_event(&mut app, key, &mut tasks);
        tokio::task::yield_now().await;

        assert!(rx.try_recv().is_err(), "non-running check must not cancel");
        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            crate::runner::CheckStatus::Passed
        );
    }

    #[test]
    fn test_handle_key_event_quit() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let action = handle_key_event(
            &mut app,
            press(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(matches!(action, Action::Quit));
    }

    #[test]
    fn test_handle_key_event_toggle_filter() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let action = handle_key_event(
            &mut app,
            press(KeyCode::Char('f'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(matches!(action, Action::Continue));
        assert_eq!(app.view.status_filter, crate::ui::app::StatusFilter::Failed);
    }

    /// Press `code` through the real key handler
    fn press_key(app: &mut App, tasks: &mut Tasks, code: KeyCode) {
        let action = handle_key_event(app, press(code, KeyModifiers::NONE), tasks);
        assert!(matches!(action, Action::Continue));
    }

    /// Two checks, the first with 20 output lines
    fn zoom_app(config: &CiConfig) -> App {
        let checks = vec![
            make_test_check("php-lint", "fast"),
            make_test_check("other", "fast"),
        ];
        let mut app = make_test_app_with_checks(config, checks);
        app.results.get_mut("php-lint").unwrap().output = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app
    }

    #[test]
    fn test_z_toggles_zoom() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        assert!(app.view.output_zoomed, "z zooms");
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        assert!(!app.view.output_zoomed, "z again unzooms");
    }

    #[test]
    fn test_esc_leaves_zoom_and_is_noop_unzoomed() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(!app.view.output_zoomed, "Esc unzoomed stays a no-op");
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(!app.view.output_zoomed, "Esc leaves zoom");
    }

    #[test]
    fn test_esc_order_help_then_search_then_zoom() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        press_key(&mut app, &mut tasks, KeyCode::Char('/'));
        press_key(&mut app, &mut tasks, KeyCode::Char('1'));
        press_key(&mut app, &mut tasks, KeyCode::Enter);
        assert!(app.view.search.is_some());
        app.toggle_help();

        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(!app.view.help_visible, "Esc closes help first");
        assert!(app.view.search.is_some() && app.view.output_zoomed);
        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(app.view.search.is_none(), "then clears the search");
        assert!(app.view.output_zoomed, "and stays zoomed");
        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(!app.view.output_zoomed, "then leaves zoom");
    }

    #[test]
    fn test_z_is_typed_in_search_and_swallowed_by_help() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        press_key(&mut app, &mut tasks, KeyCode::Char('/'));
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        assert_eq!(app.view.search.as_ref().unwrap().query, "z");
        assert!(!app.view.output_zoomed, "typed char, not a toggle");
        press_key(&mut app, &mut tasks, KeyCode::Esc);

        app.toggle_help();
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        assert!(!app.view.output_zoomed, "help swallows z");
    }

    #[test]
    fn test_selection_keys_work_zoomed() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        press_key(&mut app, &mut tasks, KeyCode::Char('z'));
        let before = app.view.selected_check;
        press_key(&mut app, &mut tasks, KeyCode::Char('j'));
        assert_ne!(app.view.selected_check, before);
        assert!(app.view.output_zoomed, "zoom persists across selection");
    }

    /// Guard: Enter still folds a group header while zoomed
    #[test]
    fn test_scroll_keys_use_zoomed_height() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.view.output_zoomed = true;
        app.set_output_visible_lines(10);
        let action = handle_key_event(
            &mut app,
            press(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &mut tasks,
        );
        assert!(matches!(action, Action::Continue));
        assert_eq!(app.view.output_scroll, 5, "half of the zoomed height");
    }

    #[tokio::test]
    async fn test_mouse_wheel_scrolls_zoomed_output() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.view.output_zoomed = true;
        app.set_output_visible_lines(5);
        app.output_area_width = 80;
        app.view.output_area = ratatui::layout::Rect::new(1, 1, 78, 5);
        handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::ScrollDown, 3, 3)),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, MOUSE_SCROLL_LINES);
    }

    /// Draw `app` at `width` x `height`, return the screen text
    fn help_screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| dashboard::render(app, f)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_help_overlay_scrolls_and_keeps_close_hint_at_zoom_sizes() {
        // (width, height, needle for the zoom row inside the popup)
        for (w, h, zoom) in [(40, 8, "zoom output"), (20, 5, "zoom")] {
            let config = test_config();
            let mut app = zoom_app(&config);
            let (mut tasks, _rx) = make_test_tasks(&config);
            app.view.output_zoomed = true;
            app.toggle_help();
            let top = help_screen(&mut app, w, h);
            assert!(top.contains("Esc close"), "{w}x{h} close hint:\n{top}");
            assert!(top.contains("Navigation"), "{w}x{h} starts at top:\n{top}");
            assert!(!top.contains("quit"), "{w}x{h}: quit scrolled out:\n{top}");

            // line-by-line scrolling reaches the zoom row
            let mut seen = false;
            for _ in 0..30 {
                press_key(&mut app, &mut tasks, KeyCode::Char('j'));
                seen |= help_screen(&mut app, w, h).contains(zoom);
            }
            assert!(seen, "{w}x{h}: zoom row never shown");

            press_key(&mut app, &mut tasks, KeyCode::End);
            let end = help_screen(&mut app, w, h);
            assert!(end.contains("quit"), "{w}x{h} End shows quit:\n{end}");
            assert!(end.contains("Esc close"), "{end}");
            for _ in 0..5 {
                press_key(&mut app, &mut tasks, KeyCode::Down);
            }
            assert!(
                help_screen(&mut app, w, h).contains("quit"),
                "clamped at end"
            );

            press_key(&mut app, &mut tasks, KeyCode::PageUp);
            press_key(&mut app, &mut tasks, KeyCode::Home);
            assert!(help_screen(&mut app, w, h).contains("Navigation"));
            press_key(&mut app, &mut tasks, KeyCode::Up);
            assert!(
                help_screen(&mut app, w, h).contains("Navigation"),
                "no underflow"
            );
        }
    }

    #[test]
    fn test_help_scroll_resets_on_reopen_and_other_keys_swallowed() {
        let config = test_config();
        let mut app = zoom_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.view.output_zoomed = true;
        app.toggle_help();
        help_screen(&mut app, 20, 5);
        press_key(&mut app, &mut tasks, KeyCode::End);
        help_screen(&mut app, 20, 5);
        assert!(app.view.help_scroll > 0);

        for code in [KeyCode::Char('z'), KeyCode::Char('f')] {
            let action = handle_key_event(&mut app, press(code, KeyModifiers::NONE), &mut tasks);
            assert!(matches!(action, Action::Continue), "{code:?} swallowed");
        }
        assert!(app.view.help_visible && app.view.output_zoomed);

        press_key(&mut app, &mut tasks, KeyCode::Esc);
        assert!(!app.view.help_visible);
        app.toggle_help();
        assert_eq!(app.view.help_scroll, 0, "reopened at the top");
        assert!(help_screen(&mut app, 20, 5).contains("Navigation"));
    }

    #[test]
    fn test_handle_key_event_unknown_key_continues() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let action = handle_key_event(
            &mut app,
            press(KeyCode::Char('y'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(matches!(action, Action::Continue));
    }

    #[test]
    fn test_handle_message_runner_event_all_finished() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let action = handle_message(
            &mut app,
            Message::RunnerEvent(RunnerEvent::AllFinished),
            &mut tasks,
        );

        assert!(matches!(action, Action::Continue));
        assert!(app.run.all_finished);
    }

    /// Feed `app` through `handle_message`: `check_id` finished with
    /// `status` (if any), then the runner's AllFinished
    fn finish_run(app: &mut App, config: &CiConfig, finished: Option<(&str, CheckStatus)>) {
        let (mut tasks, _rx) = make_test_tasks(config);
        if let Some((id, status)) = finished {
            let result = CheckResult {
                status,
                ..CheckResult::pending(id)
            };
            let msg = Message::RunnerEvent(RunnerEvent::CheckFinished { result });
            handle_message(app, msg, &mut tasks);
        }
        let msg = Message::RunnerEvent(RunnerEvent::AllFinished);
        handle_message(app, msg, &mut tasks);
    }

    #[rstest::rstest]
    #[case::passed(CheckStatus::Passed, crate::exit::SUCCESS)]
    #[case::failed(CheckStatus::Failed, crate::exit::CHECKS_FAILED)]
    #[case::timed_out(CheckStatus::TimedOut, crate::exit::CHECKS_FAILED)]
    fn test_exit_on_finish_exit_code(#[case] status: CheckStatus, #[case] code: i32) {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        finish_run(&mut app, &config, Some(("php-lint", status)));
        assert!(exit_due(&app, true, false));
        assert_eq!(app.exit_code(), code);
    }

    #[test]
    fn test_exit_on_finish_ignores_skipped_and_on_demand() {
        let config = test_config();
        let mut on_demand = make_test_check("behat", "fast");
        on_demand.files = crate::checks::CheckFiles::OnDemand;
        let mut skipped = make_test_check("phpcs", "fast");
        skipped.files = crate::checks::CheckFiles::SkippedNoMatch;
        let mut app = make_test_app_with_checks(&config, vec![on_demand, skipped]);
        finish_run(&mut app, &config, None);
        assert!(exit_due(&app, true, false));
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
    }

    /// [`make_test_check`] marked `allow_failure`
    fn allowed_check(id: &str, group: &str) -> CheckToRun {
        let mut check = make_test_check(id, group);
        check.definition.allow_failure = true;
        check
    }

    #[rstest::rstest]
    #[case::failed(CheckStatus::Failed)]
    #[case::timed_out(CheckStatus::TimedOut)]
    fn test_allowed_failure_exits_0_with_warning(#[case] status: CheckStatus) {
        let config = test_config();
        let checks = vec![
            make_test_check("ok", "fast"),
            allowed_check("php-lint", "fast"),
        ];
        let mut app = make_test_app_with_checks(&config, checks);
        app.results.get_mut("ok").unwrap().status = CheckStatus::Passed;
        finish_run(&mut app, &config, Some(("php-lint", status)));
        assert!(exit_due(&app, true, false));
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
        let text = finished_text(&app, &app.count_by_status());
        assert!(text.starts_with("1/2 passed, 1 warning in "), "{text}");
        let summary = quit_summary(&app);
        assert!(
            summary.starts_with("\n\x1b[33m1/2 passed, 1 warning in "),
            "{summary:?}"
        );
        assert!(summary.ends_with("\n  - php-lint (allowed)"), "{summary:?}");
    }

    #[test]
    fn test_quit_summary_nothing_ran_is_neutral() {
        let config = test_config();
        let mut check = make_test_check("od", "fast");
        check.files = crate::checks::CheckFiles::OnDemand;
        let mut app = make_test_app_with_checks(&config, vec![check]);
        finish_run(&mut app, &config, None);
        let summary = quit_summary(&app);
        assert!(
            summary.starts_with("\n\x1b[37m0 of 1 checks ran (1 on-demand) — see --list"),
            "{summary:?}"
        );
    }

    #[test]
    fn test_finished_text_mixed_failures_and_warnings() {
        let config = test_config();
        let checks = vec![
            make_test_check("ok", "fast"),
            make_test_check("bad", "fast"),
            allowed_check("w1", "fast"),
            allowed_check("w2", "fast"),
        ];
        let mut app = make_test_app_with_checks(&config, checks);
        for (id, status) in [
            ("ok", CheckStatus::Passed),
            ("bad", CheckStatus::Failed),
            ("w1", CheckStatus::Failed),
            ("w2", CheckStatus::TimedOut),
        ] {
            app.results.get_mut(id).unwrap().status = status;
        }
        finish_run(&mut app, &config, None);
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
        let text = finished_text(&app, &app.count_by_status());
        assert!(
            text.starts_with("✗ 1/4 passed, 1 failed, 2 warnings in "),
            "{text}"
        );
        let summary = quit_summary(&app);
        assert!(summary.starts_with("\n\x1b[31m✗ "), "{summary:?}");
        assert!(
            summary.contains("\n  - bad\n") || summary.ends_with("\n  - bad"),
            "{summary:?}"
        );
        assert!(summary.contains("\n  - w2 (allowed)"), "{summary:?}");
    }

    #[test]
    fn test_allowed_check_setup_failed_still_exits_1() {
        // Group pre-command failed, then `r` on the allowed check: its
        // setup-failed result never ran, so it is a real failure
        let config = setup_config();
        let mut app = make_test_app_with_checks(&config, vec![allowed_check("lint", "db")]);
        app.handle_runner_event(RunnerEvent::PreCommandFinished {
            group: "db".to_string(),
            name: "seed".to_string(),
            outcome: PreCommandOutcome::Failed { aborts: true },
            output: String::new(),
            duration_ms: 1,
        });
        finish_run(&mut app, &config, None);
        app.reset_check_for_retry("lint");
        let result = CheckResult::blocked("lint", DB_FAILED);
        handle_task_event(&mut app, TaskEvent::UnrecordedResult(result));
        let counts = app.count_by_status();
        assert_eq!((counts.failed, counts.warnings), (1, 0));
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
        let summary = quit_summary(&app);
        assert!(
            summary.starts_with("\n\x1b[31m✗ 0/1 passed, 1 failed"),
            "{summary:?}"
        );
        assert!(summary.ends_with("\n  - lint"), "{summary:?}");
    }

    #[test]
    fn test_exit_on_finish_fails_when_group_setup_failed() {
        // A failed group pre-command stops the group: the runner reports its
        // checks as not run
        let config = setup_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("lint", "db")]);
        app.handle_runner_event(RunnerEvent::PreCommandFinished {
            group: "db".to_string(),
            name: "seed".to_string(),
            outcome: PreCommandOutcome::Failed { aborts: true },
            output: String::new(),
            duration_ms: 1,
        });
        let result = CheckResult::blocked("lint", DB_FAILED);
        app.handle_runner_event(RunnerEvent::CheckFinished { result });
        finish_run(&mut app, &config, None);
        assert!(exit_due(&app, true, false));
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
        let text = finished_text(&app, &app.count_by_status());
        assert!(text.starts_with("✗ 0/1 passed, 1 failed in "), "{text}");
    }

    #[rstest::rstest]
    #[case::finished(true, true, false, true)]
    #[case::flag_off(true, false, false, false)]
    #[case::viewer_open(true, true, true, false)]
    #[case::not_finished(false, true, false, false)]
    fn test_exit_due(
        #[case] all_finished: bool,
        #[case] exit_on_finish: bool,
        #[case] viewer_open: bool,
        #[case] expected: bool,
    ) {
        let mut app = make_test_app(&test_config());
        app.run.all_finished = all_finished;
        assert_eq!(exit_due(&app, exit_on_finish, viewer_open), expected);
    }

    #[rstest::rstest]
    #[case::retry_running(CheckStatus::Running)]
    #[case::waiting_for_setup(CheckStatus::Queued)]
    fn test_exit_due_waits_for_single_run(#[case] status: CheckStatus) {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        finish_run(&mut app, &config, Some(("php-lint", CheckStatus::Failed)));
        app.results.get_mut("php-lint").unwrap().status = status;
        assert!(!exit_due(&app, true, false));
    }

    #[test]
    fn test_exit_due_waits_for_fix_and_refresh() {
        let mut app = make_test_app(&test_config());
        app.run.all_finished = true;
        app.fix.running = true;
        assert!(!exit_due(&app, true, false), "fix in flight");
        app.fix.running = false;
        app.fix.all_running = true;
        assert!(!exit_due(&app, true, false), "fix all in flight");
        app.fix.all_running = false;
        app.run.refresh_pending = true;
        assert!(!exit_due(&app, true, false), "'R' refresh replaces the run");
    }

    #[rstest::rstest]
    #[case::plain(false)]
    #[case::help_open(true)]
    fn test_sigint_message_quits_like_q(#[case] help_visible: bool) {
        let config = test_config();
        let mut app = make_test_app(&config);
        app.view.help_visible = help_visible;
        let (mut tasks, _rx) = make_test_tasks(&config);
        let action = handle_message(&mut app, Message::Interrupt, &mut tasks);
        assert!(matches!(action, Action::Quit), "SIGINT did not quit");
    }

    /// App with one check `lint` in `status`; the runner sent `AllFinished`
    /// if `all_finished`
    fn quit_app(status: CheckStatus, all_finished: bool) -> App {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("lint", "fast")]);
        app.results.get_mut("lint").unwrap().status = status;
        app.run.all_finished = all_finished;
        app
    }

    #[rstest::rstest]
    #[case::settled_passed(CheckStatus::Passed, true, (crate::exit::SUCCESS, false))]
    #[case::settled_failed(CheckStatus::Failed, true, (crate::exit::CHECKS_FAILED, false))]
    #[case::settled_cancelled(CheckStatus::Cancelled, true, (crate::exit::SUCCESS, false))]
    #[case::pending(CheckStatus::Pending, false, (crate::exit::INTERRUPTED, true))]
    #[case::retry_running(CheckStatus::Running, true, (crate::exit::INTERRUPTED, true))]
    #[case::failed_unsettled(CheckStatus::Failed, false, (crate::exit::CHECKS_FAILED, true))]
    fn test_quit_outcome(
        #[case] status: CheckStatus,
        #[case] all_finished: bool,
        #[case] outcome: (i32, bool),
    ) {
        assert_eq!(quit_outcome(&quit_app(status, all_finished)), outcome);
    }

    #[test]
    fn test_quit_outcome_allowed_failure_unsettled() {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![allowed_check("lint", "fast")]);
        app.results.get_mut("lint").unwrap().status = CheckStatus::Failed;
        assert_eq!(quit_outcome(&app), (crate::exit::INTERRUPTED, true));
    }

    #[test]
    fn test_finished_text_total_excludes_skipped_and_on_demand() {
        let config = test_config();
        let mut on_demand = make_test_check("behat", "fast");
        on_demand.files = crate::checks::CheckFiles::OnDemand;
        let mut skipped = make_test_check("phpcs", "fast");
        skipped.files = crate::checks::CheckFiles::SkippedNoMatch;
        let checks = vec![make_test_check("php-lint", "fast"), on_demand, skipped];
        let mut app = make_test_app_with_checks(&config, checks);
        finish_run(&mut app, &config, Some(("php-lint", CheckStatus::Passed)));
        let text = finished_text(&app, &app.count_by_status());
        assert!(text.starts_with("✓ All 1 checks passed in "), "{text}");
        assert!(text.ends_with(" (1 skipped, 1 on-demand)"), "{text}");
    }

    #[test]
    fn test_handle_message_retry_result_stored() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let result = CheckResult {
            status: crate::runner::CheckStatus::Passed,
            output: "OK".to_string(),
            duration_ms: 42,
            ..CheckResult::pending("php-lint")
        };

        handle_message(
            &mut app,
            Message::Task(TaskEvent::RetryResult(result)),
            &mut tasks,
        );

        assert_eq!(
            app.results.get("php-lint").map(|r| r.status.clone()),
            Some(crate::runner::CheckStatus::Passed)
        );
    }

    /// Tempdir holding `src/Foo.php` (the test checks' file), with a result
    /// cache file at `cache_file` in it
    fn cache_in_tempdir(cache_file: &str) -> (tempfile::TempDir, ResultCache) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/Foo.php"), "<?php").unwrap();
        let cache = ResultCache::at(dir.path().join(cache_file), true);
        (dir, cache)
    }

    /// `make_test_check` keyed from the files under `root`
    fn keyed_check(config: &CiConfig, id: &str, root: &Path) -> CheckToRun {
        let mut check = make_test_check(id, "fast");
        let changed = make_test_app(config).changed_files;
        let checks = std::slice::from_mut(&mut check);
        crate::cache::stamp_keys(checks, config, &changed, root);
        assert!(check.cache_key.is_some());
        check
    }

    fn with_status(id: &str, status: CheckStatus) -> CheckResult {
        CheckResult {
            status,
            ..CheckResult::pending(id)
        }
    }

    fn finished(id: &str, status: CheckStatus) -> Message {
        let result = with_status(id, status);
        Message::RunnerEvent(RunnerEvent::CheckFinished { result })
    }

    #[test]
    fn test_skip_cached_marks_fresh_checks_and_runs_the_rest() {
        let config = test_config();
        let (dir, mut cache) = cache_in_tempdir("results.json");
        let lint = keyed_check(&config, "php-lint", dir.path());
        let unit = keyed_check(&config, "phpunit", dir.path());
        let mut app = make_test_app_with_checks(&config, vec![lint.clone(), unit.clone()]);
        let pass = with_status("php-lint", CheckStatus::Passed);
        cache.record(&lint, &pass).unwrap();

        let runnable = skip_cached(&mut app, &cache, vec![lint, unit]);

        let ids: Vec<&str> = runnable.iter().map(CheckToRun::id).collect();
        assert_eq!(ids, ["phpunit"]);
        assert!(app.results["php-lint"].cached);
        assert!(!app.results["phpunit"].cached);
    }

    #[test]
    fn test_recorder_records_runner_and_retry_results_not_all_files_runs() {
        let config = test_config();
        let (dir, cache) = cache_in_tempdir("results.json");
        let lint = keyed_check(&config, "php-lint", dir.path());
        let unit = keyed_check(&config, "phpunit", dir.path());
        let mut app = make_test_app_with_checks(&config, vec![lint.clone(), unit.clone()]);
        let recorder = Recorder::start(cache);

        recorder.record(&mut app, &finished("php-lint", CheckStatus::Passed));
        recorder.record(&mut app, &finished("phpunit", CheckStatus::Passed));
        let retry_failed = with_status("phpunit", CheckStatus::Failed);
        recorder.record(
            &mut app,
            &Message::Task(TaskEvent::RetryResult(retry_failed)),
        );
        let all_files = with_status("phpunit", CheckStatus::Passed);
        recorder.record(
            &mut app,
            &Message::Task(TaskEvent::UnrecordedResult(all_files)),
        );
        drop(recorder);

        let reopened = ResultCache::at(dir.path().join("results.json"), true);
        assert!(reopened.is_fresh(&lint), "runner pass recorded");
        assert!(
            !reopened.is_fresh(&unit),
            "retry failure dropped it; the all-files pass is not stored"
        );
    }

    /// #152: a runner result for a check a failed pre-command blocked
    /// (`not_run`) leaves the cached pass of its inputs alone
    #[test]
    fn test_recorder_ignores_not_run_results() {
        let config = test_config();
        let (dir, mut cache) = cache_in_tempdir("results.json");
        let lint = keyed_check(&config, "php-lint", dir.path());
        cache
            .record(&lint, &with_status("php-lint", CheckStatus::Passed))
            .unwrap();
        let mut app = make_test_app_with_checks(&config, vec![lint.clone()]);
        let recorder = Recorder::start(cache);

        let blocked = CheckResult {
            not_run: true,
            ..with_status("php-lint", CheckStatus::Failed)
        };
        let msg = Message::RunnerEvent(RunnerEvent::CheckFinished { result: blocked });
        recorder.record(&mut app, &msg);
        drop(recorder);

        let reopened = ResultCache::at(dir.path().join("results.json"), true);
        assert!(reopened.is_fresh(&lint), "blocked result dropped the pass");
    }

    #[test]
    fn test_recorder_write_error_sets_status_message() {
        let config = test_config();
        let (dir, cache) = cache_in_tempdir("ci-tui/results.json");
        std::fs::write(dir.path().join("ci-tui"), "").unwrap();
        let lint = keyed_check(&config, "php-lint", dir.path());
        let mut app = make_test_app_with_checks(&config, vec![lint]);
        let mut recorder = Recorder::start(cache);

        recorder.record(&mut app, &finished("php-lint", CheckStatus::Passed));
        // Wait for the write, then any message shows its error
        recorder.flush();
        recorder.record(&mut app, &Message::Task(TaskEvent::FixAllDone));

        let message = app.view.status_message.as_ref().expect("status message");
        assert!(message.text.contains("Result cache"), "{}", message.text);
    }

    /// Edge case: local-mode group `db` whose `seed` pre-command creates the
    /// `seeded` file that check `lint` needs
    fn setup_config() -> CiConfig {
        setup_config_with("echo seeded > seeded")
    }

    /// [`setup_config`] with `seed` running `command`
    fn setup_config_with(command: &str) -> CiConfig {
        let yaml = r#"
version: 2
runner: local
local: { shell: sh }
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns: {}
checks:
  db:
    pre_commands:
      - { name: seed, command: "SEED" }
    checks:
      lint: { name: Lint, command: "test -e seeded" }
"#;
        serde_yaml::from_str(&yaml.replace("SEED", command)).unwrap()
    }

    #[test]
    fn test_group_setup_claimed_by_one_run_until_its_result() {
        let config = setup_config();
        let checks = vec![make_test_check("lint", "db"), make_test_check("unit", "db")];
        let mut app = make_test_app_with_checks(&config, checks);
        assert_eq!(
            app.claim_group_setup("db", "lint"),
            GroupSetup::Busy,
            "pending checks: the runner runs the pre-commands"
        );
        app.mark_cached(["lint", "unit"]);
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Skipped);
        assert_eq!(app.claim_group_setup("db", "lint"), GroupSetup::Run);
        assert_eq!(
            app.claim_group_setup("db", "unit"),
            GroupSetup::Busy,
            "lint's run owns them"
        );

        // Cancelled mid-setup: claim and running row released
        let (group, name) = ("db".to_string(), "seed".to_string());
        let started = RunnerEvent::PreCommandStarted {
            group: group.clone(),
            name: name.clone(),
        };
        app.handle_runner_event(started);
        app.set_retry_result(CheckResult::cancelled("lint"));
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Skipped);
        assert_eq!(app.run.current_pre_command, None);
        assert_eq!(app.claim_group_setup("db", "unit"), GroupSetup::Run);

        let finished = RunnerEvent::PreCommandFinished {
            group,
            name,
            outcome: PreCommandOutcome::Passed,
            output: String::new(),
            duration_ms: 1,
        };
        app.handle_runner_event(finished);
        app.set_retry_result(with_status("unit", CheckStatus::Passed));
        assert_eq!(app.claim_group_setup("db", "lint"), GroupSetup::Ready);
    }

    /// 'r' on a cached check while the runner still owes its group's
    /// pre-commands (a sibling is pending) does not start it
    #[test]
    fn test_retry_waits_for_group_setup_the_runner_owes() {
        let config = setup_config();
        let checks = vec![make_test_check("unit", "db"), make_test_check("lint", "db")];
        let mut app = make_test_app_with_checks(&config, checks);
        app.mark_cached(["lint"]);
        app.select_last();
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_retry_selected(&mut app, &mut tasks);

        let pre_command = &app.pre_commands[0];
        assert_eq!(
            pre_command.status,
            app::PreCommandStatus::Pending,
            "runner-owed"
        );
        assert!(app.results["lint"].cached, "not started");
        assert!(tasks.set.is_empty());
        let message = app.view.status_message.as_ref().expect("status message");
        assert!(message.text.contains("pending"), "{}", message.text);
    }

    /// 'r' on the cached `lint` of [`setup_config_with`] `seed` (group setup
    /// never ran), in a tempdir: the app after the task's final result,
    /// whether that result is one the result cache records, and whether the
    /// check's live timer started after the setup passed
    async fn retry_cached_lint(seed: &str) -> (App, bool, bool) {
        retry_cached_lint_in(setup_config_with(seed)).await
    }

    /// [`retry_cached_lint`] with `config`
    async fn retry_cached_lint_in(config: CiConfig) -> (App, bool, bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut check = make_test_check("lint", "db");
        check.resolved_command = "test -e seeded".to_string();
        let mut app = make_test_app_with_checks(&config, vec![check]);
        app.mark_cached(["lint"]);
        app.select_last();
        let (mut tasks, mut rx) = Tasks::new(TaskCtx {
            project_root: Arc::new(dir.path().to_path_buf()),
            exec_root: Arc::new(dir.path().to_path_buf()),
            config: Arc::new(config),
            cancels: CancelRegistry::default(),
            keyed: false,
        });

        handle_retry_selected(&mut app, &mut tasks);
        let mut timed_after_setup = false;
        let mut started = false;
        loop {
            let event = rx.recv().await.expect("task event");
            let recorded = match &event {
                TaskEvent::RetryResult(_) => Some(true),
                TaskEvent::UnrecordedResult(_) => Some(false),
                _ => None,
            };
            let starts = matches!(&event, TaskEvent::Output(RunnerEvent::CheckStarted { .. }));
            if !started {
                assert!(app.results["lint"].live_since().is_none(), "timed early");
            }
            handle_task_event(&mut app, event);
            if starts {
                started = true;
                timed_after_setup = app.pre_commands[0].status == app::PreCommandStatus::Passed
                    && app.results["lint"].live_since().is_some();
            }
            if let Some(recorded) = recorded {
                return (app, recorded, timed_after_setup);
            }
        }
    }

    /// 'r' on a cached check whose group was skipped runs the group's
    /// pre-commands first
    #[tokio::test]
    async fn test_retry_runs_group_setup_that_never_ran() {
        let (app, recorded, timed_after_setup) = retry_cached_lint("echo seeded > seeded").await;

        assert!(recorded);
        assert!(timed_after_setup, "#141: live timer excludes the setup");
        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Passed);
    }

    /// A failed group setup fails the check without it running: not
    /// recorded, so its cached pass stays; the next run retries the setup
    #[tokio::test]
    async fn test_failed_group_setup_is_not_recorded() {
        let (app, recorded, _) = retry_cached_lint("exit 1").await;

        assert!(!recorded);
        assert_eq!(app.results["lint"].status, CheckStatus::Failed);
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Failed);
        assert_eq!(app.group_setup("db"), GroupSetup::Run);
    }

    /// [`setup_config_with`] `command` whose `seed` has `on_failure: policy`
    fn setup_config_policy(command: &str, policy: OnFailure) -> CiConfig {
        let mut config = setup_config_with(command);
        let group = config.checks.get_mut("db").unwrap();
        group.pre_commands[0].on_failure = policy;
        config
    }

    /// #152: a single run's `continue` setup failure does not block it
    #[tokio::test]
    async fn test_single_run_setup_continue_failure_runs_check() {
        let config = setup_config_policy("echo seeded > seeded; exit 1", OnFailure::Continue);
        let (app, recorded, _) = retry_cached_lint_in(config).await;

        assert!(recorded);
        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Ignored);
        assert_eq!(app.group_setup("db"), GroupSetup::Ready, "settled");
    }

    /// #152: a single run's blocking setup failure names the pre-command
    #[rstest::rstest]
    #[case::abort(OnFailure::Abort)]
    #[case::skip_group(OnFailure::SkipGroup)]
    #[tokio::test]
    async fn test_single_run_setup_failure_names_pre_command(#[case] policy: OnFailure) {
        let (app, recorded, _) = retry_cached_lint_in(setup_config_policy("exit 1", policy)).await;

        assert!(!recorded);
        let result = &app.results["lint"];
        assert_eq!(result.status, CheckStatus::Failed);
        assert!(result.not_run);
        assert_eq!(result.output, DB_FAILED);
        let message = app.view.status_message.as_ref().expect("footer");
        assert_eq!(
            message.text,
            "Pre-command `seed` (db) failed: check not run"
        );
    }

    /// [`setup_config_policy`] plus pre-command `warm` in `db` and group
    /// `later` (pre-command `prep`; check `unit`): every command but `seed`
    /// passes
    fn two_group_config(seed: &str, policy: OnFailure) -> CiConfig {
        let mut config = setup_config_policy(seed, policy);
        let warm = serde_yaml::from_str("{ name: warm, command: 'true' }").unwrap();
        config.checks["db"].pre_commands.push(warm);
        let later = "{ pre_commands: [{ name: prep, command: 'true' }], \
                     checks: { unit: { name: Unit, command: 'true' } } }";
        let later = serde_yaml::from_str(later).unwrap();
        config.checks.insert("later".to_string(), later);
        config
    }

    /// A full run of [`two_group_config`] through the real runner (`lint`
    /// allowed to fail when `allow_lint`), every event fed to a fresh app
    /// through `handle_message`
    async fn full_run(config: CiConfig, allow_lint: bool) -> App {
        full_run_with(config, allow_lint, "true").await
    }

    /// [`full_run`] with `lint` running `lint_cmd`
    async fn full_run_with(config: CiConfig, allow_lint: bool, lint_cmd: &str) -> App {
        let mut lint = make_test_check("lint", "db");
        lint.definition.allow_failure = allow_lint;
        lint.resolved_command = lint_cmd.to_string();
        let mut unit = make_test_check("unit", "later");
        unit.resolved_command = "true".to_string();
        let checks = vec![lint, unit];
        let mut app = make_test_app_with_checks(&config, checks.clone());
        let (mut tasks, _rx) = make_test_tasks(&config);
        let dir = tempfile::tempdir().unwrap();
        let runner = CheckRunner::new(config, dir.path());
        let (tx, mut rx) = mpsc::channel(100);
        let run = async move { runner.run_checks(checks, tx).await.unwrap() };
        let feed = async {
            while let Some(event) = rx.recv().await {
                handle_message(&mut app, Message::RunnerEvent(event), &mut tasks);
            }
        };
        tokio::join!(run, feed);
        app
    }

    fn row<'a>(app: &'a App, name: &str) -> &'a app::PreCommandState {
        app.pre_commands.iter().find(|p| p.name == name).unwrap()
    }

    const DB_FAILED: &str = "Not run: pre-command `seed` of group `db` failed";
    const ABORTED: &str = "Not run: run aborted by failed pre-command `seed` of group `db`";

    /// #152 abort: blocked checks fail with the reason, rows not run are
    /// skipped with it, the footer says the run aborted
    #[tokio::test]
    async fn test_abort_shows_blocked_checks_failed_and_rows_skipped() {
        let app = full_run(two_group_config("exit 1", OnFailure::Abort), false).await;

        assert_eq!(app.results["lint"].status, CheckStatus::Failed);
        assert_eq!(app.results["lint"].output, DB_FAILED);
        assert_eq!(app.results["unit"].status, CheckStatus::Failed);
        assert_eq!(app.results["unit"].output, ABORTED);
        let counts = app.count_by_status();
        assert_eq!((counts.failed, counts.pending), (2, 0));
        let text = finished_text(&app, &counts);
        assert!(text.starts_with("✗ 0/2 passed, 2 failed in "), "{text}");
        assert_eq!(row(&app, "seed").status, app::PreCommandStatus::Failed);
        for (name, reason) in [("warm", DB_FAILED), ("prep", ABORTED)] {
            assert_eq!(row(&app, name).status, app::PreCommandStatus::Skipped);
            assert_eq!(row(&app, name).output, reason);
        }
        let message = app.view.status_message.as_ref().expect("footer");
        assert_eq!(message.text, "Pre-command `seed` (db) failed: run aborted");
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
    }

    /// #152: after an abort, a single run of a later group's check runs its
    /// skipped setup first (guard: unchanged)
    #[tokio::test]
    async fn test_abort_then_retry_of_later_group_runs_its_setup() {
        let mut app = full_run(two_group_config("exit 1", OnFailure::Abort), false).await;
        assert_eq!(app.claim_group_setup("later", "unit"), GroupSetup::Run);
    }

    /// #152: a blocked `allow_failure` check is a real failure
    #[tokio::test]
    async fn test_blocked_allowed_check_counts_failed() {
        let app = full_run(two_group_config("exit 1", OnFailure::SkipGroup), true).await;

        let counts = app.count_by_status();
        assert_eq!((counts.failed, counts.warnings), (1, 0));
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
    }

    /// #152 skip_group: the group's check fails with the reason, the later
    /// group runs, the footer says the group was skipped
    #[tokio::test]
    async fn test_skip_group_runs_later_group() {
        let app = full_run(two_group_config("exit 1", OnFailure::SkipGroup), false).await;

        assert_eq!(app.results["lint"].output, DB_FAILED);
        assert_eq!(app.results["unit"].status, CheckStatus::Passed);
        assert_eq!(row(&app, "warm").status, app::PreCommandStatus::Skipped);
        assert_eq!(row(&app, "prep").status, app::PreCommandStatus::Passed);
        let message = app.view.status_message.as_ref().expect("footer");
        assert_eq!(
            message.text,
            "Pre-command `seed` (db) failed: group skipped"
        );
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
    }

    /// [`two_group_config`] (setup passes) with `db` set to
    /// `stop_on_failure: true`
    fn stop_config() -> CiConfig {
        let mut config = two_group_config("true", OnFailure::Abort);
        config.checks["db"].stop_on_failure = true;
        config
    }

    const STOPPED: &str =
        "Not run: run stopped by failed check `lint` of group `db` (stop_on_failure)";

    /// #245: a failed check of a `stop_on_failure` group blocks later
    /// groups (rows not run skipped), the footer says the run stopped
    #[tokio::test]
    async fn test_stop_on_failure_blocks_later_groups() {
        let app = full_run_with(stop_config(), false, "exit 1").await;

        assert_eq!(app.results["lint"].status, CheckStatus::Failed);
        assert!(!app.results["lint"].not_run);
        assert_eq!(app.results["unit"].status, CheckStatus::Failed);
        assert!(app.results["unit"].not_run);
        assert_eq!(app.results["unit"].output, STOPPED);
        assert_eq!(row(&app, "prep").status, app::PreCommandStatus::Skipped);
        assert_eq!(row(&app, "prep").output, STOPPED);
        let message = app.view.status_message.as_ref().expect("footer");
        assert_eq!(message.text, "Check `lint` (db) failed: run stopped");
        assert_eq!(message.kind, StatusKind::Error);
        assert_eq!(app.exit_code(), crate::exit::CHECKS_FAILED);
    }

    /// #245: an allowed failure does not stop the run (guard)
    #[tokio::test]
    async fn test_stop_on_failure_ignores_allowed_failure() {
        let app = full_run_with(stop_config(), true, "exit 1").await;

        assert_eq!(app.results["unit"].status, CheckStatus::Passed);
        assert!(app.view.status_message.is_none());
    }

    /// #245: a single run ('r') of a failing check in a `stop_on_failure`
    /// group blocks nothing (guard: only full runs stop)
    #[tokio::test]
    async fn test_stop_on_failure_single_run_blocks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut lint = make_test_check("lint", "db");
        lint.resolved_command = "exit 1".to_string();
        let checks = vec![lint, make_test_check("unit", "later")];
        let mut app = make_test_app_with_checks(&stop_config(), checks);
        app.mark_cached(["lint", "unit"]);
        // Past the `db` header and its pre-command rows `seed`, `warm`
        app.select_first();
        for _ in 0..3 {
            app.next_check();
        }
        assert_eq!(app.selected_check().map(CheckToRun::id), Some("lint"));
        let (mut tasks, mut rx) = make_test_tasks_in(stop_config(), dir.path());

        handle_retry_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;

        assert_eq!(app.results["lint"].status, CheckStatus::Failed);
        assert_eq!(app.results["unit"].status, CheckStatus::Passed);
        assert!(app.results["unit"].cached, "unit untouched");
        assert_ne!(row(&app, "prep").output, STOPPED);
        let footer = app.view.status_message.as_ref().map(|m| m.text.clone());
        assert!(!footer.unwrap_or_default().contains("run stopped"));
    }

    /// #152 continue: row ignored, checks run, exit 0, the group
    /// stays open and the row shows under the Failed filter
    #[tokio::test]
    async fn test_continue_failure_is_ignored() {
        let mut app = full_run(two_group_config("exit 1", OnFailure::Continue), false).await;

        assert_eq!(row(&app, "seed").status, app::PreCommandStatus::Ignored);
        assert_eq!(row(&app, "warm").status, app::PreCommandStatus::Passed);
        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
        assert_eq!(app.exit_code(), crate::exit::SUCCESS);
        assert!(app.view.status_message.is_none(), "no blocking footer");
        assert!(!app.is_group_collapsed("db"), "warning stays visible");
        assert!(app.is_group_collapsed("later"), "passed group folds");
        app.view.status_filter = app::StatusFilter::Failed;
        let shown: Vec<String> = app
            .selectable_items()
            .filter_map(|i| match i {
                app::SelectableItem::PreCommand(pc) => Some(pc.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(shown, ["seed"]);
    }

    /// 't' runs through the task channel; output streams as
    /// `TaskEvent::Output` before the final result
    #[tokio::test]
    async fn test_trigger_on_demand_streams_output() {
        let mut config = test_config();
        config.runner = crate::config::ExecTarget::Local(crate::config::LocalConfig {
            shell: "sh".to_string(),
            ..Default::default()
        });
        let mut check = make_test_check("php-lint", "fast");
        check.files = crate::checks::CheckFiles::OnDemand;
        check.resolved_command = "echo streamed".to_string();
        let mut app = make_test_app_with_checks(&config, vec![check]);
        let (mut tasks, mut rx) = Tasks::new(TaskCtx {
            project_root: Arc::new(PathBuf::from("/tmp")),
            exec_root: Arc::new(PathBuf::from("/tmp")),
            config: Arc::new(config.clone()),
            cancels: CancelRegistry::default(),
            keyed: false,
        });

        handle_trigger_on_demand(&mut app, &mut tasks);

        let mut saw_output = false;
        loop {
            let event = rx.recv().await.expect("task event");
            let done = matches!(event, TaskEvent::RetryResult(_));
            if matches!(&event, TaskEvent::Output(RunnerEvent::CheckOutput { stdout, .. }) if stdout == "streamed\n")
            {
                handle_task_event(&mut app, event);
                assert_eq!(app.results["php-lint"].output, "streamed\n");
                saw_output = true;
                continue;
            }
            handle_task_event(&mut app, event);
            if done {
                break;
            }
        }
        assert!(saw_output, "output streamed before RetryResult");
        assert_eq!(
            app.results["php-lint"].status,
            crate::runner::CheckStatus::Passed
        );
    }

    #[tokio::test]
    async fn test_fix_selected_does_not_stream_output() {
        let mut config = test_config();
        config.runner = crate::config::ExecTarget::Local(crate::config::LocalConfig {
            shell: "sh".to_string(),
            ..Default::default()
        });
        let mut check = make_test_check("php-lint", "fast");
        check.resolved_fix_command = Some("echo fixed".to_string());
        let mut app = make_test_app_with_checks(&config, vec![check]);
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Failed;
        let (mut tasks, mut rx) = Tasks::new(TaskCtx {
            project_root: Arc::new(PathBuf::from("/tmp")),
            exec_root: Arc::new(PathBuf::from("/tmp")),
            config: Arc::new(config.clone()),
            cancels: CancelRegistry::default(),
            keyed: false,
        });

        handle_fix_selected(&mut app, &mut tasks);

        match rx.recv().await.expect("task event") {
            TaskEvent::FixResult(result) => assert_eq!(result.output, "fixed\n"),
            TaskEvent::Output(_) => panic!("fix output must not stream"),
            _ => panic!("unexpected event"),
        }
    }

    #[tokio::test]
    async fn test_fix_all_done_clears_running_flag() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        app.start_fix_all(2);
        assert!(app.fix.all_running);

        // Done arrives even if individual result sends were lost
        let action = handle_message(&mut app, Message::Task(TaskEvent::FixAllDone), &mut tasks);

        assert!(matches!(action, Action::Continue));
        assert!(!app.fix.all_running, "Done must clear fix_all_running");
    }

    #[tokio::test]
    async fn test_fix_all_result_does_not_finish_run() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        app.start_fix_all(2);

        let result = CheckResult::pending("some-check");
        handle_message(
            &mut app,
            Message::Task(TaskEvent::FixAllResult(result)),
            &mut tasks,
        );

        assert!(
            app.fix.all_running,
            "intermediate results must not finish the run"
        );
        assert_eq!(app.fix.all_results.len(), 1);
    }

    /// Local-mode app (in `dir`, not a git repo: refreshes fail and keep
    /// the check) whose failed checks `(id, fix command)` re-run `echo
    /// verified`; fix verification `verify`
    fn fixable_app(
        dir: &Path,
        fixes: &[(&str, &str)],
        verify: bool,
    ) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        let mut config = test_config();
        config.runner = crate::config::ExecTarget::Local(crate::config::LocalConfig {
            shell: "sh".to_string(),
            ..Default::default()
        });
        let checks = fixes.iter().map(|(id, fix)| {
            let mut check = make_test_check(id, "fast");
            check.resolved_command = "echo verified".to_string();
            check.resolved_fix_command = Some(fix.to_string());
            check
        });
        let mut app = make_test_app_with_checks(&config, checks.collect());
        finish_run(&mut app, &config, None);
        for (id, _) in fixes {
            app.results.get_mut(*id).unwrap().status = CheckStatus::Failed;
        }
        app.fix.verify = verify;
        let (tasks, rx) = Tasks::new(TaskCtx {
            project_root: Arc::new(dir.to_path_buf()),
            exec_root: Arc::new(dir.to_path_buf()),
            config: Arc::new(config),
            cancels: CancelRegistry::default(),
            keyed: false,
        });
        (app, tasks, rx)
    }

    /// Handle task events until (and including) the first `until` matches
    async fn handle_until(
        app: &mut App,
        tasks: &mut Tasks,
        rx: &mut mpsc::Receiver<TaskEvent>,
        until: fn(&TaskEvent) -> bool,
    ) {
        loop {
            let event = rx.recv().await.expect("task event");
            let done = until(&event);
            handle_message(app, Message::Task(event), tasks);
            if done {
                return;
            }
        }
    }

    /// 'x': a passed fix re-runs the check like 'r' (running, cancellable,
    /// keeps `--exit-on-finish` waiting), result recorded like a retry's;
    /// the fix result stays shown
    #[tokio::test]
    async fn test_fix_selected_verifies_by_rerunning_check() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = fixable_app(dir.path(), &[("php-lint", "true")], true);

        handle_fix_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::FixResult(_))
        })
        .await;

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert!(app.selected_capabilities().can_cancel, "'s' cancels it");
        assert!(app.busy() && !exit_due(&app, true, false), "exit waits");
        assert!(app.fix.result.is_some(), "fix result still shown");

        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            let unrecorded = matches!(e, TaskEvent::UnrecordedResult(_));
            assert!(!unrecorded, "verify result must be recorded");
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(app.results["php-lint"].output.contains("verified"));
        assert!(app.fix.result.is_some(), "fix result still shown");
        assert!(exit_due(&app, true, false));
    }

    /// 'x' without verification (`--no-verify`) or with a failed fix: no re-run
    #[rstest::rstest]
    #[case::no_verify("true", false)]
    #[case::fix_failed("false", true)]
    #[tokio::test]
    async fn test_fix_selected_without_verification(#[case] fix: &str, #[case] verify: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = fixable_app(dir.path(), &[("php-lint", fix)], verify);

        handle_fix_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::FixResult(_))
        })
        .await;

        assert_eq!(app.results["php-lint"].status, CheckStatus::Failed);
        assert!(!app.busy());
        while tasks.set.join_next().await.is_some() {}
        assert!(rx.try_recv().is_err(), "nothing re-run");
    }

    /// 'X': once all fixes ran, each check whose fix passed re-runs; a
    /// failed fix leaves its check failed
    #[tokio::test]
    async fn test_fix_all_verifies_passed_fixes() {
        let dir = tempfile::tempdir().unwrap();
        let fixes = [("php-lint", "true"), ("phpstan", "false")];
        let (mut app, mut tasks, mut rx) = fixable_app(dir.path(), &fixes, true);

        handle_fix_all(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::FixAllDone)
        })
        .await;

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(app.results["phpstan"].status, CheckStatus::Failed);
        assert_eq!(app.fix.all_results.len(), 2, "fix-all results still shown");
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert_eq!(app.results["phpstan"].status, CheckStatus::Failed);
    }

    /// 'X' with two fixed checks of a group whose setup is due: the group's
    /// pre-commands run once, then the checks one at a time; no git refresh
    #[tokio::test]
    async fn test_fix_all_verifies_one_at_a_time_after_setup_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = setup_config();
        let checks = ["lint", "unit"].map(|id| {
            let mut check = make_test_check(id, "db");
            check.resolved_command = "test -e seeded".to_string();
            check.resolved_fix_command = Some("true".to_string());
            check
        });
        let mut app = make_test_app_with_checks(&config, checks.to_vec());
        finish_run(&mut app, &config, None);
        for id in ["lint", "unit"] {
            app.results.get_mut(id).unwrap().status = CheckStatus::Failed;
        }
        app.fix.verify = true;
        let (mut tasks, mut rx) = Tasks::new(TaskCtx {
            project_root: Arc::new(dir.path().to_path_buf()),
            exec_root: Arc::new(dir.path().to_path_buf()),
            config: Arc::new(config),
            cancels: CancelRegistry::default(),
            keyed: false,
        });

        handle_fix_all(&mut app, &mut tasks);
        let mut seen = Vec::new();
        while seen
            .iter()
            .filter(|s: &&String| s.starts_with("done"))
            .count()
            < 2
        {
            let event = rx.recv().await.expect("task event");
            match &event {
                TaskEvent::Output(RunnerEvent::PreCommandStarted { name, .. }) => {
                    seen.push(format!("setup {name}"))
                }
                TaskEvent::Output(RunnerEvent::CheckStarted { check_id }) => {
                    seen.push(format!("start {check_id}"))
                }
                TaskEvent::RetryResult(r) => seen.push(format!("done {}", r.check_id)),
                TaskEvent::UnrecordedResult(r) | TaskEvent::CheckNotApplicable(r) => {
                    panic!("unexpected {r:?}")
                }
                TaskEvent::CheckRefreshed { .. } => panic!("no git refresh"),
                _ => {}
            }
            handle_message(&mut app, Message::Task(event), &mut tasks);
        }

        let expected = [
            "setup seed",
            "start lint",
            "done lint",
            "start unit",
            "done unit",
        ];
        assert_eq!(seen, expected);
        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
        assert_eq!(app.results["unit"].status, CheckStatus::Passed);
    }

    /// 'X' on fixed `lint` and `unit` of group `db` in `config` (setup due):
    /// the app once both verification results arrived
    async fn verify_all_in_db(config: CiConfig) -> App {
        let dir = tempfile::tempdir().unwrap();
        let checks = ["lint", "unit"].map(|id| {
            let mut check = make_test_check(id, "db");
            check.resolved_command = "true".to_string();
            check.resolved_fix_command = Some("true".to_string());
            check
        });
        let mut app = make_test_app_with_checks(&config, checks.to_vec());
        finish_run(&mut app, &config, None);
        for id in ["lint", "unit"] {
            app.results.get_mut(id).unwrap().status = CheckStatus::Failed;
        }
        app.fix.verify = true;
        let (mut tasks, mut rx) = make_test_tasks_in(config, dir.path());
        handle_fix_all(&mut app, &mut tasks);
        let mut results = 0;
        while results < 2 {
            let event = rx.recv().await.expect("task event");
            let result = matches!(
                event,
                TaskEvent::RetryResult(_) | TaskEvent::UnrecordedResult(_)
            );
            results += usize::from(result);
            handle_message(&mut app, Message::Task(event), &mut tasks);
        }
        app
    }

    /// #152: verification after a blocking setup failure: both checks fail
    /// without running, the reason names the pre-command
    #[tokio::test]
    async fn test_fix_verification_blocked_setup_names_pre_command() {
        let app = verify_all_in_db(setup_config_policy("exit 1", OnFailure::SkipGroup)).await;

        for id in ["lint", "unit"] {
            let result = &app.results[id];
            assert_eq!(result.status, CheckStatus::Failed, "{id}");
            assert_eq!(result.output, DB_FAILED, "{id}");
        }
    }

    /// #152: verification after an ignored (`continue`) setup failure runs
    /// both checks
    #[tokio::test]
    async fn test_fix_verification_continue_setup_failure_runs_checks() {
        let app = verify_all_in_db(setup_config_policy("exit 1", OnFailure::Continue)).await;

        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
        assert_eq!(app.results["unit"].status, CheckStatus::Passed);
        assert_eq!(app.pre_commands[0].status, app::PreCommandStatus::Ignored);
    }

    /// The verification claims the group setup like a single run: it waits
    /// (not started) while the runner still owes the group's pre-commands
    #[test]
    fn test_fix_verification_waits_for_group_setup() {
        let config = setup_config();
        let mut lint = make_test_check("lint", "db");
        lint.resolved_fix_command = Some("true".to_string());
        let checks = vec![make_test_check("unit", "db"), lint];
        let mut app = make_test_app_with_checks(&config, checks);
        app.results.get_mut("lint").unwrap().status = CheckStatus::Failed;
        app.fix.verify = true;
        let (mut tasks, _rx) = make_test_tasks(&config);

        let fixed = CheckResult {
            status: CheckStatus::Passed,
            ..CheckResult::pending("lint")
        };
        handle_message(
            &mut app,
            Message::Task(TaskEvent::FixResult(fixed)),
            &mut tasks,
        );

        assert_eq!(app.results["lint"].status, CheckStatus::Failed);
        assert!(tasks.set.is_empty());
        let message = app.view.status_message.as_ref().expect("status message");
        assert!(message.text.contains("pending"), "{}", message.text);
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Set up the output panel so it has something to scroll: long output,
    /// a small visible window, and a known-size rendered area.
    fn app_with_scrollable_output(config: &CiConfig) -> App {
        let mut app = make_test_app_with_checks(config, vec![make_test_check("php-lint", "fast")]);
        app.results.get_mut("php-lint").unwrap().output = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_output_visible_lines(5);
        app.output_area_width = 80;
        app.view.output_area = ratatui::layout::Rect::new(10, 0, 80, 7);
        app
    }

    #[tokio::test]
    async fn test_mouse_wheel_scrolls_output_panel_by_small_increment() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let action = handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::ScrollDown, 20, 3)),
            &mut tasks,
        );

        assert!(matches!(action, Action::Continue));
        assert_eq!(
            app.view.output_scroll, MOUSE_SCROLL_LINES,
            "one wheel tick scrolls by the small increment"
        );
        const {
            assert!(
                MOUSE_SCROLL_LINES < PAGE_SCROLL_LINES,
                "wheel scroll must be smaller than a page scroll"
            );
        }

        handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::ScrollUp, 20, 3)),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 0);
    }

    #[tokio::test]
    async fn test_mouse_wheel_outside_output_panel_is_ignored() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        // Column 0 is left of the output panel (which starts at x=10)
        handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::ScrollDown, 0, 3)),
            &mut tasks,
        );

        assert_eq!(
            app.view.output_scroll, 0,
            "scroll outside panel must be a no-op"
        );
    }

    #[tokio::test]
    async fn test_mouse_click_selects_check() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        );
        let (mut tasks, _rx) = make_test_tasks(&config);
        // set_checks_list_layout takes the inner content rect (no border rows)
        let area = ratatui::layout::Rect::new(0, 0, 40, 8);
        // Single group "fast": header at content row 0, php-lint row 1, phpstan row 2
        app.set_checks_list_layout(area);

        let action = handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 2)),
            &mut tasks,
        );

        assert!(matches!(action, Action::Continue));
        assert_eq!(
            app.selected_check().map(|c| c.id()),
            Some("phpstan"),
            "clicking a row selects that check, like keyboard navigation"
        );
    }

    #[test]
    fn test_help_key_toggles_overlay() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let action = handle_key_event(
            &mut app,
            press(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(matches!(action, Action::Continue));
        assert!(app.view.help_visible);

        handle_key_event(
            &mut app,
            press(KeyCode::Esc, KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(!app.view.help_visible);
    }

    #[test]
    fn test_m_key_toggles_stats_panel() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let m = || press(KeyCode::Char('m'), KeyModifiers::NONE);

        assert!(!app.stats_visible(), "closed by default");
        handle_key_event(&mut app, m(), &mut tasks);
        assert!(app.stats_visible());
        handle_key_event(&mut app, m(), &mut tasks);
        assert!(!app.stats_visible());
    }

    /// #291: `m` works while the terminal is too small for the panel; a
    /// second `m` brings the dashboard back
    #[test]
    fn test_m_key_at_default_min_size_toggles_too_small_notice() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let m = || press(KeyCode::Char('m'), KeyModifiers::NONE);
        assert!(!help_screen(&mut app, 60, 13).contains("too small"));

        handle_key_event(&mut app, m(), &mut tasks);
        let screen = help_screen(&mut app, 60, 13);
        assert!(screen.contains("need 60x19"), "{screen}");

        handle_key_event(&mut app, m(), &mut tasks);
        let screen = help_screen(&mut app, 60, 13);
        assert!(!screen.contains("too small"), "{screen}");
    }

    /// App built the way `run` builds it, from the parsed `args`
    fn app_from_cli(args: &[&str]) -> App {
        let cli = crate::cli::Cli::try_parse_checked(args).unwrap();
        let config = test_config();
        let options = TuiOptions::new(&cli, &config, None, ResultCache::disabled());
        let root = tempfile::tempdir().unwrap();
        let changed = ChangedFiles {
            files: vec![],
            base_ref: "development".to_string(),
            ..Default::default()
        };
        new_app(&config, changed, &[], (root.path(), root.path()), &options)
    }

    /// #291: graph panel opt-in with `--stats`, closed without
    #[rstest::rstest]
    #[case::default(&["ci-tui"], false)]
    #[case::stats(&["ci-tui", "--stats"], true)]
    fn test_stats_flag_opens_panel_at_start(#[case] args: &[&str], #[case] open: bool) {
        assert_eq!(app_from_cli(args).stats_visible(), open);
    }

    #[test]
    fn test_help_overlay_swallows_other_keys() {
        let config = test_config();
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        app.results.get_mut("php-lint").unwrap().status = crate::runner::CheckStatus::Failed;
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.toggle_help();

        // r/x/s must not retry/fix/cancel while help is shown
        handle_key_event(
            &mut app,
            press(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('s'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('j'), KeyModifiers::NONE),
            &mut tasks,
        );

        assert!(app.view.help_visible, "still open after unrelated keys");
        assert_eq!(
            app.results.get("php-lint").unwrap().status,
            crate::runner::CheckStatus::Failed,
            "no retry/fix/cancel dispatched while help is shown"
        );
        assert_eq!(
            app.selected_check().map(|c| c.id()),
            Some("php-lint"),
            "list nav swallowed too"
        );

        // '?' closes it again
        handle_key_event(
            &mut app,
            press(KeyCode::Char('?'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(!app.view.help_visible);
    }

    #[test]
    fn test_g_and_shift_g_jump_list_selection() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
                make_test_check("phpunit", "fast"),
            ],
        );
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.view.selected_check = 1;

        handle_key_event(
            &mut app,
            press(KeyCode::Char('G'), KeyModifiers::SHIFT),
            &mut tasks,
        );
        assert_eq!(app.view.selected_check, 3, "header + 3 checks");

        handle_key_event(
            &mut app,
            press(KeyCode::Char('g'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert_eq!(app.view.selected_check, 0, "g lands on the group header");
    }

    #[test]
    fn test_home_and_end_scroll_output() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::End, KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(app.view.output_scroll > 0, "End scrolls to the bottom");

        handle_key_event(
            &mut app,
            press(KeyCode::Home, KeyModifiers::NONE),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 0, "Home scrolls to the top");
    }

    #[test]
    fn test_shift_j_and_k_scroll_output_by_one_line() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('J'), KeyModifiers::SHIFT),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 1);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('K'), KeyModifiers::SHIFT),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 0);

        // lowercase j/k must remain list navigation, not output scroll
        handle_key_event(
            &mut app,
            press(KeyCode::Char('j'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 0);
        assert_eq!(app.view.selected_check, 1, "only one check in this fixture");
    }

    #[test]
    fn test_ctrl_d_and_ctrl_u_scroll_half_page() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        app.set_output_visible_lines(10); // half page = 5
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 5);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut tasks,
        );
        assert_eq!(app.view.output_scroll, 0);
    }

    #[test]
    fn test_n_and_shift_n_navigate_failed_checks() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        );
        app.results.get_mut("phpstan").unwrap().status = crate::runner::CheckStatus::Failed;
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert_eq!(app.view.selected_check, 2, "jumps to the only failed check");

        handle_key_event(
            &mut app,
            press(KeyCode::Char('N'), KeyModifiers::SHIFT),
            &mut tasks,
        );
        assert_eq!(app.view.selected_check, 2, "wraps back to itself");
    }

    #[test]
    fn test_slash_opens_search_and_types_query() {
        let config = test_config();
        let mut app = make_test_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(app.view.search.as_ref().unwrap().typing);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('e'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('r'), KeyModifiers::NONE),
            &mut tasks,
        );
        assert_eq!(app.view.search.as_ref().unwrap().query, "err");

        // while typing, keys build the query rather than dispatching (e.g. 'e' expand)
        assert!(!app.view.show_full_command);
    }

    #[test]
    fn test_search_esc_cancels_and_clears_highlight() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Char('5'), KeyModifiers::NONE),
            &mut tasks,
        );
        handle_key_event(
            &mut app,
            press(KeyCode::Enter, KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(app.view.search.is_some());

        handle_key_event(
            &mut app,
            press(KeyCode::Esc, KeyModifiers::NONE),
            &mut tasks,
        );
        assert!(
            app.view.search.is_none(),
            "Esc clears search state entirely"
        );
    }

    #[test]
    fn test_search_enter_confirms_jumps_and_finds_matches() {
        let config = test_config();
        let mut app = app_with_scrollable_output(&config); // lines "line 1".."line 20"
        let (mut tasks, _rx) = make_test_tasks(&config);

        handle_key_event(
            &mut app,
            press(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut tasks,
        );
        for c in "line 15".chars() {
            handle_key_event(
                &mut app,
                press(KeyCode::Char(c), KeyModifiers::NONE),
                &mut tasks,
            );
        }
        handle_key_event(
            &mut app,
            press(KeyCode::Enter, KeyModifiers::NONE),
            &mut tasks,
        );

        let search = app
            .view
            .search
            .as_ref()
            .expect("search stays open after confirm");
        assert!(!search.typing, "Enter confirms out of typing mode");
        assert_eq!(search.matches.len(), 1, "only one line contains 'line 15'");
    }

    #[tokio::test]
    async fn test_mouse_click_outside_checks_list_is_ignored() {
        let config = test_config();
        let mut app = make_test_app_with_checks(
            &config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        );
        let (mut tasks, _rx) = make_test_tasks(&config);
        let area = ratatui::layout::Rect::new(0, 0, 40, 10);
        app.set_checks_list_layout(area);

        handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 100, 100)),
            &mut tasks,
        );

        assert_eq!(
            app.selected_check().map(|c| c.id()),
            Some("php-lint"),
            "click outside the checks list must not change selection"
        );
    }

    /// Two checks in group "fast" (rows: header, php-lint, phpstan)
    fn make_fold_app(config: &CiConfig) -> App {
        make_test_app_with_checks(
            config,
            vec![
                make_test_check("php-lint", "fast"),
                make_test_check("phpstan", "fast"),
            ],
        )
    }

    #[test]
    fn test_key_and_mouse_input_mark_user_interacted() {
        let config = test_config();
        let (mut tasks, _rx) = make_test_tasks(&config);

        let messages = [
            Message::KeyPress(press(KeyCode::Char('j'), KeyModifiers::NONE)),
            Message::Mouse(mouse(MouseEventKind::ScrollDown, 20, 3)),
            Message::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 0)),
        ];
        for msg in messages {
            let mut app = app_with_scrollable_output(&config);
            assert!(!app.run.user_interacted);
            handle_message(&mut app, msg, &mut tasks);
            assert!(app.run.user_interacted);
        }

        let mut app = app_with_scrollable_output(&config);
        handle_message(&mut app, Message::Resize, &mut tasks);
        assert!(!app.run.user_interacted, "resize is not user input");
    }

    #[test]
    fn test_space_and_enter_toggle_fold_on_header() {
        for zoomed in [false, true] {
            let config = test_config();
            let mut app = make_fold_app(&config);
            let (mut tasks, _rx) = make_test_tasks(&config);
            app.view.output_zoomed = zoomed;
            app.select_first(); // fast header
            assert!(matches!(
                app.selected_item(),
                Some(app::SelectableItem::Group(_))
            ));

            for code in [KeyCode::Char(' '), KeyCode::Enter] {
                handle_key_event(&mut app, press(code, KeyModifiers::NONE), &mut tasks);
                assert!(
                    app.is_group_collapsed("fast"),
                    "{code:?} folds (zoom {zoomed})"
                );
                assert_eq!(app.selectable_items().count(), 1, "only the header");

                handle_key_event(&mut app, press(code, KeyModifiers::NONE), &mut tasks);
                assert!(!app.is_group_collapsed("fast"), "{code:?} unfolds");
                assert_eq!(app.selectable_items().count(), 3);
                assert_eq!(app.view.output_zoomed, zoomed, "zoom unchanged");
            }
        }
    }

    #[test]
    fn test_modified_space_and_enter_do_not_fold() {
        let config = test_config();
        let mut app = make_fold_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.select_first(); // fast header

        for code in [KeyCode::Char(' '), KeyCode::Enter] {
            for mods in [
                KeyModifiers::CONTROL,
                KeyModifiers::ALT,
                KeyModifiers::SHIFT,
            ] {
                handle_key_event(&mut app, press(code, mods), &mut tasks);
            }
        }

        assert!(!app.is_group_collapsed("fast"));
    }

    #[test]
    fn test_space_and_enter_on_check_do_nothing() {
        let config = test_config();
        let mut app = make_fold_app(&config); // php-lint selected
        let (mut tasks, _rx) = make_test_tasks(&config);

        for code in [KeyCode::Char(' '), KeyCode::Enter] {
            handle_key_event(&mut app, press(code, KeyModifiers::NONE), &mut tasks);
        }

        assert!(!app.is_group_collapsed("fast"));
        assert_eq!(app.selected_check().map(|c| c.id()), Some("php-lint"));
        assert!(tasks.set.is_empty());
    }

    #[test]
    fn test_enter_in_search_confirms_instead_of_folding() {
        let config = test_config();
        let mut app = make_fold_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.select_first(); // fast header

        for code in [KeyCode::Char('/'), KeyCode::Char(' '), KeyCode::Enter] {
            handle_key_event(&mut app, press(code, KeyModifiers::NONE), &mut tasks);
        }

        let search = app.view.search.as_ref().expect("search confirmed");
        assert!(!search.typing);
        assert_eq!(search.query, " ", "space typed into the query");
        assert!(!app.is_group_collapsed("fast"));
    }

    #[test]
    fn test_check_actions_on_header_are_noops() {
        let config = test_config();
        let mut app = make_fold_app(&config);
        for id in ["php-lint", "phpstan"] {
            app.results.get_mut(id).unwrap().status = crate::runner::CheckStatus::Failed;
        }
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.select_first(); // fast header

        for (c, m) in [
            ('r', KeyModifiers::NONE),
            ('s', KeyModifiers::NONE),
            ('c', KeyModifiers::NONE),
            ('x', KeyModifiers::NONE),
            ('e', KeyModifiers::NONE),
            ('t', KeyModifiers::NONE),
            ('A', KeyModifiers::SHIFT),
        ] {
            let action = handle_key_event(&mut app, press(KeyCode::Char(c), m), &mut tasks);
            assert!(matches!(action, Action::Continue));
        }

        assert!(tasks.set.is_empty(), "nothing spawned");
        assert!(app.view.status_message.is_none(), "c copied nothing");
        assert!(!app.view.show_full_command);
        assert!(!app.fix.running);
        for id in ["php-lint", "phpstan"] {
            assert_eq!(
                app.results[id].status,
                crate::runner::CheckStatus::Failed,
                "{id} untouched"
            );
        }
    }

    #[tokio::test]
    async fn test_mouse_click_selects_group_header() {
        let config = test_config();
        let mut app = make_fold_app(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        app.set_checks_list_layout(ratatui::layout::Rect::new(0, 0, 40, 8));

        handle_message(
            &mut app,
            Message::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 0)),
            &mut tasks,
        );

        assert!(matches!(
            app.selected_item(),
            Some(app::SelectableItem::Group("fast"))
        ));
    }

    fn status_text(app: &App) -> Option<&str> {
        app.view.status_message.as_ref().map(|m| m.text.as_str())
    }

    /// App with a failed `php-lint` (selected) that has output
    fn app_with_output(config: &CiConfig) -> App {
        let mut app = make_test_app_with_checks(config, vec![make_test_check("php-lint", "fast")]);
        let result = app.results.get_mut("php-lint").unwrap();
        result.status = crate::runner::CheckStatus::Failed;
        result.output = "\x1b[31mParse error\x1b[0m\n".to_string();
        app
    }

    #[test]
    fn test_save_log_key_writes_plain_output() {
        let config = test_config();
        let mut app = app_with_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let dir = tempfile::tempdir().unwrap();
        tasks.ctx.project_root = Arc::new(dir.path().to_path_buf());

        let key = press(KeyCode::Char('w'), KeyModifiers::NONE);
        let action = handle_message(&mut app, Message::KeyPress(key), &mut tasks);

        assert!(matches!(action, Action::Continue));
        let log = std::fs::read_to_string(dir.path().join(".ci-tui/logs/php-lint.log")).unwrap();
        assert!(log.contains("Parse error\n"), "{log}");
        assert!(!log.contains('\x1b'), "ANSI stripped");
        assert_eq!(
            status_text(&app),
            Some("Saved log to .ci-tui/logs/php-lint.log")
        );
    }

    #[test]
    fn test_save_log_key_failure_shows_error() {
        let config = test_config();
        let mut app = app_with_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config); // root does not exist
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        tasks.ctx.project_root = Arc::new(file); // Edge case: root is a file

        handle_key_event(
            &mut app,
            press(KeyCode::Char('w'), KeyModifiers::NONE),
            &mut tasks,
        );

        let message = app.view.status_message.as_ref().expect("error shown");
        assert!(matches!(message.kind, StatusKind::Error));
        assert!(
            message.text.starts_with("Save log failed"),
            "{}",
            message.text
        );
    }

    #[rstest::rstest]
    #[case::save('w', KeyModifiers::NONE)]
    #[case::pager('o', KeyModifiers::NONE)]
    #[case::editor('O', KeyModifiers::SHIFT)]
    fn test_output_keys_without_selected_check_are_noop(
        #[case] c: char,
        #[case] modifiers: KeyModifiers,
    ) {
        let config = test_config();
        let mut app = make_test_app(&config); // no checks: nothing selected
        let (mut tasks, _rx) = make_test_tasks(&config);
        let dir = tempfile::tempdir().unwrap();
        tasks.ctx.project_root = Arc::new(dir.path().to_path_buf());

        let action = handle_key_event(&mut app, press(KeyCode::Char(c), modifiers), &mut tasks);

        assert!(matches!(action, Action::Continue));
        assert_eq!(status_text(&app), Some("Select a check to use its output"));
        assert!(!dir.path().join(".ci-tui").exists(), "nothing written");
    }

    #[rstest::rstest]
    #[case::save('w', KeyModifiers::NONE)]
    #[case::pager('o', KeyModifiers::NONE)]
    fn test_output_keys_without_output_are_noop(#[case] c: char, #[case] modifiers: KeyModifiers) {
        let config = test_config();
        // Selected check never ran: pending, no output
        let mut app = make_test_app_with_checks(&config, vec![make_test_check("php-lint", "fast")]);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let action = handle_key_event(&mut app, press(KeyCode::Char(c), modifiers), &mut tasks);

        assert!(matches!(action, Action::Continue));
        assert_eq!(status_text(&app), Some("No output yet for this check"));
    }

    #[rstest::rstest]
    #[case::pager('o', KeyModifiers::NONE, Viewer::Pager)]
    #[case::editor('O', KeyModifiers::SHIFT, Viewer::Editor)]
    fn test_open_keys_request_viewer_with_plain_output(
        #[case] c: char,
        #[case] modifiers: KeyModifiers,
        #[case] expected: Viewer,
    ) {
        let config = test_config();
        let mut app = app_with_output(&config);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let action = handle_key_event(&mut app, press(KeyCode::Char(c), modifiers), &mut tasks);

        let Action::OpenViewer(request) = action else {
            panic!("expected OpenViewer");
        };
        assert_eq!(request.viewer, expected);
        assert_eq!(request.check_id, "php-lint");
        assert!(request.text.contains("$ php-lint src/Foo.php\n"));
        assert!(request.text.contains("Parse error\n"));
        assert!(!request.text.contains('\x1b'));
    }

    /// Edge case: local-mode `php-lint` / `yaml-lint` triggered by PHP / YAML
    /// files, echoing their files
    fn watch_config() -> CiConfig {
        serde_yaml::from_str(
            r#"
version: 2
runner: local
local: { shell: sh }
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  php: { pattern: '\.php$' }
  yaml: { pattern: '\.ya?ml$' }
checks:
  fast:
    checks:
      php-lint: { name: PHP lint, command: "echo lint {files}", triggers: { file_pattern: php } }
      yaml-lint: { name: YAML lint, command: "echo yaml {files}", triggers: { file_pattern: yaml } }
"#,
        )
        .unwrap()
    }

    /// App in `dir` on `--files` `files` (refreshes keep them, no git) with
    /// the checks they select (`keep` filters them); the run finished, every
    /// check that ran passed
    fn watch_app(
        dir: &Path,
        files: &[&str],
        keep: fn(&CheckToRun) -> bool,
    ) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        watch_app_with(watch_config(), dir, files, keep)
    }

    /// [`watch_app`] with `config`
    fn watch_app_with(
        config: CiConfig,
        dir: &Path,
        files: &[&str],
        keep: fn(&CheckToRun) -> bool,
    ) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        let changed_files = ChangedFiles {
            files: files.iter().map(|f| f.to_string()).collect(),
            base_ref: crate::git::CLI_FILES_BASE_REF.to_string(),
            ..Default::default()
        };
        let mut checks = select_checks(&config, &changed_files, dir, false).checks;
        checks.retain(keep);
        let mut app = App::new(config.clone(), changed_files, checks, "main".to_string());
        app.watch_root = Some(dir.to_path_buf());
        finish_run(&mut app, &config, None);
        let ran = app.results.values_mut();
        ran.filter(|r| r.status == CheckStatus::Pending)
            .for_each(|r| r.status = CheckStatus::Passed);
        let cancels = CancelRegistry::default();
        let ctx = TaskCtx::new(dir.to_path_buf(), dir, Arc::new(config), &cancels, false);
        let (tasks, rx) = Tasks::new(ctx);
        (app, tasks, rx)
    }

    /// Write `content` to `file` in `dir` (parent dirs created)
    fn write(dir: &Path, file: &str, content: &str) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// `--watch` batch for saving `files` in `dir` now, each with new content
    fn saved(dir: &Path, files: &[&str]) -> Message {
        saved_with(&watch_config(), dir, files)
    }

    /// [`saved`] with `config`
    fn saved_with(config: &CiConfig, dir: &Path, files: &[&str]) -> Message {
        static SAVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        for file in files {
            let n = SAVES.fetch_add(1, Ordering::Relaxed);
            write(dir, file, &format!("save {n}"));
        }
        touched_with(config, dir, files)
    }

    /// `--watch` batch for `files` in `dir` as they are now (a touch, or
    /// content written before)
    fn touched(dir: &Path, files: &[&str]) -> Message {
        touched_with(&watch_config(), dir, files)
    }

    /// [`touched`] with `config`
    fn touched_with(config: &CiConfig, dir: &Path, files: &[&str]) -> Message {
        let saved: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        Message::Watch(crate::watch::watch_batch(config, saved, dir))
    }

    /// Saving a PHP file re-runs `php-lint` like 'r' (git refresh, then the
    /// check, recorded); `yaml-lint` keeps its result
    #[tokio::test]
    async fn test_watch_reruns_only_affected_checks() {
        let dir = tempfile::tempdir().unwrap();
        let files = &["src/Foo.php", "a.yaml"];
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), files, |_| true);

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(app.results["yaml-lint"].status, CheckStatus::Passed);
        assert_eq!(tasks.set.len(), 1, "one re-run");
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            let unrecorded = matches!(e, TaskEvent::UnrecordedResult(_));
            assert!(!unrecorded, "re-run result must be recorded");
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(app.results["php-lint"].output.contains("lint src/Foo.php"));
        assert_eq!(app.results["yaml-lint"].status, CheckStatus::Passed);
    }

    /// A save selecting a check this run does not list is ignored (the
    /// list holds every check the config can select)
    #[tokio::test]
    async fn test_watch_ignores_unlisted_check() {
        let dir = tempfile::tempdir().unwrap();
        let files = &["src/Foo.php", "a.yaml"];
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), files, |c| c.id() != "php-lint");

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);

        assert!(!app.checks.iter().any(|c| c.id() == "php-lint"));
        assert!(!app.results.contains_key("php-lint"));
        assert!(tasks.set.is_empty());
        assert!(app.run.watch_queue.is_empty());
    }

    /// A running affected check (saved during its run) is cancelled; the
    /// new run starts only once the cancelled result arrived, so that
    /// result cannot overwrite it
    #[tokio::test]
    async fn test_watch_restarts_running_check_after_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.mark_running("php-lint");
        spawn_cancellable(&mut tasks, "php-lint");
        tokio::task::yield_now().await; // let the task register

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(app.run.watch_queue.len(), 1, "waits for the cancel");
        let stale = rx.recv().await.expect("cancelled result");
        assert!(
            matches!(&stale, TaskEvent::RetryResult(r) if r.status == CheckStatus::Cancelled),
            "{stale:?}"
        );
        handle_message(&mut app, Message::Task(stale), &mut tasks);
        assert_eq!(
            app.results["php-lint"].status,
            CheckStatus::Running,
            "restarted, not left cancelled"
        );
        assert!(app.run.watch_queue.is_empty());
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
    }

    /// A save for checks the runner still runs (pending, queued) waits and
    /// stays through their runs, which it does not cancel; once they
    /// finished, having started with the saved files, it is dropped
    #[tokio::test]
    async fn test_watch_save_for_runner_owed_check_dropped_once_runner_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let files = &["src/Foo.php", "a.yaml"];
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), files, |_| true);
        app.run.all_finished = false;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Pending;
        app.results.get_mut("yaml-lint").unwrap().status = CheckStatus::Queued;

        handle_message(&mut app, saved(dir.path(), files), &mut tasks);

        assert!(tasks.set.is_empty(), "nothing spawned");
        assert_eq!(app.run.watch_queue.len(), 2, "kept, not lost");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Pending);
        assert_eq!(app.results["yaml-lint"].status, CheckStatus::Queued);

        spawn_cancellable(&mut tasks, "php-lint"); // the runner's run
        tokio::task::yield_now().await;
        let runner = |event| Message::RunnerEvent(event);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        handle_message(&mut app, started("yaml-lint"), &mut tasks);
        let group = "fast".to_string();
        handle_message(
            &mut app,
            runner(RunnerEvent::GroupFinished { group }),
            &mut tasks,
        );
        assert_eq!(app.run.watch_queue.len(), 2, "retained until finished");
        for id in ["php-lint", "yaml-lint"] {
            let result = with_status(id, CheckStatus::Passed);
            handle_message(
                &mut app,
                runner(RunnerEvent::CheckFinished { result }),
                &mut tasks,
            );
        }

        assert!(app.run.watch_queue.is_empty(), "both dropped");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "runner's run not cancelled");
        assert_eq!(tasks.set.len(), 1, "no re-run spawned");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
    }

    /// The runner starts `id`
    fn started(id: &str) -> Message {
        let check_id = id.to_string();
        Message::RunnerEvent(RunnerEvent::CheckStarted { check_id })
    }

    /// The run is on again, the runner still owing `id` (`status`: pending
    /// or queued)
    fn owe(app: &mut App, id: &str, status: CheckStatus) {
        app.run.all_finished = false;
        app.results.get_mut(id).unwrap().status = status;
    }

    /// [`watch_app_with`] in a new git repo at `dir` whose uncommitted
    /// files are `files`, written by the caller: refreshes re-detect them
    fn git_watch_app(
        config: CiConfig,
        dir: &Path,
        files: &[&str],
        keep: fn(&CheckToRun) -> bool,
    ) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        git(dir, &["init", "-q"]);
        let identity = ["-c", "user.email=t@example.com", "-c", "user.name=t"];
        let commit = ["commit", "-q", "--allow-empty", "-m", "base"];
        git(dir, &[&identity[..], &commit[..]].concat());
        let (mut app, tasks, rx) = watch_app_with(config, dir, files, keep);
        app.changed_files.base_ref = "HEAD".to_string();
        (app, tasks, rx)
    }

    /// [`watch_config`] with `php-lint` and `yaml-lint` sharing one slot
    fn one_slot_config(parallel: bool) -> CiConfig {
        let mut config = watch_config();
        let group = config.checks.get_mut("fast").unwrap();
        group.parallel = parallel;
        group.max_parallel = std::num::NonZeroUsize::new(1);
        config
    }

    /// Edge case: `phpunit` runs after `php-lint`, on the tests of changed
    /// `src/` files and on changed test files
    fn discovery_config() -> CiConfig {
        serde_yaml::from_str(
            r#"
version: 2
runner: local
local: { shell: sh }
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  php: { pattern: '\.php$' }
  source: { pattern: '^src/.*\.php$' }
  test: { pattern: '^tests/.*\.php$' }
checks:
  fast:
    checks:
      php-lint: { name: PHP lint, command: "echo lint {files}", triggers: { file_pattern: php } }
  tests:
    checks:
      phpunit:
        name: PHPUnit
        command: "echo phpunit {files}"
        triggers:
          file_pattern: test
          test_discovery:
            source_pattern: source
            strategies:
              - type: path_mapping
                rules:
                  - source: src/{path}.php
                    tests:
                      - tests/{path}Test.php
"#,
        )
        .unwrap()
    }

    /// [`watch_config`] with `php-lint` running `command`, always (no
    /// triggers) with `always_run`
    fn lint_config(command: &str, always_run: bool) -> CiConfig {
        let mut config = watch_config();
        let group = config.checks.get_mut("fast").unwrap();
        let lint = group.checks.get_mut("php-lint").unwrap();
        lint.command = command.to_string();
        if always_run {
            lint.triggers = None;
        }
        config
    }

    /// #261: a file newly matching a check, saved while the check is pending
    /// behind another group, is not in the run the runner owes (its command
    /// was resolved before the save): a refreshed re-run covers it without
    /// a second save
    #[tokio::test]
    async fn test_watch_new_file_saved_while_check_pending_reruns_with_it() {
        if crate::watch::tests::in_git_hook() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.php", "a");
        let files = &["a.php"];
        let (mut app, mut tasks, mut rx) =
            git_watch_app(watch_config(), dir.path(), files, |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["b.php"]), &mut tasks);
        assert!(tasks.set.is_empty(), "waits for the runner");
        handle_message(&mut app, started("php-lint"), &mut tasks);
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert!(app.run.watch_queue.is_empty());
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        let output = &app.results["php-lint"].output;
        assert!(output.contains("lint a.php b.php"), "{output}");
    }

    /// #261: same for a check behind a concurrency limit. A sibling the
    /// runner still owes takes the slot (it starts right after the check
    /// finished): the re-run waits for it, overlapping nothing
    #[rstest::rstest]
    #[case::max_parallel(true, CheckStatus::Queued)]
    #[case::not_parallel(false, CheckStatus::Pending)]
    #[tokio::test]
    async fn test_watch_new_file_saved_while_check_queued_reruns_once_slot_frees(
        #[case] parallel: bool,
        #[case] owed: CheckStatus,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (config, files) = (one_slot_config(parallel), &["a.php", "a.yaml"]);
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), files, |_| true);
        owe(&mut app, "php-lint", owed.clone());
        owe(&mut app, "yaml-lint", owed);

        let batch = saved_with(&app.config, dir.path(), &["b.php"]);
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.run.watch_queue.len(), 1, "sibling holds the slot");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(tasks.set.is_empty());
        handle_message(&mut app, started("yaml-lint"), &mut tasks);
        assert!(tasks.set.is_empty());
        let done = finished("yaml-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
        assert!(app.run.watch_queue.is_empty());
    }

    /// A pending sibling the ended run left behind holds no slot: nothing
    /// will start it, so the re-run must not wait for it
    #[tokio::test]
    async fn test_watch_rerun_not_held_by_sibling_left_pending_at_run_end() {
        let dir = tempfile::tempdir().unwrap();
        let (config, files) = (one_slot_config(false), &["a.php", "a.yaml"]);
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), files, |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);
        owe(&mut app, "yaml-lint", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &["b.php"]);
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);
        assert!(tasks.set.is_empty());
        handle_message(
            &mut app,
            Message::RunnerEvent(RunnerEvent::AllFinished),
            &mut tasks,
        );

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
    }

    /// An owed batch does not pin a check still running once the run ended
    /// (a stale entry): it takes the running path, here covered and dropped
    #[tokio::test]
    async fn test_watch_owed_batch_of_check_running_at_run_end_dropped_if_covered() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["a.php"]), &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        handle_message(
            &mut app,
            Message::RunnerEvent(RunnerEvent::AllFinished),
            &mut tasks,
        );

        assert!(app.run.watch_queue.is_empty());
        assert!(tasks.set.is_empty());
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
    }

    /// A save the owed run's selection holds, unchanged since it started,
    /// is covered, whatever the run's outcome and with a file of the batch
    /// that is no input of the check; nothing to re-run
    #[rstest::rstest]
    #[case::passed(CheckStatus::Passed, &["a.php"])]
    #[case::failed(CheckStatus::Failed, &["a.php"])]
    #[case::timed_out(CheckStatus::TimedOut, &["a.php"])]
    #[case::unrelated_file_in_batch(CheckStatus::Passed, &["README.md", "a.php"])]
    #[tokio::test]
    async fn test_watch_save_covered_by_owed_run_dropped(
        #[case] status: CheckStatus,
        #[case] batch: &[&str],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), batch), &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        handle_message(&mut app, finished("php-lint", status.clone()), &mut tasks);

        assert!(app.run.watch_queue.is_empty());
        assert!(tasks.set.is_empty(), "nothing spawned");
        assert_eq!(app.results["php-lint"].status, status);
    }

    /// A check keeps the batch's files that are its inputs, unioned across
    /// batches
    #[tokio::test]
    async fn test_watch_keeps_saved_inputs_per_check() {
        let dir = tempfile::tempdir().unwrap();
        let files = &["a.php", "a.yaml"];
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), files, |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);
        owe(&mut app, "yaml-lint", CheckStatus::Pending);

        let first = saved(dir.path(), &["README.md", "a.php"]);
        handle_message(&mut app, first, &mut tasks);
        let second = saved(dir.path(), &["a.yaml", "c.php"]);
        handle_message(&mut app, second, &mut tasks);

        let queued = |id: &str| {
            let queue = &app.run.watch_queue;
            queue.iter().find(|q| q.check.id() == id).unwrap()
        };
        assert_eq!(queued("php-lint").saved, ["a.php", "c.php"]);
        assert_eq!(queued("yaml-lint").saved, ["a.yaml"]);
    }

    /// A check without inputs (always run) keeps every saved file
    #[tokio::test]
    async fn test_watch_keeps_all_saved_files_of_check_without_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let config = lint_config("echo all", true);
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), &[], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &["README.md", "a.php"]);
        handle_message(&mut app, batch, &mut tasks);

        assert_eq!(app.run.watch_queue[0].saved, ["README.md", "a.php"]);
    }

    /// Run `php-lint` (started after the app's selection), then remove
    /// `a.php` from `dir` (if still there) and send its `--watch` batch
    fn removal_after_run(app: &mut App, tasks: &mut Tasks, dir: &Path) {
        owe(app, "php-lint", CheckStatus::Pending);
        handle_message(app, started("php-lint"), tasks);
        handle_message(app, finished("php-lint", CheckStatus::Passed), tasks);
        let _ = std::fs::remove_file(dir.join("a.php"));
        let config = app.config.clone();
        handle_message(app, touched_with(&config, dir, &["a.php"]), tasks);
    }

    /// #270: removing a file the check's trigger matches re-runs it (its
    /// full command: the deletion is never in `{files}`)
    #[tokio::test]
    async fn test_watch_removal_reruns_the_matching_check() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.php", "a");
        let config = lint_config("echo all", false);
        let only = |c: &CheckToRun| c.id() == "php-lint";
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), &["a.php"], only);

        removal_after_run(&mut app, &mut tasks, dir.path());

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1, "one re-run");
    }

    /// #270: a removal of a path already gone when the run started (git
    /// listed it deleted) is what that run saw: dropped like an own write
    #[tokio::test]
    async fn test_watch_removal_absent_at_run_start_is_an_own_write() {
        let dir = tempfile::tempdir().unwrap();
        let config = lint_config("echo all", false);
        let only = |c: &CheckToRun| c.id() == "php-lint";
        let (mut app, mut tasks, _rx) = watch_app_with(config.clone(), dir.path(), &[], only);
        let listed = ChangedFiles {
            deleted: vec!["a.php".to_string()],
            ..app.changed_files.clone()
        };
        let selected = select_checks(&config, &listed, dir.path(), false).checks;
        let check = selected.into_iter().find(only).unwrap();
        assert_eq!(
            check.files,
            crate::checks::CheckFiles::RunAll,
            "full command"
        );
        app.replace_check(listed, check);

        removal_after_run(&mut app, &mut tasks, dir.path());

        assert!(app.run.watch_queue.is_empty());
        assert!(tasks.set.is_empty(), "nothing spawned");
    }

    /// [`git_watch_app`] with `php-lint` (`echo lint {files}`) on `a.php`
    /// and `b.php`, both committed, `b.php` changed (`a.php` too with
    /// `change_a`), then removed and its `--watch` batch sent
    fn removal_of_only_match_in_batch(
        dir: &Path,
        change_a: bool,
    ) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        let only = |c: &CheckToRun| c.id() == "php-lint";
        let files = &["a.php", "b.php"];
        let (mut app, mut tasks, rx) = git_watch_app(watch_config(), dir, files, only);
        write(dir, "a.php", "a");
        write(dir, "b.php", "b");
        git(dir, &["add", "a.php", "b.php"]);
        let identity = ["-c", "user.email=t@example.com", "-c", "user.name=t"];
        git(
            dir,
            &[&identity[..], &["commit", "-q", "-m", "php"]].concat(),
        );
        if change_a {
            write(dir, "a.php", "a changed");
        }
        write(dir, "b.php", "b changed");

        std::fs::remove_file(dir.join("b.php")).unwrap();
        handle_message(&mut app, touched(dir, &["b.php"]), &mut tasks);
        (app, tasks, rx)
    }

    /// #270: a batch whose only match of a `{files}` check is a deletion
    /// re-runs it after the refresh, on the changed files git still lists
    #[tokio::test]
    async fn test_watch_deletion_only_batch_reruns_on_remaining_files() {
        if crate::watch::tests::in_git_hook() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = removal_of_only_match_in_batch(dir.path(), true);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        let output = &app.results["php-lint"].output;
        assert!(output.contains("lint a.php"), "{output}");
        assert!(!output.contains("b.php"), "{output}");
    }

    /// #270: same with no changed file left: the refresh leaves the check
    /// skipped, shown, not run
    #[tokio::test]
    async fn test_watch_deletion_only_batch_shows_skipped_without_files_left() {
        if crate::watch::tests::in_git_hook() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = removal_of_only_match_in_batch(dir.path(), false);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            assert!(!matches!(e, TaskEvent::RetryResult(_)), "must not run");
            matches!(e, TaskEvent::UnrecordedResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Skipped);
    }

    /// The git refresh of a `--watch` run fails for a check the saves left
    /// skipped (deletion-only match): not run, the refresh failure shown and
    /// its previous result kept
    #[tokio::test]
    async fn test_watch_refresh_failure_keeps_skipped_saved_check_unrun() {
        if OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some()) {
            eprintln!("skipped: outer git env set (running inside a git hook)");
            return;
        }
        let dir = tempfile::tempdir().unwrap(); // not a repo: refresh fails
        write(dir.path(), "a.php", "a");
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.php"], |_| true);
        app.changed_files.base_ref = "main".to_string();

        std::fs::remove_file(dir.path().join("a.php")).unwrap();
        handle_message(&mut app, touched(dir.path(), &["a.php"]), &mut tasks);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            assert!(!matches!(e, TaskEvent::RetryResult(_)), "must not run");
            matches!(e, TaskEvent::UnrecordedResult(_))
        })
        .await;

        assert_refresh_failed(status_text(&app).unwrap());
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
    }

    /// Saving a discovery check's source in the run's selection, or a test
    /// it discovered, is covered by a run that started after the save
    #[rstest::rstest]
    #[case::source("src/a.php")]
    #[case::discovered_test("tests/aTest.php")]
    #[tokio::test]
    async fn test_watch_save_of_discovery_input_covered_by_owed_run(#[case] file: &str) {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "tests/aTest.php", "test");
        let (config, files) = (discovery_config(), &["src/a.php"]);
        let only = |c: &CheckToRun| c.id() == "phpunit";
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), files, only);
        owe(&mut app, "phpunit", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &[file]);
        handle_message(&mut app, batch, &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1);
        handle_message(&mut app, started("phpunit"), &mut tasks);
        let done = finished("phpunit", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert!(app.run.watch_queue.is_empty());
        assert!(tasks.set.is_empty(), "nothing spawned");
    }

    /// A command that takes no file list (no `{files}`, or one that expands
    /// to nothing for an always-run check) reads the tree: a run that
    /// started after the save covers it. One taking a list does not
    #[rstest::rstest]
    #[case::triggered("echo all", false, false)]
    #[case::always_run("echo all", true, false)]
    #[case::always_run_empty_files("echo gen {files}", true, false)]
    #[case::files("echo gen {files}", false, true)]
    #[tokio::test]
    async fn test_watch_save_before_run_start_covered_without_files_placeholder(
        #[case] command: &str,
        #[case] always_run: bool,
        #[case] reruns: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config = lint_config(command, always_run);
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &["b.php"]);
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        let status = &app.results["php-lint"].status;
        assert_eq!(*status == CheckStatus::Running, reruns, "{status:?}");
        assert_eq!(tasks.set.len(), usize::from(reruns));
        assert!(app.run.watch_queue.is_empty());
    }

    /// A command without `{files}` read the file too early when its content
    /// changed after the run started
    #[tokio::test]
    async fn test_watch_no_files_placeholder_reruns_for_change_after_run_start() {
        let dir = tempfile::tempdir().unwrap();
        let config = lint_config("echo all", false);
        let (mut app, mut tasks, _rx) = watch_app_with(config, dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &["b.php"]);
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        write(dir.path(), "b.php", "after the start");
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
    }

    /// A no-op rewrite during the owed run does not cancel it or re-run it
    #[tokio::test]
    async fn test_watch_noop_rewrite_during_owed_run_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["a.php"]), &mut tasks);
        spawn_cancellable(&mut tasks, "php-lint"); // the runner's run
        tokio::task::yield_now().await;
        handle_message(&mut app, started("php-lint"), &mut tasks);
        handle_message(&mut app, touched(dir.path(), &["a.php"]), &mut tasks);
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(rx.try_recv().is_err(), "runner's run not cancelled");
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);
        assert!(app.run.watch_queue.is_empty());
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert_eq!(tasks.set.len(), 1, "no re-run spawned");
    }

    /// Every saved file must be covered: content that changed after the
    /// run started, for any of them, re-runs
    #[rstest::rstest]
    #[case::first("a.php")]
    #[case::last("c.php")]
    #[tokio::test]
    async fn test_watch_change_after_owed_run_started_reruns(#[case] file: &str) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php", "c.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        let batch = saved(dir.path(), &["a.php", "c.php"]);
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("php-lint"), &mut tasks);
        write(dir.path(), file, "after the start");
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
        assert!(app.run.watch_queue.is_empty());
    }

    /// A batch held through the runner's run never cancels it; the new
    /// file then re-runs the check
    #[tokio::test]
    async fn test_watch_retained_batch_does_not_cancel_owed_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["b.php"]), &mut tasks);
        spawn_cancellable(&mut tasks, "php-lint"); // the runner's run
        tokio::task::yield_now().await;
        handle_message(&mut app, started("php-lint"), &mut tasks);
        let group = "fast".to_string();
        let msg = Message::RunnerEvent(RunnerEvent::GroupFinished { group });
        handle_message(&mut app, msg, &mut tasks);

        assert_eq!(app.run.watch_queue.len(), 1, "retained");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "runner's run not cancelled");
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 2, "re-run beside the runner's run");
    }

    /// A later batch during the owed run replaces the retained one, which
    /// then takes the running path: cancel, wait for the result, re-run
    #[tokio::test]
    async fn test_watch_later_batch_during_owed_run_restarts_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["b.php"]), &mut tasks);
        spawn_cancellable(&mut tasks, "php-lint"); // the runner's run
        tokio::task::yield_now().await;
        handle_message(&mut app, started("php-lint"), &mut tasks);
        handle_message(&mut app, saved(dir.path(), &["b.php"]), &mut tasks);

        assert!(app.run.watch_queue[0].cancel_sent);
        let stale = rx.recv().await.expect("cancelled result");
        handle_message(&mut app, Message::Task(stale), &mut tasks);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert!(app.run.watch_queue.is_empty());
    }

    /// 's' on a run holding an owed batch: a covered save stays dropped
    /// (the check shows cancelled); an uncovered one, or no run start to
    /// compare with (cancelled while queued), re-runs like any save on a
    /// cancelled check
    #[rstest::rstest]
    #[case::covered("a.php", true, false)]
    #[case::uncovered("b.php", true, true)]
    #[case::cancelled_while_queued("a.php", false, true)]
    #[tokio::test]
    async fn test_watch_owed_batch_of_cancelled_run(
        #[case] file: &str,
        #[case] ran: bool,
        #[case] reruns: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Queued);

        handle_message(&mut app, saved(dir.path(), &[file]), &mut tasks);
        if ran {
            handle_message(&mut app, started("php-lint"), &mut tasks);
        }
        let done = finished("php-lint", CheckStatus::Cancelled);
        handle_message(&mut app, done, &mut tasks);

        let status = &app.results["php-lint"].status;
        let expected = match reruns {
            true => CheckStatus::Running,
            false => CheckStatus::Cancelled,
        };
        assert_eq!(*status, expected);
        assert_eq!(tasks.set.len(), usize::from(reruns));
        assert!(app.run.watch_queue.is_empty());
    }

    /// A file gone at the run's start and still gone (a check's transient
    /// file), or unreadable both times, counts as unchanged; one that
    /// appears after the start re-runs
    #[rstest::rstest]
    #[case::still_missing(false, false)]
    #[case::still_unreadable(true, false)]
    #[case::created_after_start(false, true)]
    #[tokio::test]
    async fn test_watch_owed_save_of_file_missing_at_run_start(
        #[case] unreadable: bool,
        #[case] created: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.php");
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php"], |_| true);
        owe(&mut app, "php-lint", CheckStatus::Pending);

        handle_message(&mut app, saved(dir.path(), &["a.php"]), &mut tasks);
        std::fs::remove_file(&path).unwrap();
        if unreadable {
            std::fs::create_dir(&path).unwrap();
        }
        handle_message(&mut app, started("php-lint"), &mut tasks);
        if created {
            write(dir.path(), "a.php", "after the start");
        }
        let done = finished("php-lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(tasks.set.len(), usize::from(created));
        assert!(app.run.watch_queue.is_empty());
    }

    /// #261: a sibling's refresh must not make a pending check's snapshot
    /// claim files outside its own selection: the new source saved during
    /// the run is not in the command of the run the runner owes, so its
    /// tests re-run although the sibling's refreshed list holds it
    #[tokio::test]
    async fn test_watch_sibling_refresh_does_not_cover_saved_source() {
        if crate::watch::tests::in_git_hook() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/a.php", "a");
        write(dir.path(), "tests/aTest.php", "a test");
        write(dir.path(), "tests/bTest.php", "b test");
        let files = &["src/a.php"];
        let (mut app, mut tasks, mut rx) =
            git_watch_app(discovery_config(), dir.path(), files, |_| true);
        owe(&mut app, "phpunit", CheckStatus::Pending);

        let batch = saved_with(&app.config, dir.path(), &["src/b.php"]);
        handle_message(&mut app, batch, &mut tasks);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert!(app.changed_files.files.contains(&"src/b.php".to_string()));
        handle_message(&mut app, started("phpunit"), &mut tasks);
        let done = finished("phpunit", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.results["phpunit"].status, CheckStatus::Running);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        let output = &app.results["phpunit"].output;
        assert!(output.contains("tests/bTest.php"), "{output}");
    }

    /// A run start snapshots the file list its check was selected from,
    /// in the order of real runs (a re-run marks running, then its refresh
    /// replaces the check): not a sibling's refreshed list, its own from
    /// the run after its refresh, the restart's after 'R'
    #[tokio::test]
    async fn test_run_snapshot_uses_the_checks_own_selection() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "tests/aTest.php", "a test");
        write(dir.path(), "tests/bTest.php", "b test");
        write(dir.path(), "src/b.php", "b");
        let (config, files) = (discovery_config(), &["src/a.php"]);
        let (mut app, ..) = watch_app_with(config.clone(), dir.path(), files, |_| true);
        let selected = |files: &[&str]| {
            let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
            let base_ref = crate::git::CLI_FILES_BASE_REF.to_string();
            let changed = ChangedFiles {
                files,
                base_ref,
                ..Default::default()
            };
            let checks = select_checks(&config, &changed, dir.path(), false).checks;
            (changed, checks)
        };
        let (both, both_checks) = selected(&["src/a.php", "src/b.php"]);
        let check_of = |id: &str| both_checks.iter().find(|c| c.id() == id).unwrap().clone();
        let saved_b = || app::WatchRun::new(check_of("phpunit"), vec!["src/b.php".to_string()]);

        app.mark_running("php-lint");
        app.replace_check(both.clone(), check_of("php-lint"));
        app.set_retry_result(with_status("php-lint", CheckStatus::Passed));
        owe(&mut app, "phpunit", CheckStatus::Pending);
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "phpunit".to_string(),
        });
        assert!(!app.own_writes(&saved_b()), "sibling's list");

        app.set_retry_result(with_status("phpunit", CheckStatus::Passed));
        app.mark_running("phpunit");
        assert!(!app.own_writes(&saved_b()), "before its refresh");
        app.replace_check(both, check_of("phpunit"));
        app.set_retry_result(with_status("phpunit", CheckStatus::Passed));
        app.mark_running("phpunit");
        assert!(app.own_writes(&saved_b()), "its own list");

        let (one, one_checks) = selected(&["src/a.php"]);
        app.reset_for_retry(one, one_checks);
        app.handle_runner_event(RunnerEvent::CheckStarted {
            check_id: "phpunit".to_string(),
        });
        assert!(!app.own_writes(&saved_b()), "the restart's list");
    }

    /// A cached check is never owed (the runner skips it): a save re-runs
    /// it right away, its result stays recorded as any re-run's
    #[tokio::test]
    async fn test_watch_save_for_cached_check_reruns() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["a.php"], |_| true);
        app.run.all_finished = false;
        app.mark_cached(["php-lint"]);

        handle_message(&mut app, saved(dir.path(), &["a.php"]), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
    }

    /// A retained batch whose run left it uncovered waits for its group's
    /// busy setup like any other
    #[tokio::test]
    async fn test_watch_retained_batch_waits_for_group_setup() {
        let config = setup_config();
        let checks = vec![make_test_check("unit", "db"), make_test_check("lint", "db")];
        let mut app = make_test_app_with_checks(&config, checks);
        let (mut tasks, _rx) = make_test_tasks(&config);
        let batch = Message::Watch(WatchBatch {
            checks: vec![crate::watch::SavedCheck {
                check: make_test_check("lint", "db"),
                saved: vec!["src/Foo.php".to_string()],
            }],
        });
        handle_message(&mut app, batch, &mut tasks);
        handle_message(&mut app, started("lint"), &mut tasks);

        let done = finished("lint", CheckStatus::Passed);
        handle_message(&mut app, done, &mut tasks);

        assert_eq!(app.run.watch_queue.len(), 1, "still queued");
        assert!(tasks.set.is_empty());
        assert_eq!(app.results["lint"].status, CheckStatus::Passed);
    }

    /// A save for a check the runner owes runs once the run ended with the
    /// check still pending (its group setup failed)
    #[tokio::test]
    async fn test_watch_save_for_runner_owed_check_runs_if_run_ends_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.run.all_finished = false;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Pending;

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1);
        let finished = Message::RunnerEvent(RunnerEvent::AllFinished);
        handle_message(&mut app, finished, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
        assert!(app.run.watch_queue.is_empty());
    }

    /// #152: a save for a check the runner owes, which a failed pre-command
    /// then kept from running (not run), runs once the run ended
    #[tokio::test]
    async fn test_watch_save_for_runner_owed_check_runs_if_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.run.all_finished = false;
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Pending;
        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1);

        let result = CheckResult::blocked("php-lint", DB_FAILED);
        let blocked = Message::RunnerEvent(RunnerEvent::CheckFinished { result });
        handle_message(&mut app, blocked, &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1, "kept until the run ends");
        let finished = Message::RunnerEvent(RunnerEvent::AllFinished);
        handle_message(&mut app, finished, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
        assert!(app.run.watch_queue.is_empty());
    }

    /// A pending check the finished run left behind (stopped by a failed
    /// group setup) does re-run
    #[tokio::test]
    async fn test_watch_runs_pending_check_of_finished_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Pending;

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
    }

    /// A check whose group pre-commands the runner still owes waits queued
    #[tokio::test]
    async fn test_watch_waits_for_group_setup() {
        let config = setup_config();
        let checks = vec![make_test_check("unit", "db"), make_test_check("lint", "db")];
        let mut app = make_test_app_with_checks(&config, checks);
        app.mark_cached(["lint"]);
        let (mut tasks, _rx) = make_test_tasks(&config);

        let batch = Message::Watch(WatchBatch {
            checks: vec![crate::watch::SavedCheck {
                check: make_test_check("lint", "db"),
                saved: vec!["src/Foo.php".to_string()],
            }],
        });
        handle_message(&mut app, batch, &mut tasks);

        assert!(tasks.set.is_empty());
        assert!(app.results["lint"].cached, "not started");
        assert_eq!(app.run.watch_queue.len(), 1, "still queued");
    }

    /// A check the refresh no longer runs automatically (its file is no
    /// longer changed) shows skipped instead of running
    #[tokio::test]
    async fn test_watch_shows_skipped_when_refresh_drops_files() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.yaml"], |_| true);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Skipped);

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);

        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            assert!(!matches!(e, TaskEvent::RetryResult(_)), "must not run");
            matches!(e, TaskEvent::UnrecordedResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Skipped);
    }
    /// The git refresh of a `--watch` run fails: the check runs as the save
    /// selected it, never as listed (here on-demand)
    #[tokio::test]
    async fn test_watch_refresh_failure_runs_saved_check() {
        if OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some()) {
            eprintln!("skipped: outer git env set (running inside a git hook)");
            return;
        }
        let dir = tempfile::tempdir().unwrap(); // not a repo: refresh fails
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.changed_files.base_ref = "main".to_string();
        let listed = app
            .checks
            .iter_mut()
            .find(|c| c.id() == "php-lint")
            .unwrap();
        listed.files = crate::checks::CheckFiles::OnDemand;
        listed.resolved_command = "echo listed".to_string();
        app.results
            .insert("php-lint".to_string(), CheckResult::on_demand("php-lint"));

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;

        assert_refresh_failed(status_text(&app).unwrap());
        let result = &app.results["php-lint"];
        assert_eq!(result.status, CheckStatus::Passed);
        assert!(
            result.output.contains("lint src/Foo.php"),
            "{}",
            result.output
        );
        assert!(!result.output.contains("listed"), "{}", result.output);
    }

    /// No `--watch` run starts while a fix ('x') or fix-all ('X') edits
    /// files; queued ones start once it is done
    #[rstest::rstest]
    #[case::fix(false)]
    #[case::fix_all(true)]
    #[tokio::test]
    async fn test_watch_waits_for_fix(#[case] all: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        match all {
            true => app.start_fix_all(1),
            false => app.start_fix(),
        }

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        assert!(tasks.set.is_empty());
        assert_eq!(app.run.watch_queue.len(), 1);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);

        let done = match all {
            true => TaskEvent::FixAllDone,
            false => TaskEvent::FixResult(with_status("yaml-lint", CheckStatus::Failed)),
        };
        handle_message(&mut app, Message::Task(done), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert!(app.run.watch_queue.is_empty());
    }

    /// A save while a fix verification runs neither cancels it nor starts
    /// a run beside it; the re-run starts after the verification's result
    #[tokio::test]
    async fn test_watch_waits_for_fix_verification_without_cancelling_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        verify_fixes(&mut app, &mut tasks, vec!["php-lint".to_string()]);
        assert!(app.fixing());

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1);
        assert_eq!(tasks.set.len(), 1, "only the verification");

        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            let cancelled =
                matches!(e, TaskEvent::RetryResult(r) if r.status == CheckStatus::Cancelled);
            assert!(!cancelled, "verification cancelled");
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert!(!app.fixing());
        assert_eq!(
            app.results["php-lint"].status,
            CheckStatus::Running,
            "re-run started"
        );
        assert!(app.run.watch_queue.is_empty());
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
    }

    /// `--watch` runs keep the group's concurrency: `parallel: false` (or
    /// `max_parallel: 1`) runs one at a time, the next on the first's result
    #[rstest::rstest]
    #[case::not_parallel("parallel: false")]
    #[case::max_parallel("parallel: true\n    max_parallel: 1")]
    #[tokio::test]
    async fn test_watch_runs_respect_group_concurrency(#[case] group: &str) {
        let config = marker_config(group);
        let dir = tempfile::tempdir().unwrap();
        let files = &["src/Foo.php"];
        let (mut app, mut tasks, mut rx) =
            watch_app_with(config.clone(), dir.path(), files, |_| true);

        let batch = saved_with(&config, dir.path(), files);
        handle_message(&mut app, batch, &mut tasks);

        assert_eq!(app.results["a"].status, CheckStatus::Running);
        assert_eq!(app.results["b"].status, CheckStatus::Passed, "waits");
        assert_eq!(app.run.watch_queue.len(), 1);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["a"].status, CheckStatus::Passed);
        assert_eq!(
            app.results["b"].status,
            CheckStatus::Running,
            "started on a's result"
        );
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["b"].status, CheckStatus::Passed);
    }

    /// A save right after a check finished re-runs it when the content
    /// differs from what its latest run started with (no time window); a
    /// touch / same bytes does not
    #[rstest::rstest]
    #[case::changed("b", true)]
    #[case::same_bytes("a", false)]
    #[tokio::test]
    async fn test_watch_reruns_finished_check_only_for_changed_content(
        #[case] content: &str,
        #[case] reruns: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/Foo.php", "a");
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.mark_running("php-lint");
        app.set_retry_result(with_status("php-lint", CheckStatus::Passed));

        write(dir.path(), "src/Foo.php", content);
        handle_message(&mut app, touched(dir.path(), &["src/Foo.php"]), &mut tasks);

        let status = &app.results["php-lint"].status;
        assert_eq!(*status == CheckStatus::Running, reruns, "{status:?}");
        assert_eq!(tasks.set.len(), usize::from(reruns));
        assert!(app.run.watch_queue.is_empty());
    }

    /// A save made during a check's run re-runs it when its batch is
    /// handled after the check finished (#222)
    #[tokio::test]
    async fn test_watch_reruns_finished_check_saved_during_its_run() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/Foo.php", "a");
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.mark_running("php-lint");
        write(dir.path(), "src/Foo.php", "b");
        app.set_retry_result(with_status("php-lint", CheckStatus::Passed));

        handle_message(&mut app, touched(dir.path(), &["src/Foo.php"]), &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        assert_eq!(tasks.set.len(), 1);
    }

    /// A check writing a repo file during its run re-runs once for the
    /// changed file; rewriting it identically neither cancels that re-run
    /// nor re-runs it again
    #[tokio::test]
    async fn test_watch_self_writing_check_converges() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/Foo.php", "a");
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        let generated = &["Gen.php"];
        app.mark_running("php-lint");
        write(dir.path(), "Gen.php", "generated");
        app.set_retry_result(with_status("php-lint", CheckStatus::Passed));

        handle_message(&mut app, touched(dir.path(), generated), &mut tasks);
        assert_eq!(
            app.results["php-lint"].status,
            CheckStatus::Running,
            "re-run for the new file"
        );

        write(dir.path(), "Gen.php", "generated"); // the re-run rewrites it
        handle_message(&mut app, touched(dir.path(), generated), &mut tasks);
        assert!(app.run.watch_queue.is_empty(), "re-run not cancelled");
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);

        handle_message(&mut app, touched(dir.path(), generated), &mut tasks);
        assert_eq!(
            app.results["php-lint"].status,
            CheckStatus::Passed,
            "not re-run again"
        );
        assert!(app.run.watch_queue.is_empty());
    }

    /// 'x' with verification: the fix's writes, seen during or after the
    /// verification, start no extra `--watch` run
    #[tokio::test]
    async fn test_watch_ignores_fix_writes_after_verification() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/Foo.php", "broken");
        let only_php = |c: &CheckToRun| c.id() == "php-lint";
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], only_php);
        let check = app
            .checks
            .iter_mut()
            .find(|c| c.id() == "php-lint")
            .unwrap();
        check.resolved_fix_command = Some("printf fixed > src/Foo.php".to_string());
        app.results.get_mut("php-lint").unwrap().status = CheckStatus::Failed;
        app.fix.verify = true;
        let fixed = &["src/Foo.php"];

        handle_fix_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::FixResult(_))
        })
        .await;
        let content = std::fs::read_to_string(dir.path().join("src/Foo.php")).unwrap();
        assert_eq!(content, "fixed");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
        handle_message(&mut app, touched(dir.path(), fixed), &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;

        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(app.run.watch_queue.is_empty(), "no extra run");
        handle_message(&mut app, touched(dir.path(), fixed), &mut tasks);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(app.run.watch_queue.is_empty());
    }

    /// Queued `--watch` runs are only looked at on messages that can let
    /// them start: not ticks, stats, keys, status expiry or output chunks
    #[tokio::test]
    async fn test_watch_runs_start_only_on_waking_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, _rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        let check = app.checks.iter().find(|c| c.id() == "php-lint").unwrap();
        let saved = vec!["src/Foo.php".to_string()];
        app.run
            .watch_queue
            .push(app::WatchRun::new(check.clone(), saved));
        let stats = SystemStats {
            cpu_usage: 0.0,
            mem_used: 0,
            mem_total: 0,
        };
        let output = RunnerEvent::CheckOutput {
            check_id: "yaml-lint".to_string(),
            stdout: "x".to_string(),
            stderr: String::new(),
        };
        let idle = [
            Message::Tick,
            Message::SystemStats(stats),
            Message::StatusExpired,
            Message::Resize,
            Message::KeyPress(press(KeyCode::Char('y'), KeyModifiers::NONE)),
            Message::RunnerEvent(output.clone()),
            Message::Task(TaskEvent::Output(output)),
        ];

        for msg in idle {
            handle_message(&mut app, msg, &mut tasks);
            assert_eq!(app.run.watch_queue.len(), 1);
            assert!(tasks.set.is_empty());
        }
        let group = "fast".to_string();
        let msg = Message::RunnerEvent(RunnerEvent::GroupFinished { group });
        handle_message(&mut app, msg, &mut tasks);

        assert_eq!(app.results["php-lint"].status, CheckStatus::Running);
    }

    /// A running check is cancelled once per queued re-run, not on every
    /// later message (a later run of it would be cancelled too)
    #[tokio::test]
    async fn test_watch_cancels_running_check_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["src/Foo.php"], |_| true);
        app.mark_running("php-lint");
        spawn_cancellable(&mut tasks, "php-lint");
        tokio::task::yield_now().await;

        handle_message(&mut app, saved(dir.path(), &["src/Foo.php"]), &mut tasks);
        let stale = rx.recv().await.expect("cancelled result");
        assert!(matches!(&stale, TaskEvent::RetryResult(r) if r.status == CheckStatus::Cancelled));
        spawn_cancellable(&mut tasks, "php-lint"); // registered before the result lands
        tokio::task::yield_now().await;
        let group = "fast".to_string();
        let msg = Message::RunnerEvent(RunnerEvent::GroupFinished { group });
        handle_message(&mut app, msg, &mut tasks);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "cancelled again");
        assert!(app.run.watch_queue[0].cancel_sent);
    }

    /// Edge case: local-mode group `fast` (`GROUP` replaced with `group`)
    /// whose checks `a` and `b`, triggered by PHP files, add a line to their
    /// `<id>.ran` file ([`command_runs`]); on-demand with no changed PHP file
    fn marker_config(group: &str) -> CiConfig {
        let yaml = r#"
version: 2
runner: local
local: { shell: sh }
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  php: { pattern: '\.php$' }
checks:
  fast:
    GROUP
    checks:
      a: { name: A, command: "echo ran >> a.ran", triggers: { file_pattern: php } }
      b: { name: B, command: "echo ran >> b.ran", triggers: { file_pattern: php } }
"#;
        serde_yaml::from_str(&yaml.replace("GROUP", group)).unwrap()
    }

    /// [`watch_app_with`] on [`marker_config`] with `file` changed; `a` is
    /// selected
    fn marker_app(dir: &Path, file: &str) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        watch_app_with(marker_config("parallel: true"), dir, &[file], |_| true)
    }

    /// [`fixable_app`] with verification, whose failed checks `ids` add a
    /// line to their `<id>.ran` file when re-run ([`command_runs`])
    fn marker_fixable_app(dir: &Path, ids: &[&str]) -> (App, Tasks, mpsc::Receiver<TaskEvent>) {
        let fixes: Vec<(&str, &str)> = ids.iter().map(|id| (*id, "true")).collect();
        let (mut app, tasks, rx) = fixable_app(dir, &fixes, true);
        for check in &mut app.checks {
            check.resolved_command = format!("echo ran >> {}.ran", check.id());
        }
        (app, tasks, rx)
    }

    /// How many times the command of marker check `id` ran in `dir`
    fn command_runs(dir: &Path, id: &str) -> usize {
        let log = std::fs::read_to_string(dir.join(format!("{id}.ran")));
        log.map_or(0, |log| log.lines().count())
    }

    /// Let every task end, then handle the events they sent
    async fn settle(app: &mut App, tasks: &mut Tasks, rx: &mut mpsc::Receiver<TaskEvent>) {
        while tasks.set.join_next().await.is_some() {}
        while let Ok(event) = rx.try_recv() {
            handle_message(app, Message::Task(event), tasks);
        }
    }

    /// #262: `s` in the same tick as `r`, before the spawned task was polled
    #[tokio::test]
    async fn review_cancel_immediately_after_retry_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = watch_app(dir.path(), &["a.php"], |_| true);
        assert_eq!(app.selected_check().unwrap().id(), "php-lint");
        handle_retry_selected(&mut app, &mut tasks);
        assert!(app.selected_capabilities().can_cancel);
        // Both key messages can be ready before the spawned future is polled.
        handle_cancel_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(
            app.results["php-lint"].status,
            CheckStatus::Cancelled,
            "accepted cancel must prevent the retry from completing successfully"
        );
    }

    /// #262: a cancel before the task started keeps the command from
    /// running, it does not only change the shown result
    #[tokio::test]
    async fn test_cancel_before_start_prevents_command() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.php");

        handle_retry_selected(&mut app, &mut tasks);
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(command_runs(dir.path(), "a"), 0, "command ran");
        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
    }

    /// #262: the other ways to start a task behave like 'r'
    #[rstest::rstest]
    #[case::on_demand('t', KeyModifiers::NONE)]
    #[case::all_files('A', KeyModifiers::SHIFT)]
    #[tokio::test]
    async fn test_cancel_before_start_of_on_demand_check_prevents_command(
        #[case] c: char,
        #[case] modifiers: KeyModifiers,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.yaml");
        assert_eq!(app.results["a"].status, CheckStatus::OnDemand);

        handle_key_event(&mut app, press(KeyCode::Char(c), modifiers), &mut tasks);
        assert!(app.selected_capabilities().can_cancel);
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(command_runs(dir.path(), "a"), 0, "command ran");
        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
    }

    /// #262: the cancelled result of 'A' clears its footer progress
    #[tokio::test]
    async fn test_cancel_before_start_of_all_files_run_clears_progress() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.php");

        handle_run_all_files(&mut app, &mut tasks);
        assert_eq!(status_text(&app), Some("Running for all files..."));
        handle_cancel_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::UnrecordedResult(_))
        })
        .await;

        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
        assert_eq!(command_runs(dir.path(), "a"), 0, "command ran");
        assert_eq!(status_text(&app), None, "progress cleared");
    }

    /// #262: `verify_fixes`, then 's' before its task was polled
    #[tokio::test]
    async fn test_cancel_before_start_of_fix_verification_prevents_command() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_fixable_app(dir.path(), &["php-lint"]);

        verify_fixes(&mut app, &mut tasks, vec!["php-lint".to_string()]);
        assert!(app.selected_capabilities().can_cancel);
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(command_runs(dir.path(), "php-lint"), 0, "command ran");
        assert_eq!(app.results["php-lint"].status, CheckStatus::Cancelled);
        assert!(!app.fixing());
    }

    /// #262: cancelling a verification waiting for its turn, before the
    /// task was polled, spares the one ahead of it
    #[tokio::test]
    async fn test_cancel_before_start_of_second_verification_leaves_first() {
        let dir = tempfile::tempdir().unwrap();
        let ids = ["php-lint", "phpstan"];
        let (mut app, mut tasks, mut rx) = marker_fixable_app(dir.path(), &ids);

        verify_fixes(&mut app, &mut tasks, ids.map(String::from).to_vec());
        app.select_last();
        assert_eq!(app.selected_check().unwrap().id(), "phpstan");
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(command_runs(dir.path(), "phpstan"), 0, "cancelled one ran");
        assert_eq!(app.results["phpstan"].status, CheckStatus::Cancelled);
        assert_eq!(command_runs(dir.path(), "php-lint"), 1);
        assert_eq!(app.results["php-lint"].status, CheckStatus::Passed);
        assert!(!app.fixing());
    }

    /// #262: cancelling, before the start, the verification that owns its
    /// group's pre-commands: they never ran, so the group's next verification
    /// fails without running; the claim is released
    #[tokio::test]
    async fn test_cancel_before_start_of_verification_owning_group_setup() {
        let dir = tempfile::tempdir().unwrap();
        let group = r#"pre_commands: [{ name: seed, command: "echo seeded > seeded" }]"#;
        let config = marker_config(group);
        let (mut app, mut tasks, mut rx) = watch_app_with(config, dir.path(), &["a.php"], |_| true);
        for id in ["a", "b"] {
            app.results.get_mut(id).unwrap().status = CheckStatus::Failed;
        }
        app.select_last();
        app.previous_check();
        assert_eq!(app.selected_check().unwrap().id(), "a");

        let ids = vec!["a".to_string(), "b".to_string()];
        verify_fixes(&mut app, &mut tasks, ids);
        assert!(app.run.setup_claims.contains_key("a"));
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert!(!dir.path().join("seeded").exists(), "pre-command ran");
        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
        assert_eq!(command_runs(dir.path(), "a"), 0, "cancelled one ran");
        let blocked = &app.results["b"];
        assert_eq!(blocked.status, CheckStatus::Failed);
        assert!(blocked.not_run);
        assert_eq!(blocked.output, SetupFailure::cancelled_reason("fast"));
        assert_eq!(command_runs(dir.path(), "b"), 0, "blocked one ran");
        assert!(!app.fixing());
        assert!(app.run.setup_claims.is_empty(), "claim released");
    }

    /// #262: `tokio::select!` polls in random order unless biased: a cancel
    /// received before the start must win every time, without the run being
    /// polled at all (it would report `CheckStarted` first)
    #[tokio::test]
    async fn test_cancel_before_start_wins_every_round() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.php");

        for round in 0..32 {
            handle_run_all_files(&mut app, &mut tasks);
            handle_cancel_selected(&mut app, &mut tasks);
            handle_until(&mut app, &mut tasks, &mut rx, |e| {
                let started = matches!(e, TaskEvent::Output(RunnerEvent::CheckStarted { .. }));
                assert!(!started, "run polled despite the cancel");
                matches!(e, TaskEvent::UnrecordedResult(_))
            })
            .await;
            let status = &app.results["a"].status;
            assert_eq!(*status, CheckStatus::Cancelled, "round {round}");
        }

        settle(&mut app, &mut tasks, &mut rx).await;
        assert_eq!(command_runs(dir.path(), "a"), 0, "command ran");
    }

    /// #262: a cancel belongs to one execution: the next run of the check
    /// is not cancelled by it
    #[tokio::test]
    async fn test_cancel_before_start_does_not_spill_into_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.php");

        handle_retry_selected(&mut app, &mut tasks);
        handle_cancel_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
        assert_eq!(command_runs(dir.path(), "a"), 0, "command ran");

        handle_retry_selected(&mut app, &mut tasks);
        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["a"].status, CheckStatus::Passed);
        assert_eq!(command_runs(dir.path(), "a"), 1);
    }

    /// #262: cancelling one of two checks started in the same tick leaves
    /// the other one running
    #[tokio::test]
    async fn test_cancel_before_start_leaves_sibling_running() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut tasks, mut rx) = marker_app(dir.path(), "a.php");

        handle_retry_selected(&mut app, &mut tasks);
        app.next_check();
        assert_eq!(app.selected_check().unwrap().id(), "b");
        handle_retry_selected(&mut app, &mut tasks);
        app.previous_check();
        assert_eq!(app.selected_check().unwrap().id(), "a");
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
        assert_eq!(command_runs(dir.path(), "a"), 0, "cancelled one ran");
        assert_eq!(app.results["b"].status, CheckStatus::Passed);
        assert_eq!(command_runs(dir.path(), "b"), 1);
    }

    /// #262: a single run owning its group's pre-commands, cancelled before
    /// the start: they never ran, the claim is released and the next run
    /// claims and runs them
    #[rstest::rstest]
    #[case::retry("a.php", 'r')]
    #[case::on_demand("a.yaml", 't')]
    #[tokio::test]
    async fn test_cancel_before_start_releases_group_setup(#[case] file: &str, #[case] key: char) {
        let dir = tempfile::tempdir().unwrap();
        let group = r#"pre_commands: [{ name: seed, command: "echo seeded > seeded" }]"#;
        let config = marker_config(group);
        let (mut app, mut tasks, mut rx) =
            watch_app_with(config, dir.path(), &[file], |c| c.id() == "a");
        app.select_last();
        assert_eq!(app.selected_check().unwrap().id(), "a");
        assert_eq!(app.group_setup("fast"), GroupSetup::Run);
        let seeded = dir.path().join("seeded");

        let key = press(KeyCode::Char(key), KeyModifiers::NONE);
        handle_key_event(&mut app, key, &mut tasks);
        assert!(app.run.setup_claims.contains_key("a"));
        handle_cancel_selected(&mut app, &mut tasks);
        settle(&mut app, &mut tasks, &mut rx).await;

        assert_eq!(app.results["a"].status, CheckStatus::Cancelled);
        assert!(!seeded.exists(), "pre-command ran");
        assert!(app.run.setup_claims.is_empty(), "claim released");

        handle_retry_selected(&mut app, &mut tasks);
        assert!(app.run.setup_claims.contains_key("a"), "claimed again");
        settle(&mut app, &mut tasks, &mut rx).await;

        assert!(seeded.exists(), "next run runs the pre-commands");
        assert_eq!(app.results["a"].status, CheckStatus::Passed);
        assert_eq!(command_runs(dir.path(), "a"), 1);
    }

    /// #262: a second save with new content before the first save's re-run
    /// was polled: that run is cancelled without its command running, the
    /// queued re-run then starts on its result
    #[tokio::test]
    async fn test_watch_second_save_cancels_rerun_not_started_yet() {
        let dir = tempfile::tempdir().unwrap();
        let config = marker_config("parallel: true");
        let files = &["a.php"];
        let (mut app, mut tasks, mut rx) =
            watch_app_with(config.clone(), dir.path(), files, |c| c.id() == "a");

        write(dir.path(), "a.php", "first save");
        let batch = touched_with(&config, dir.path(), files);
        handle_message(&mut app, batch, &mut tasks);
        assert_eq!(app.results["a"].status, CheckStatus::Running);

        write(dir.path(), "a.php", "second save");
        let batch = touched_with(&config, dir.path(), files);
        handle_message(&mut app, batch, &mut tasks);
        assert_eq!(app.run.watch_queue.len(), 1, "waits for the cancel");

        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            if let TaskEvent::RetryResult(result) = e {
                assert_eq!(result.status, CheckStatus::Cancelled, "cancel was lost");
            }
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(
            command_runs(dir.path(), "a"),
            0,
            "first re-run's command ran"
        );
        assert_eq!(
            app.results["a"].status,
            CheckStatus::Running,
            "queued re-run started"
        );
        assert!(app.run.watch_queue.is_empty());

        handle_until(&mut app, &mut tasks, &mut rx, |e| {
            matches!(e, TaskEvent::RetryResult(_))
        })
        .await;
        assert_eq!(app.results["a"].status, CheckStatus::Passed);
        assert_eq!(command_runs(dir.path(), "a"), 1);
        assert!(app.run.watch_queue.is_empty());
    }
}
