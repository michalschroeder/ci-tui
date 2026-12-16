//! Check execution (Docker or local host) with event streaming.
//!
//! This module handles the actual execution of CI checks. [`ExecTarget`] picks
//! the mode: Docker (see [`resolve_service`]: `docker exec` into a compose
//! service's running container, else `docker compose run`; `docker run` of
//! `docker.image` in plain-image mode) or local host (`shell -c`). Lifecycle events
//! ([`RunnerEvent`]) go through async channels; while a check runs its output
//! is streamed as batched [`RunnerEvent::CheckOutput`] chunks (see
//! [`OutputSink`]). The final [`RunnerEvent::CheckFinished`] result stays
//! authoritative (truncated, Docker warnings filtered in compose mode; a
//! timed-out command keeps the output streamed until it expired).
//!
//! # Key Types
//!
//! - [`CheckRunner`]: Orchestrates check execution with parallel/sequential support
//! - [`CheckResult`]: Result of executing a check including output and timing
//! - [`CheckStatus`]: Current status of a check (Pending, Running, Passed, TimedOut, etc.)
//! - [`RunnerEvent`]: Events emitted during execution for UI updates
//! - [`CancelRegistry`] / [`CancelSwitch`]: Per-execution cancel switches (TUI `s` key)
//!
//! # Process cleanup
//!
//! A command that does not finish normally (cancel, timeout, or its task
//! aborted/dropped on quit or retry-all) is cleaned up by drop guards:
//! [`RealCommandExecutor`] kills the command's whole process group, and a
//! `docker run` / `docker compose run` container (always started with a
//! unique `--name`) gets a `docker kill`. LIMITATION: for `docker exec` only the local client dies;
//! the process inside the container keeps running until it exits.
//!
//! A command whose shell exited is done: it finishes with the shell's exit
//! status after at most [`EXIT_GRACE`] even while something it backgrounded
//! (`server &`) still holds the output pipes, and its background processes
//! are left alone, by a later cancel / timeout / drop too. Their output past
//! the grace is read and discarded by a detached task (closing the pipes
//! would kill them at their next write, SIGPIPE).
//!
//! # Key Functions
//!
//! - [`run_single_check`]: Execute a single check (for retry operations)

use crate::checks::{CheckToRun, Severity};
use crate::config::{
    CiConfig, ComposeConfig, DockerConfig, DockerMode, ImageConfig, OnFailure, PreCommand,
};
use crate::utils::shell::quote;
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Local};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Output from executing a command
#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Max delay between streamed [`RunnerEvent::CheckOutput`] chunks: output is
/// batched per interval (and flushed on exit), not sent per line
pub const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How long [`read_streaming`] keeps reading after the command's shell
/// exited while something it backgrounded still holds the output pipes
const EXIT_GRACE: Duration = Duration::from_millis(200);

/// Where a running command's live output chunks go: a
/// [`RunnerEvent::CheckOutput`] for one check, or nowhere ([`Self::none`]:
/// pre-commands, fixes, simple mode). Every command runs through
/// [`run_capped`] with a sink derived from the caller's (pre-commands:
/// [`Self::none`]) by [`Self::for_command`]: Docker warning lines dropped
/// for a command `docker compose` runs, and under a timeout a copy of the
/// chunks kept, so a timed-out command's output so far is not lost. It also
/// carries the shell's exit to [`execute_with_timeout`]
/// ([`Self::shell_exited`]), on a flag of that call's own.
#[derive(Clone, Default, Debug)]
pub struct OutputSink {
    /// Check id and channel of the live chunks
    live: Option<(String, mpsc::Sender<RunnerEvent>)>,
    /// Drop [`is_docker_warning`] lines from stderr chunks
    filter_docker_warnings: bool,
    /// Copy of the chunks sent: (stdout, stderr), each kept to its last
    /// `.1` lines ([`Tail::push`])
    capture: Option<(CapturedOutput, usize)>,
    /// Set once the command's shell exited ([`Self::mark_exited`]); fresh
    /// per [`execute_with_timeout`] call ([`Self::with_own_exit_flag`])
    exited: Arc<AtomicBool>,
}

/// (stdout, stderr) chunks an [`OutputSink`] captured, shared with its clones
type CapturedOutput = Arc<Mutex<(Tail, Tail)>>;

impl OutputSink {
    /// Discard live output
    pub fn none() -> Self {
        Self::default()
    }

    /// Stream live output of `check_id` to `tx`
    pub fn new(check_id: impl Into<String>, tx: mpsc::Sender<RunnerEvent>) -> Self {
        Self {
            live: Some((check_id.into(), tx)),
            ..Self::default()
        }
    }

    /// True if output chunks go somewhere (live or captured)
    pub fn is_some(&self) -> bool {
        self.live.is_some() || self.capture.is_some()
    }

    /// This sink for a command: Docker warning lines dropped from stderr
    /// chunks when `filter_docker_warnings` (`docker compose` runs it,
    /// [`ExecTarget::filters_docker_warnings`]); with `capture_lines`, the
    /// chunks are also kept, the last that many lines per stream
    /// ([`Self::captured`]).
    fn for_command(&self, filter_docker_warnings: bool, capture_lines: Option<usize>) -> Self {
        Self {
            live: self.live.clone(),
            filter_docker_warnings,
            capture: capture_lines.map(|lines| (Arc::default(), lines)),
            ..Self::default()
        }
    }

    /// Record that the command's shell exited: its run only has the
    /// bounded [`EXIT_GRACE`] drain left ([`read_streaming`])
    fn mark_exited(&self) {
        self.exited.store(true, Ordering::Release);
    }

    /// True once the command's shell exited ([`Self::mark_exited`])
    fn shell_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// True if chunks are captured ([`Self::for_command`] with a cap)
    fn captures(&self) -> bool {
        self.capture.is_some()
    }

    /// Capture one chunk (Docker warning lines dropped from `stderr` when
    /// this sink drops them) without sending it live: the output a command
    /// left unsent when its run was dropped (timeout), see [`read_streaming`]
    fn capture(&self, stdout: &str, stderr: String) {
        self.keep(stdout, &self.filtered(stderr));
    }

    /// `stderr` without Docker warning lines when this sink drops them
    fn filtered(&self, stderr: String) -> String {
        if !self.filter_docker_warnings {
            return stderr;
        }
        stderr
            .split_inclusive('\n')
            .filter(|line| !is_docker_warning(line))
            .collect()
    }

    /// Append a filtered chunk to the capture, if any
    fn keep(&self, stdout: &str, stderr: &str) {
        if let Some((buf, max_lines)) = &self.capture {
            let mut buf = buf.lock().unwrap_or_else(|e| e.into_inner());
            buf.0.push(stdout, *max_lines);
            buf.1.push(stderr, *max_lines);
        }
    }

    /// (stdout, stderr) captured so far; empty without a capture
    fn captured(&self) -> (Tail, Tail) {
        match &self.capture {
            Some((buf, _)) => buf.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            None => Default::default(),
        }
    }

    /// Send one chunk (Docker warning lines dropped from `stderr` when this
    /// sink drops them), capturing it when the sink captures. Skipped when empty; send
    /// errors (receiver gone) are ignored.
    pub async fn send(&self, stdout: String, stderr: String) {
        if let Some(delivery) = self.delivery(stdout, stderr) {
            delivery.await;
        }
    }

    /// [`Self::send`] split in two: filters and captures the chunk now,
    /// returns the live send still to await (`None`: nothing to send). Owns
    /// its data, so [`read_streaming`] polls it beside its reads.
    fn delivery(&self, stdout: String, stderr: String) -> Option<Delivery> {
        let stderr = self.filtered(stderr);
        if stdout.is_empty() && stderr.is_empty() {
            return None;
        }
        self.keep(&stdout, &stderr);
        let (check_id, tx) = self.live.clone()?;
        Some(Box::pin(async move {
            let _ = tx
                .send(RunnerEvent::CheckOutput {
                    check_id,
                    stdout,
                    stderr,
                })
                .await;
        }))
    }

    /// This sink with its own exit flag: one per [`execute_with_timeout`]
    /// call, so a reused or cloned sink never carries another run's exit
    fn with_own_exit_flag(&self) -> Self {
        Self {
            exited: Arc::default(),
            ..self.clone()
        }
    }
}

/// A live output chunk being sent ([`OutputSink::delivery`]); dropping it
/// drops the chunk, never the bytes in the command's result
type Delivery = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// Trait for executing commands, allowing mock implementations in tests
#[cfg_attr(any(test, feature = "test"), mockall::automock)]
#[async_trait]
pub trait CommandExecutor: Send + Sync {
    /// Execute a shell command and return the output. Implementations may
    /// stream output chunks to `sink` while it runs; the returned output is
    /// complete either way.
    async fn execute(&self, command: &str, working_dir: &Path, sink: &OutputSink) -> CommandOutput;

    /// Id of the first running container of compose `service`: `docker
    /// compose --project-directory <project_dir> ps --status running
    /// <service>`, run in `working_dir`, skipping one-off `docker compose
    /// run` containers. `None` when none runs or the command fails.
    fn running_container(
        &self,
        project_dir: &str,
        service: &str,
        working_dir: &Path,
    ) -> Option<String>;

    /// Kill a Docker container (best effort; errors ignored). Called when a
    /// `docker run` / `docker compose run` command is cancelled, times out or
    /// is dropped.
    fn kill_container(&self, name: &str);
}

/// Production implementation of CommandExecutor
pub struct RealCommandExecutor;

#[async_trait]
impl CommandExecutor for RealCommandExecutor {
    async fn execute(&self, command: &str, working_dir: &Path, sink: &OutputSink) -> CommandOutput {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(working_dir)
            // Null stdin: a child outside the terminal's foreground group
            // must not read the TTY (SIGTTIN)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Own process group, so cancel/timeout/drop can kill the whole tree
        // (kill_on_drop alone only kills `sh`)
        #[cfg(unix)]
        cmd.process_group(0);

        let output = match cmd.spawn() {
            Ok(mut child) => {
                // Disarmed once `sh` exited: anything it backgrounded is left alone
                let mut group = ProcessGroupGuard(child.id());
                read_streaming(&mut child, &mut group, sink).await
            }
            Err(e) => Err(e),
        };

        match output {
            Ok((status, stdout, stderr)) => CommandOutput {
                success: status.success(),
                stdout: bytes_to_string(stdout),
                stderr: bytes_to_string(stderr),
            },
            Err(e) => CommandOutput {
                success: false,
                stdout: String::new(),
                // Whole command is one `sh -c` arg; huge {files} lists hit
                // the kernel's arg limit (E2BIG)
                stderr: if e.kind() == std::io::ErrorKind::ArgumentListTooLong {
                    format!(
                        "Command line too long ({} bytes): {}. If it uses {{files}}, narrow \
                         the change set (e.g. --files) or split the check.",
                        command.len(),
                        e
                    )
                } else {
                    format!("Failed to execute: {}", e)
                },
            },
        }
    }

    fn running_container(
        &self,
        project_dir: &str,
        service: &str,
        working_dir: &Path,
    ) -> Option<String> {
        crate::utils::docker::compose_running(project_dir, service, working_dir)
    }

    fn kill_container(&self, name: &str) {
        crate::utils::docker::kill(name);
    }
}

/// [`CommandExecutor`] asking `inner` for each service's running container
/// once, so one run (a [`CheckRunner`], a simple-mode or a fix run) queries
/// `docker compose ps` per service, not per check. A container started or
/// stopped mid-run is not noticed until the next run.
pub struct CachingExecutor {
    inner: Arc<dyn CommandExecutor>,
    running: Mutex<HashMap<String, Arc<OnceLock<Option<String>>>>>,
}

impl CachingExecutor {
    /// `inner` with a fresh cache, for one run
    pub fn wrap(inner: Arc<dyn CommandExecutor>) -> Arc<dyn CommandExecutor> {
        Arc::new(Self {
            inner,
            running: Mutex::default(),
        })
    }
}

#[async_trait]
impl CommandExecutor for CachingExecutor {
    async fn execute(&self, command: &str, working_dir: &Path, sink: &OutputSink) -> CommandOutput {
        self.inner.execute(command, working_dir, sink).await
    }

    /// Cached per service (`project_dir` / `working_dir` are fixed per run).
    /// Concurrent checks of one service wait for the first answer instead of
    /// querying too; other services query in parallel.
    fn running_container(
        &self,
        project_dir: &str,
        service: &str,
        working_dir: &Path,
    ) -> Option<String> {
        let cell = {
            // A panic while holding the lock leaves the map consistent
            let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(running.entry(service.to_string()).or_default())
        };
        cell.get_or_init(|| {
            self.inner
                .running_container(project_dir, service, working_dir)
        })
        .clone()
    }

    fn kill_container(&self, name: &str) {
        self.inner.kill_container(name);
    }
}

/// Read `child`'s piped stdout/stderr while waiting for it, streaming
/// complete lines to `sink` every [`OUTPUT_FLUSH_INTERVAL`] (a stream at
/// EOF: all of it; rest flushed at the end). A send never blocks the reads
/// or the wait: it is polled beside them, and the last ones are dropped
/// at the grace's end (the result still has their bytes). Returns the exit
/// status and the raw output. Dropped before
/// the end (timeout), the output not sent yet, an unterminated last line
/// included, goes to the sink's capture ([`ReadBuffers`]).
///
/// Ends when `child` (the shell) exited and both pipes reached EOF, or at
/// most [`EXIT_GRACE`] after the exit: something the shell backgrounded may
/// hold the pipes for good (`server &`). Once the shell exited, `group` is
/// disarmed, the sink marked ([`OutputSink::mark_exited`]) and the exit
/// status kept in [`Pipes`]: from then on its background processes are left
/// alone, and pipes still open when this ends or is dropped are drained by
/// a detached task ([`Pipes`]' drop).
///
/// Raw bytes are buffered and decoded only per chunk, so the output of a
/// command whose pipes close at exit is byte-identical to
/// `wait_with_output`. Chunks end on `\n`, so they never split a UTF-8
/// character.
async fn read_streaming(
    child: &mut tokio::process::Child,
    group: &mut ProcessGroupGuard,
    sink: &OutputSink,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut pipes = Pipes {
        out: child.stdout.take(),
        err: child.stderr.take(),
        exit: None,
    };
    let mut bufs = ReadBuffers::new(sink);
    let mut flush = tokio::time::interval(OUTPUT_FLUSH_INTERVAL);
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let wait = child.wait();
    tokio::pin!(wait);
    // Polled only once the shell exited, reset to its end then
    let grace = tokio::time::sleep(EXIT_GRACE);
    tokio::pin!(grace);
    // The live chunk being sent, polled beside the reads and the shell: a
    // receiver that falls behind delays neither (the next flush waits)
    let mut sending: Option<Delivery> = None;

    while pipes.exit.is_none() || pipes.open() {
        bufs.stdout.reserve(READ_CHUNK_BYTES);
        bufs.stderr.reserve(READ_CHUNK_BYTES);
        // `read_buf` and `wait` are cancel safe: a losing branch loses nothing
        tokio::select! {
            n = read_some(&mut pipes.out, &mut bufs.stdout) => {
                if n? == 0 {
                    pipes.out = None;
                }
            }
            n = read_some(&mut pipes.err, &mut bufs.stderr) => {
                if n? == 0 {
                    pipes.err = None;
                }
            }
            status = &mut wait, if pipes.exit.is_none() => {
                pipes.exit = Some(status?);
                group.0 = None;
                sink.mark_exited();
                grace.as_mut().reset(tokio::time::Instant::now() + EXIT_GRACE);
            }
            () = deliver(&mut sending) => sending = None,
            // A stream at EOF sends its unterminated last line too
            _ = flush.tick(), if sink.is_some() && sending.is_none() => {
                let (out, err) = bufs.unsent(pipes.out.is_none(), pipes.err.is_none());
                sending = sink.delivery(out, err);
            }
            () = &mut grace, if pipes.exit.is_some() => break,
        }
    }
    if sink.is_some() {
        let (out, err) = bufs.unsent(true, true);
        let rest = sink.delivery(out, err);
        // The shell exited: a receiver still behind at the grace's end
        // misses these chunks, the result holds their bytes anyway
        let last = deliver_all([sending, rest].into_iter().flatten());
        let _ = tokio::time::timeout_at(grace.deadline(), last).await;
    }

    let (stdout, stderr) = bufs.finish();
    let status = pipes
        .exit
        .expect("the loop ends only after the shell exited");
    Ok((status, stdout, stderr))
}

/// A command's output pipes [`read_streaming`] reads, each `None` once at
/// EOF, and the shell's exit status once it exited. Dropped open after the
/// exit (its grace over, or the run dropped during it), each open pipe is
/// read to EOF and discarded by a detached task instead of closed: a
/// background process holding it would die at its next write (SIGPIPE).
/// Dropped before the exit, they just close (the process group is killed
/// anyway).
struct Pipes {
    out: Option<tokio::process::ChildStdout>,
    err: Option<tokio::process::ChildStderr>,
    exit: Option<std::process::ExitStatus>,
}

impl Pipes {
    /// True while a pipe has not reached EOF
    fn open(&self) -> bool {
        self.out.is_some() || self.err.is_some()
    }
}

impl Drop for Pipes {
    fn drop(&mut self) {
        if self.exit.is_none() || !self.open() {
            return;
        }
        // No runtime (shutting down): nothing to drain with, the pipes close
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if let Some(out) = self.out.take() {
            runtime.spawn(discard(out));
        }
        if let Some(err) = self.err.take() {
            runtime.spawn(discard(err));
        }
    }
}

/// Await the pending live send; pending forever without one, so `select!`
/// skips it
async fn deliver(sending: &mut Option<Delivery>) {
    match sending {
        Some(delivery) => delivery.await,
        None => std::future::pending().await,
    }
}

/// Await `deliveries` in order
async fn deliver_all(deliveries: impl IntoIterator<Item = Delivery>) {
    for delivery in deliveries {
        delivery.await;
    }
}

/// Read `pipe` to EOF (or a read error), discarding the bytes
async fn discard<R: tokio::io::AsyncRead + Unpin + Send + 'static>(mut pipe: R) {
    let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
}

/// Raw output [`read_streaming`] read so far and how much of it went to the
/// sink. Dropped with output unsent (the read was dropped: timeout), that
/// rest goes to the sink's capture, if any ([`OutputSink::capture`]), not live:
/// otherwise a timed-out command would lose its unterminated last line and
/// the lines read since the last flush tick.
struct ReadBuffers<'a> {
    sink: &'a OutputSink,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    out_sent: usize,
    err_sent: usize,
}

impl<'a> ReadBuffers<'a> {
    fn new(sink: &'a OutputSink) -> Self {
        Self {
            sink,
            stdout: Vec::new(),
            stderr: Vec::new(),
            out_sent: 0,
            err_sent: 0,
        }
    }

    /// Decoded unsent (stdout, stderr): complete lines, or all of a stream
    /// whose flag (`out_all`, `err_all`) is set
    fn unsent(&mut self, out_all: bool, err_all: bool) -> (String, String) {
        (
            unsent(&self.stdout, &mut self.out_sent, out_all),
            unsent(&self.stderr, &mut self.err_sent, err_all),
        )
    }

    /// The full raw (stdout, stderr); nothing left for the drop to capture
    fn finish(mut self) -> (Vec<u8>, Vec<u8>) {
        (self.out_sent, self.err_sent) = (0, 0);
        (
            std::mem::take(&mut self.stdout),
            std::mem::take(&mut self.stderr),
        )
    }
}

impl Drop for ReadBuffers<'_> {
    fn drop(&mut self) {
        // Nothing to decode for a sink without a capture (a cancel, no
        // timeout): the drop must not copy a long unsent tail
        if self.sink.captures() {
            let (out, err) = self.unsent(true, true);
            self.sink.capture(&out, err);
        }
    }
}

/// Decode owned bytes, reusing the buffer when valid UTF-8 (lossy copy only
/// otherwise)
fn bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Buffer growth step for [`read_streaming`]
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// Read available bytes of `pipe` into `buf`; 0 on EOF. Pending forever
/// once `pipe` is closed (`None`), so `select!` skips it.
async fn read_some<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    use tokio::io::AsyncReadExt;
    match pipe {
        Some(pipe) => pipe.read_buf(buf).await,
        None => std::future::pending().await,
    }
}

/// Decoded bytes of `buf` after `*sent`, up to the last complete line (or
/// everything when `all`); advances `*sent`
fn unsent(buf: &[u8], sent: &mut usize, all: bool) -> String {
    let rest = &buf[*sent..];
    let len = if all {
        rest.len()
    } else {
        rest.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
    };
    *sent += len;
    String::from_utf8_lossy(&rest[..len]).into_owned()
}

/// SIGKILLs process group `.0` on drop, i.e. when [`RealCommandExecutor`]'s
/// future is dropped before the command's shell exited. Disarmed (`None`)
/// by [`read_streaming`] once it exited: what it backgrounded is left alone.
struct ProcessGroupGuard(Option<u32>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            // Shelling out to kill(1) instead of adding a libc dependency.
            // Blocking but brief; must finish before a quitting process exits.
            let _ = crate::utils::own_process_group(&mut std::process::Command::new("kill"))
                .args(["-9", "--", &format!("-{pgid}")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// `docker kill`s a `docker run` / `docker compose run` container on drop
/// unless disarmed
/// (`name` cleared)
struct ContainerGuard<'a> {
    executor: &'a dyn CommandExecutor,
    name: Option<&'a str>,
}

impl Drop for ContainerGuard<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.name {
            self.executor.kill_container(name);
        }
    }
}

/// Run `command` via `executor`, cleaning up if it does not finish.
///
/// Cleanup when this future is dropped before the command finished (timeout
/// expiry, a cancel, or its task aborted on quit, Ctrl-C, retry-all):
/// dropping the executor future makes [`RealCommandExecutor`] SIGKILL the
/// command's whole process group (unless its shell already exited, see
/// [`read_streaming`]), and a `docker run` / `docker compose run`
/// command ([`BuiltCommand::container`]) gets `docker kill <name>`. LIMITATION: a
/// `docker exec` command keeps running inside the container (only the local
/// client is killed).
pub async fn execute_built(
    executor: &dyn CommandExecutor,
    command: &BuiltCommand,
    working_dir: &Path,
    sink: &OutputSink,
) -> CommandOutput {
    let mut container = ContainerGuard {
        executor,
        name: command.container.as_deref(),
    };
    let output = executor.execute(&command.command, working_dir, sink).await;
    container.name = None; // finished: `--rm` already removed it
    output
}

/// How a command [`run_capped`] ran ended
enum RunEnd {
    /// Exited on its own; `true` on success
    Exited(bool),
    /// Stopped at its timeout: the reason (`timed out after <d>`)
    TimedOut(String),
}

/// A command's output, each stream capped at `max_output_lines`, and how
/// it ended ([`run_capped`])
struct CappedRun {
    stdout: Tail,
    stderr: Tail,
    end: RunEnd,
}

/// The last lines of a stream (`text`, as printed) and how many lines
/// before them were dropped. Kept apart until rendered ([`Self::render`],
/// [`join_streams`]): a command's own line that reads like a marker stays
/// its output.
#[derive(Clone, Debug, Default, PartialEq)]
struct Tail {
    dropped: usize,
    text: String,
}

impl Tail {
    /// `text` kept to its last `max_lines` lines (no copy)
    fn capped(text: String, max_lines: usize) -> Self {
        let mut tail = Self { dropped: 0, text };
        tail.cap(max_lines);
        tail
    }

    /// Append `chunk`, keeping the last `max_lines` lines (rolling tail)
    fn push(&mut self, chunk: &str, max_lines: usize) {
        if !chunk.is_empty() {
            self.text.push_str(chunk);
            self.cap(max_lines);
        }
    }

    fn cap(&mut self, max_lines: usize) {
        if let Some((lines, at)) = excess_lines(&self.text, max_lines) {
            self.text.drain(..at);
            self.dropped += lines;
        }
    }

    /// The text after a marker line counting the dropped lines (none when
    /// 0): what a [`CheckResult`] stores
    fn render(self) -> String {
        match self.dropped {
            0 => self.text,
            n => format!("{}\n{}", truncation_marker(n), self.text),
        }
    }
}

/// (count, byte offset of the first kept one) of the lines of `text` before
/// its last `max_lines`; `None` within the cap
fn excess_lines(text: &str, max_lines: usize) -> Option<(usize, usize)> {
    let over = text.lines().count().checked_sub(max_lines)?;
    if over == 0 {
        return None;
    }
    let at = text
        .match_indices('\n')
        .nth(over - 1)
        .map_or(text.len(), |(i, _)| i + 1);
    Some((over, at))
}

/// The one execution path of checks, fixes ([`execute_command_with_executor`])
/// and pre-commands: `command` run under `timeout` with `sink` derived for
/// it ([`OutputSink::for_command`]). Docker warning lines dropped from
/// stderr when `drop_docker_warnings` (`docker compose` runs it). Exited:
/// its output, each stream capped; timed out: the output streamed until
/// expiry (the capture, already capped, unterminated last line included).
async fn run_capped(
    executor: &dyn CommandExecutor,
    command: &BuiltCommand,
    working_dir: &Path,
    drop_docker_warnings: bool,
    timeout: Option<Duration>,
    max_output_lines: usize,
    sink: &OutputSink,
) -> CappedRun {
    let sink = sink.for_command(drop_docker_warnings, timeout.map(|_| max_output_lines));
    match execute_with_timeout(executor, command, working_dir, timeout, &sink).await {
        Ok(out) => {
            let stderr = if drop_docker_warnings {
                filter_docker_warnings(&out.stderr)
            } else {
                out.stderr
            };
            CappedRun {
                stdout: Tail::capped(out.stdout, max_output_lines),
                stderr: Tail::capped(stderr, max_output_lines),
                end: RunEnd::Exited(out.success),
            }
        }
        Err(reason) => {
            let (stdout, stderr) = sink.captured();
            CappedRun {
                stdout,
                stderr,
                end: RunEnd::TimedOut(reason),
            }
        }
    }
}

/// [`execute_built`] bounded by `timeout` (`None` = unbounded).
///
/// The timeout applies to the command's shell: when it expires after the
/// shell exited ([`OutputSink::shell_exited`], on a flag of this call's
/// own: [`OutputSink::with_own_exit_flag`]), the run's remaining grace
/// drain ([`read_streaming`], at most [`EXIT_GRACE`], live sends included)
/// is awaited and its result returned. Else returns `Err(message)`; expiry drops the
/// [`execute_built`] future, which kills the command (see there). The
/// timeout wraps the executor future rather than living in
/// [`CommandExecutor`] so mocks stay unchanged.
pub async fn execute_with_timeout(
    executor: &dyn CommandExecutor,
    command: &BuiltCommand,
    working_dir: &Path,
    timeout: Option<Duration>,
    sink: &OutputSink,
) -> std::result::Result<CommandOutput, String> {
    let sink = &sink.with_own_exit_flag();
    let run = execute_built(executor, command, working_dir, sink);
    let Some(limit) = timeout else {
        return Ok(run.await);
    };
    tokio::pin!(run);
    match tokio::time::timeout(limit, &mut run).await {
        Ok(output) => Ok(output),
        Err(_) if sink.shell_exited() => Ok(run.await),
        Err(_) => Err(format!(
            "timed out after {}",
            crate::utils::time::format_from_duration(limit)
        )),
    }
}

/// True for a common Docker Compose warning line that is noise
fn is_docker_warning(line: &str) -> bool {
    line.contains("variable is not set. Defaulting to a blank string")
}

/// Filter out Docker Compose warning messages from stderr
pub fn filter_docker_warnings(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| !is_docker_warning(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Truncation marker line is `TRUNCATED_PREFIX` + count + `TRUNCATED_SUFFIX`
const TRUNCATED_PREFIX: &str = "… ";
const TRUNCATED_SUFFIX: &str = " lines truncated";

/// Marker line for `n` dropped lines (`"… N lines truncated"`)
fn truncation_marker(n: usize) -> String {
    format!("{TRUNCATED_PREFIX}{n}{TRUNCATED_SUFFIX}")
}

/// Cap `text` at `max_lines` lines, keeping the *last* `max_lines` (a runaway
/// command's most recent output is usually the relevant part). When lines are
/// dropped, a `"... N lines truncated"` marker is prepended. Returns `text`
/// unchanged (no copy) when it's already within the cap.
pub fn truncate_output(text: String, max_lines: usize) -> String {
    Tail::capped(text, max_lines).render()
}

/// True for a [`truncate_output`] / [`append_output`] marker line (`"… N
/// lines truncated"`): it stands for dropped lines, it is not output
pub fn is_truncation_marker(line: &str) -> bool {
    truncated_marker_count(line).is_some()
}

/// `text` with `line` appended as its last line
fn with_last_line(mut text: String, line: &str) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
    text
}

/// One text of a pre-command's streams: `stdout` lines, then `stderr`
/// lines, kept to the last `max_lines` after one marker line counting every
/// dropped line (the streams' own included), then `last` (a timeout reason)
/// as the last line. Capped as lines, never re-split, so a trailing blank
/// line is kept and counted.
fn join_streams(stdout: &Tail, stderr: &Tail, max_lines: usize, last: Option<&str>) -> String {
    let lines: Vec<&str> = stdout.text.lines().chain(stderr.text.lines()).collect();
    let cut = lines.len().saturating_sub(max_lines);
    let dropped = stdout.dropped + stderr.dropped + cut;
    let marker = (dropped > 0).then(|| truncation_marker(dropped));
    marker
        .as_deref()
        .into_iter()
        .chain(lines[cut..].iter().copied())
        .chain(last)
        .collect::<Vec<_>>()
        .join("\n")
}

/// (dropped line count, rest) of `text` whose first line may be a
/// [`truncate_output`] / [`append_output`] marker
fn split_truncation_marker(text: &str) -> (usize, &str) {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    match truncated_marker_count(first) {
        Some(n) => (n, rest),
        None => (0, text),
    }
}

/// Line count of a [`truncate_output`] marker line (`"… N lines truncated"`)
fn truncated_marker_count(line: &str) -> Option<usize> {
    line.strip_prefix(TRUNCATED_PREFIX)?
        .strip_suffix(TRUNCATED_SUFFIX)?
        .parse()
        .ok()
}

/// Append streamed `chunk` to `buf`, keeping only the last `max_lines` lines
/// (rolling tail, like [`truncate_output`]). The `"… N lines truncated"`
/// marker is kept as the first line, its count accumulating across calls.
pub fn append_output(buf: &mut String, chunk: &str, max_lines: usize) {
    if chunk.is_empty() {
        return;
    }
    buf.push_str(chunk);
    let (dropped, body) = split_truncation_marker(buf);
    if let Some((lines, at)) = excess_lines(body, max_lines) {
        let tail = Tail {
            dropped: dropped + lines,
            text: body[at..].to_string(),
        };
        *buf = tail.render();
    }
}

/// Build a docker exec command with environment variables: `docker exec
/// [-e 'K=V' ...] <container> <shell> -c '<cmd>'` (see [`env_assignments`]).
pub fn build_docker_exec_command(
    container_name: &str,
    env: &HashMap<String, String>,
    command: &str,
    shell: &str,
) -> String {
    let env_flags: String = env_assignments(env).map(|a| format!("-e {a} ")).collect();

    // Single format path: env_flags is either empty or ends with a trailing space.
    format!(
        "docker exec {}{} {} -c {}",
        env_flags,
        container_name,
        shell,
        single_quote(command)
    )
}

/// `'KEY=VALUE'` for each env entry: the whole assignment single-quoted, so
/// any key reaches the command (`A.B`, `1A`, `-A`; the shell running it
/// may still drop non-identifier names) and no key or value is shell
/// syntax. Keys that can never be env entries (empty, `=`, NUL) are
/// rejected at load (`config::deserialize_env`).
fn env_assignments(env: &HashMap<String, String>) -> impl Iterator<Item = String> + '_ {
    env.iter().map(|(k, v)| single_quote(&format!("{k}={v}")))
}

/// Always single-quote `s` for POSIX shells (`'` escaped as `'\''`).
fn single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Unique `docker run` / `docker compose run` `--name` for this process:
/// `ci-tui-<token>-<n>` ([`process_token`], then a per-process counter)
fn unique_container_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("ci-tui-{}-{n}", process_token())
}

/// Random 16-hex-digit token of this process, drawn once. Not the PID:
/// PIDs repeat across PID namespaces (ci-tui is PID 1 in its image), so
/// concurrent instances would reuse names and fail on docker's name
/// conflict. `RandomState` keys are seeded from OS randomness, so std
/// suffices (no `rand` dependency).
fn process_token() -> &'static str {
    use std::hash::BuildHasher;
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let hash = std::collections::hash_map::RandomState::new().hash_one(());
        format!("{hash:016x}")
    })
}

/// `docker run` of `image.image` (plain-image mode): `docker run --rm --name
/// <name> [-v mount] [--user <user>] [-e 'K=V' ...] -w <work_dir> --
/// <image> <shell> -c '<cmd>'`. Mount (expanded), work_dir and image are
/// quoted: one argument each, never evaluated by the shell running the line
/// (#313); `--` ends docker's options, so an image like `--help` is an
/// image reference, not an option (docker would exit 0 running nothing).
/// `name` lets cancel/timeout `docker kill` the container.
pub fn build_docker_run_command(
    image: &ImageConfig,
    shell: &str,
    env: &HashMap<String, String>,
    command: &str,
    name: &str,
) -> String {
    let mut parts = vec![format!("docker run --rm --name {name}")];
    parts.extend(image.expanded_mount().map(|m| format!("-v {}", quote(&m))));
    parts.extend(image.run_user().map(|u| format!("--user {}", quote(&u))));
    parts.extend(env_assignments(env).map(|a| format!("-e {a}")));
    parts.push(format!("-w {}", quote(image.working_dir())));
    parts.push(format!("-- {}", quote(&image.image)));
    parts.push(format!("{shell} -c {}", single_quote(command)));
    parts.join(" ")
}

/// `docker compose run` of `service` (compose mode, no running container):
/// `docker compose --project-directory <project_dir> run --rm -T --name <name>
/// [-e 'K=V' ...] <service> <shell> -c '<cmd>'`. Compose supplies the
/// service's image, volumes and working_dir; `name` lets cancel/timeout
/// `docker kill` the container.
pub fn build_compose_run_command(
    compose: &ComposeConfig,
    service: &str,
    shell: &str,
    env: &HashMap<String, String>,
    command: &str,
    name: &str,
) -> String {
    let dir = quote(&compose.project_dir);
    let mut parts = vec![format!(
        "docker compose --project-directory {dir} run --rm -T --name {name}"
    )];
    parts.extend(env_assignments(env).map(|a| format!("-e {a}")));
    parts.push(quote(service));
    parts.push(format!("{shell} -c {}", single_quote(command)));
    parts.join(" ")
}

pub use crate::config::ExecTarget;

/// Shell command built for an [`ExecTarget`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCommand {
    /// Full shell command line
    pub command: String,
    /// `--name` of the container a `docker run` / `docker compose run`
    /// command starts (killed on cancel/timeout/drop); `None` for `docker
    /// exec` and host commands
    pub container: Option<String>,
}

impl BuiltCommand {
    /// Command with no container to clean up (host, local or `docker exec`)
    pub fn plain(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            container: None,
        }
    }
}

impl ExecTarget {
    /// Global env: `docker.env` or `local.env`.
    pub fn env(&self) -> &HashMap<String, String> {
        match self {
            Self::Docker(docker) => &docker.env,
            Self::Local(local) => &local.env,
        }
    }

    /// Full shell command for `command`. `service` overrides
    /// `docker.service` (compose mode only, see [`resolve_service`]); `root`
    /// is where commands run. Queries container state ONLY in compose mode.
    pub fn build_command(
        &self,
        service: Option<&str>,
        env: &HashMap<String, String>,
        command: &str,
        root: &Path,
        executor: &dyn CommandExecutor,
    ) -> BuiltCommand {
        match self {
            Self::Local(local) => BuiltCommand::plain(build_local_command(local, env, command)),
            Self::Docker(docker) => match resolve_service(docker, service, root, executor) {
                DockerPlacement::Exec(id) => {
                    BuiltCommand::plain(build_docker_exec_command(&id, env, command, &docker.shell))
                }
                DockerPlacement::ComposeRun(compose, service) => named_container(|name| {
                    build_compose_run_command(compose, service, &docker.shell, env, command, name)
                }),
                DockerPlacement::Image(image) => named_container(|name| {
                    build_docker_run_command(image, &docker.shell, env, command, name)
                }),
            },
        }
    }

    /// Whether a command for `service` runs as `docker exec` in a running
    /// compose container, which a timeout cannot stop (see
    /// [`execute_built`]). Asks `executor` like [`Self::build_command`], so
    /// a [`CachingExecutor`] gives the answer that command was built with.
    pub fn runs_in_exec(
        &self,
        service: Option<&str>,
        root: &Path,
        executor: &dyn CommandExecutor,
    ) -> bool {
        match self {
            Self::Local(_) => false,
            Self::Docker(docker) => matches!(
                resolve_service(docker, service, root, executor),
                DockerPlacement::Exec(_)
            ),
        }
    }

    /// Compose mode: the only one whose `docker compose` prints Docker
    /// warning lines ([`is_docker_warning`]) on the command's stderr, so the
    /// only one that drops them
    fn filters_docker_warnings(&self) -> bool {
        matches!(self, Self::Docker(docker) if matches!(docker.mode, DockerMode::Compose(_)))
    }
}

/// Where a docker-mode command runs, see [`resolve_service`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerPlacement<'a> {
    /// `docker exec` into this running container (id from `docker compose ps`)
    Exec(String),
    /// `docker compose run` of this service (in that compose project):
    /// none of its containers runs
    ComposeRun(&'a ComposeConfig, &'a str),
    /// `docker run` of this image (plain-image mode, `docker.image`)
    Image(&'a ImageConfig),
}

/// Where a command for `service` (default `docker.service`, applied only
/// here and in preflight's per-service dedup) runs: the single resolution
/// path for checks, pre-commands, fixes and preflight. Plain-image mode never
/// asks compose; compose mode asks `executor` for the service's running
/// container ([`CommandExecutor::running_container`], run in `root`).
pub fn resolve_service<'a>(
    docker: &'a DockerConfig,
    service: Option<&'a str>,
    root: &Path,
    executor: &dyn CommandExecutor,
) -> DockerPlacement<'a> {
    match &docker.mode {
        DockerMode::Image(image) => DockerPlacement::Image(image),
        DockerMode::Compose(compose) => {
            let service = compose.service_for(service);
            match executor.running_container(&compose.project_dir, service, root) {
                Some(id) => DockerPlacement::Exec(id),
                None => DockerPlacement::ComposeRun(compose, service),
            }
        }
    }
}

/// Command `build` makes for a fresh unique container name, with that name
/// as [`BuiltCommand::container`] (killed on cancel/timeout/drop)
fn named_container(build: impl FnOnce(&str) -> String) -> BuiltCommand {
    let name = unique_container_name();
    BuiltCommand {
        command: build(&name),
        container: Some(name),
    }
}

/// Env for a command: target (global) env, then `extra` on top (extra wins).
fn merged_env(target: &ExecTarget, extra: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = target.env().clone();
    env.extend(extra.clone());
    env
}

/// Status of a CI check during execution
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    /// Check has not started yet
    Pending,
    /// Check is spawned in a parallel group, waiting for a `max_parallel` slot
    /// (cancellable, unlike `Pending`)
    Queued,
    /// Check is currently executing
    Running,
    /// Check completed successfully (exit code 0)
    Passed,
    /// Check failed (non-zero exit code)
    Failed,
    /// Check was skipped (no matching files)
    Skipped,
    /// Check is available but requires manual trigger (press 't')
    OnDemand,
    /// Check exceeded its `timeout` and was killed
    TimedOut,
    /// Check was cancelled by the user (press 's') and killed; not a failure
    Cancelled,
}

impl CheckStatus {
    /// True for outcomes that count as a failure (exit code, summaries,
    /// failed filter, retry/fix eligibility).
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut)
    }

    /// True once the check ran to an outcome: passed, cancelled or a failure
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Passed | Self::Cancelled) || self.is_failure()
    }
}

/// Result of executing a CI check, including output and timing information
#[derive(Debug, Clone)]
pub struct CheckResult {
    /// Unique identifier for this check
    pub check_id: String,
    /// Current status of the check
    pub status: CheckStatus,
    /// Standard output from the check command
    pub output: String,
    /// Standard error from the check command (filtered for Docker noise)
    pub error_output: String,
    /// Execution time in milliseconds
    pub duration_ms: u64,
    /// When the check started executing
    pub started_at: Option<DateTime<Local>>,
    /// When the check finished executing
    pub finished_at: Option<DateTime<Local>>,
    /// Monotonic execution start, set by the TUI on
    /// [`RunnerEvent::CheckStarted`] (live timer, see [`Self::live_since`])
    pub running_since: Option<std::time::Instant>,
    /// Not executed: passed on an earlier run with identical inputs
    /// (`status` is `Passed`), see [`crate::cache`]
    pub cached: bool,
    /// Failed without its command reporting a result (group pre-command
    /// failed, verification never reported, task panicked): always a real
    /// failure, even with `allow_failure` (see [`crate::checks::Severity`])
    pub not_run: bool,
}

impl CheckResult {
    /// Create a pending check result (not yet started)
    pub fn pending(check_id: &str) -> Self {
        Self {
            check_id: check_id.to_string(),
            status: CheckStatus::Pending,
            output: String::new(),
            error_output: String::new(),
            duration_ms: 0,
            started_at: None,
            finished_at: None,
            running_since: None,
            cached: false,
            not_run: false,
        }
    }

    /// Create a skipped check result (no matching files)
    pub fn skipped(check_id: &str) -> Self {
        Self {
            status: CheckStatus::Skipped,
            output: "No changes detected".to_string(),
            ..Self::pending(check_id)
        }
    }

    /// Create a cancelled check result (killed by the user). Untimed: the
    /// TUI times it from the live start, so queue / setup waits don't count
    pub fn cancelled(check_id: &str) -> Self {
        Self {
            status: CheckStatus::Cancelled,
            output: "cancelled by user".to_string(),
            finished_at: Some(Local::now()),
            ..Self::pending(check_id)
        }
    }

    /// Create a failed result for a check that did not run (a failed
    /// pre-command blocked it, no result was reported), `reason` as its
    /// output; sets the `not_run` field
    pub fn blocked(check_id: &str, reason: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Failed,
            output: reason.into(),
            not_run: true,
            ..Self::pending(check_id)
        }
    }

    /// Monotonic start while running, else `None`
    pub fn live_since(&self) -> Option<std::time::Instant> {
        self.running_since
            .filter(|_| self.status == CheckStatus::Running)
    }

    /// Create a cached result: passed on an earlier run with identical
    /// inputs, so not executed (see [`crate::cache`])
    pub fn cached(check_id: &str) -> Self {
        Self {
            status: CheckStatus::Passed,
            output: "Cached: inputs unchanged since the last passing run (press 'r' to re-run)"
                .to_string(),
            cached: true,
            ..Self::pending(check_id)
        }
    }

    /// Create an on-demand check result (requires manual trigger)
    pub fn on_demand(check_id: &str) -> Self {
        Self {
            status: CheckStatus::OnDemand,
            output: "Press 't' to run this test".to_string(),
            ..Self::pending(check_id)
        }
    }
}

/// A failed pre-command that stopped its group (`on_failure: abort` /
/// `skip_group`); also home of every not-run reason text
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFailure {
    pub group: String,
    pub pre_command: String,
    /// `on_failure: abort`: the run stops too
    pub aborts: bool,
}

impl SetupFailure {
    /// Why a single run's check did not run: its group's pre-commands were
    /// cancelled before they finished
    pub fn cancelled_reason(group: &str) -> String {
        format!("Not run: pre-commands of group `{group}` were cancelled")
    }

    /// Why the rest of the failed group did not run
    pub fn group_reason(&self) -> String {
        let (name, group) = (&self.pre_command, &self.group);
        format!("Not run: pre-command `{name}` of group `{group}` failed")
    }

    /// Why later groups did not run (`on_failure: abort`)
    pub fn abort_reason(&self) -> String {
        let (name, group) = (&self.pre_command, &self.group);
        format!("Not run: run aborted by failed pre-command `{name}` of group `{group}`")
    }

    /// Why later groups did not run: `check` of `stop_on_failure` `group`
    /// failed
    pub fn stopped_reason(group: &str, check: &str) -> String {
        format!(
            "Not run: run stopped by failed check `{check}` of group `{group}` (stop_on_failure)"
        )
    }
}

/// Why a full run stopped before its later groups (their checks fail as
/// not run with [`Self::reason`]). Single runs never stop a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStop {
    /// A pre-command failed with `on_failure: abort`
    Aborted(SetupFailure),
    /// A check of a `stop_on_failure` group ran and failed
    CheckFailed { group: String, check: String },
}

impl RunStop {
    /// The stop `result` of `check` causes: its group has `stop_on_failure`
    /// and the check ran and failed as a [`Severity::Error`] (an allowed
    /// failure, a cancel or a check kept from running does not stop)
    pub fn after(config: &CiConfig, check: &CheckToRun, result: &CheckResult) -> Option<Self> {
        let group = config.get_group(check.group());
        let failed = !result.not_run && check.severity(result) == Severity::Error;
        (failed && group.is_some_and(|g| g.stop_on_failure)).then(|| Self::CheckFailed {
            group: check.group().to_string(),
            check: check.id().to_string(),
        })
    }

    /// Why later groups did not run
    pub fn reason(&self) -> String {
        match self {
            Self::Aborted(failure) => failure.abort_reason(),
            Self::CheckFailed { group, check } => SetupFailure::stopped_reason(group, check),
        }
    }
}

/// Per-check cancel switches for running commands, keyed by check id.
///
/// Cloning shares the registry. A run gets its [`CancelSwitch`] from
/// [`CancelRegistry::register`]; [`CancelRegistry::cancel`] then drops that
/// run's future, whose drop guards kill the process group / container (see
/// [`execute_built`]).
#[derive(Clone, Default)]
pub struct CancelRegistry {
    inner: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
}

impl CancelRegistry {
    /// Cancel the registered run of `check_id`. False if none is running
    /// (it already finished, or its task was dropped).
    pub fn cancel(&self, check_id: &str) -> bool {
        let tx = self.lock().remove(check_id);
        tx.is_some_and(|tx| tx.send(()).is_ok())
    }

    /// Register an execution of `check_id`, replacing any previous one
    /// (which then runs on, no longer cancellable). Finished runs' entries
    /// are pruned here.
    ///
    /// Register before anything can show the execution as cancellable: a
    /// cancel reaches it only from here on. The TUI marks a check `Running`
    /// synchronously, so it registers synchronously, before spawning; the
    /// runner sends `CheckQueued` / `CheckStarted` from inside the run, so
    /// it may register in its task.
    pub fn register(&self, check_id: &str) -> CancelSwitch {
        let (tx, cancelled) = oneshot::channel();
        let mut map = self.lock();
        map.retain(|_, tx| !tx.is_closed());
        map.insert(check_id.to_string(), tx);
        CancelSwitch {
            check_id: check_id.to_string(),
            cancelled,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, oneshot::Sender<()>>> {
        // A panic while holding the lock leaves the map consistent
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One execution's cancel switch, from [`CancelRegistry::register`]. Each
/// has its own channel, so a cancel never reaches a later execution.
#[must_use = "a discarded switch leaves the running execution uncancellable"]
pub struct CancelSwitch {
    check_id: String,
    cancelled: oneshot::Receiver<()>,
}

impl CancelSwitch {
    /// Run `run` unless cancelled.
    ///
    /// If cancelled, `run` is dropped (which kills its command, see
    /// [`execute_built`]) and a [`CheckResult::cancelled`] is returned
    /// instead; a cancel received before the first poll means `run` is never
    /// polled, so its command never starts. `T` is `CheckResult` or
    /// `Option<CheckResult>`.
    pub async fn run<T: From<CheckResult>>(self, run: impl Future<Output = T>) -> T {
        // Cancel first: a received cancel must keep `run` from being polled
        tokio::select! {
            biased;
            // Err = replaced by a newer run of the same id: keep running
            Ok(()) = self.cancelled => CheckResult::cancelled(&self.check_id).into(),
            output = run => output,
        }
    }
}

/// Events emitted by the check runner during execution
#[derive(Debug, Clone)]
pub enum RunnerEvent {
    /// A parallel-group check is waiting for a `max_parallel` slot
    /// (cancellable; [`Self::CheckStarted`] follows once it gets one)
    CheckQueued { check_id: String },
    /// A check has started executing
    CheckStarted { check_id: String },
    /// Live output chunk of a running check (batched, see
    /// [`OUTPUT_FLUSH_INTERVAL`]); Docker warnings already dropped from
    /// `stderr`. The final [`Self::CheckFinished`] result supersedes it.
    CheckOutput {
        check_id: String,
        stdout: String,
        stderr: String,
    },
    /// A check has finished executing
    CheckFinished { result: CheckResult },
    /// A group of checks has started
    GroupStarted { group: String },
    /// A group of checks has finished
    GroupFinished { group: String },
    /// A pre-command has started
    PreCommandStarted { group: String, name: String },
    /// A pre-command has finished
    PreCommandFinished {
        group: String,
        name: String,
        outcome: PreCommandOutcome,
        output: String,
        duration_ms: u64,
    },
    /// A pre-command did not run: an earlier one failed with `on_failure:
    /// abort` / `skip_group`, or a check stopped the run; `reason` says
    /// which (see [`SetupFailure`])
    PreCommandSkipped {
        group: String,
        name: String,
        reason: String,
    },
    /// Check `check_id` of `stop_on_failure` group `group` failed (sent
    /// after its `GroupFinished`): later groups are reported not run next
    /// ([`RunStop::CheckFailed`])
    RunStopped { group: String, check_id: String },
    /// All checks have completed
    AllFinished,
}

/// How a finished pre-command went, its `on_failure` applied
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreCommandOutcome {
    Passed,
    /// Failed with `on_failure: continue`: the group goes on as if it passed
    Ignored,
    /// Failed and stopped its group; `aborts` (`on_failure: abort`) the run too
    Failed {
        aborts: bool,
    },
}

impl PreCommandOutcome {
    /// Outcome of a pre-command that exited with `success` under `on_failure`
    pub fn of(success: bool, on_failure: OnFailure) -> Self {
        match (success, on_failure) {
            (true, _) => Self::Passed,
            (false, OnFailure::Continue) => Self::Ignored,
            (false, on_failure) => Self::Failed {
                aborts: on_failure == OnFailure::Abort,
            },
        }
    }
}

/// Executes CI checks in Docker containers
///
/// Manages check execution with support for:
/// - Sequential execution within groups
/// - Parallel execution across groups (when configured)
/// - Event streaming for UI updates
pub struct CheckRunner {
    /// Config; `config.runner` is the single source of truth for the target
    config: Arc<CiConfig>,
    project_root: Arc<Path>,
    executor: Arc<dyn CommandExecutor>,
    cancels: CancelRegistry,
}

impl CheckRunner {
    /// Create a new check runner with the given configuration
    pub fn new(config: impl Into<Arc<CiConfig>>, project_root: &Path) -> Self {
        Self::with_executor(config, project_root, Arc::new(RealCommandExecutor))
    }

    /// Create a new check runner with a custom executor (for testing).
    /// A runner serves one run: each service's container is resolved once
    /// ([`CachingExecutor`]).
    pub fn with_executor(
        config: impl Into<Arc<CiConfig>>,
        project_root: &Path,
        executor: Arc<dyn CommandExecutor>,
    ) -> Self {
        Self {
            config: config.into(),
            project_root: Arc::from(project_root),
            executor: CachingExecutor::wrap(executor),
            cancels: CancelRegistry::default(),
        }
    }

    /// Register running checks in `cancels` so they can be cancelled
    pub fn with_cancels(mut self, cancels: CancelRegistry) -> Self {
        self.cancels = cancels;
        self
    }

    /// Where commands execute (`config.runner`)
    fn target(&self) -> &ExecTarget {
        &self.config.runner
    }

    /// Config of the run
    pub(crate) fn config(&self) -> &CiConfig {
        &self.config
    }

    /// Where commands run from
    pub(crate) fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The run's executor (container lookups cached per service)
    pub(crate) fn executor(&self) -> &Arc<dyn CommandExecutor> {
        &self.executor
    }

    /// Run all checks, grouped by execution group, sending events via the channel
    ///
    /// Note: Channel send errors are silently ignored because they indicate the
    /// receiver (UI) has been dropped, which is expected during shutdown.
    pub async fn run_checks(
        &self,
        checks: Vec<CheckToRun>,
        event_tx: mpsc::Sender<RunnerEvent>,
    ) -> Result<()> {
        use crate::checks::group_checks;
        let grouped = group_checks(&checks);
        run_check_groups(self, grouped, &event_tx).await
    }

    /// Run `group`'s pre-commands, sending their events to `event_tx`; the
    /// failure when one stops the group (`continue` failures do not). For a
    /// single check run whose group setup never ran.
    pub async fn run_group_setup(
        &self,
        group: &str,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> std::result::Result<(), SetupFailure> {
        let pre_commands = self.config.pre_commands(group);
        run_all_pre_commands(self, group, pre_commands, event_tx).await
    }

    /// Execute a single group: run pre-commands, then checks (parallel or
    /// sequential; all of them run to completion). A pre-command failure
    /// that stops the group reports its checks as not run. Returns the stop
    /// of the run: an aborting pre-command, or a failed check of a
    /// `stop_on_failure` group (see [`RunStop::after`]).
    async fn execute_group(
        &self,
        group_name: &str,
        group_checks: Vec<&CheckToRun>,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> Result<Option<RunStop>> {
        let group_config = self.config.get_group(group_name);
        let pre_commands = self.group_pre_commands(group_name, &group_checks);
        if let Err(failure) = run_all_pre_commands(self, group_name, pre_commands, event_tx).await {
            let reason = failure.group_reason();
            report_not_run(&group_checks, &reason, event_tx).await;
            return Ok(failure.aborts.then_some(RunStop::Aborted(failure)));
        }

        let parallel = group_config.map(|g| g.parallel).unwrap_or(false);
        if parallel {
            let limit = self.config.group_parallel_limit(group_config);
            self.run_parallel(group_checks, limit, event_tx).await
        } else {
            self.run_sequential(group_checks, event_tx).await
        }
    }

    /// `group`'s pre-commands a run of `checks` runs: none when all are
    /// on-demand (nothing runs automatically)
    fn group_pre_commands(&self, group: &str, checks: &[&CheckToRun]) -> &[PreCommand] {
        match checks.iter().all(|c| c.is_on_demand()) {
            true => &[],
            false => self.config.pre_commands(group),
        }
    }

    /// Run `checks` one after another; the stop of the first that stops the
    /// run ([`RunStop::after`])
    async fn run_sequential(
        &self,
        checks: Vec<&CheckToRun>,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> Result<Option<RunStop>> {
        let runnable: Vec<_> = checks.into_iter().filter(|c| !c.is_on_demand()).collect();
        let mut stop = None;
        for check in runnable {
            let result = self.run_single_check(check, event_tx).await;
            stop = stop.or_else(|| RunStop::after(&self.config, check, &result));
            let _ = event_tx.send(RunnerEvent::CheckFinished { result }).await;
        }
        Ok(stop)
    }

    /// Run `checks` concurrently, at most `limit` at a time; the stop of the
    /// first in input order that stops the run ([`RunStop::after`]), not
    /// the first to finish, so every mode names the same check
    async fn run_parallel(
        &self,
        checks: Vec<&CheckToRun>,
        limit: usize,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> Result<Option<RunStop>> {
        let runnable: Vec<_> = checks.into_iter().filter(|c| !c.is_on_demand()).collect();
        // JoinSet, not detached spawns: aborting the runner (quit, retry-all)
        // drops the set, which aborts the checks and kills their commands.
        // All tasks spawn up front (`CheckQueued`); a permit gates each
        // before `CheckStarted`, see `run_check_with_target`.
        let permits = Arc::new(tokio::sync::Semaphore::new(limit));
        let mut set = tokio::task::JoinSet::new();
        for (i, check) in runnable.into_iter().enumerate() {
            set.spawn(self.check_task(check, i, Arc::clone(&permits), event_tx));
        }
        let mut stops = Vec::new();
        while let Some(joined) = set.join_next().await {
            stops.extend(joined.ok().flatten());
        }
        let first = stops.into_iter().min_by_key(|(i, _)| *i);
        Ok(first.map(|(_, stop)| stop))
    }

    /// Owned future running `check` (once it holds a `permits` slot) and
    /// reporting its result; its stop of the run ([`RunStop::after`]) with
    /// its `index` in the group
    fn check_task(
        &self,
        check: &CheckToRun,
        index: usize,
        permits: Arc<tokio::sync::Semaphore>,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> impl Future<Output = Option<(usize, RunStop)>> + Send + 'static {
        let check = check.clone();
        let event_tx = event_tx.clone();
        let project_root = self.project_root.clone();
        let config = Arc::clone(&self.config);
        let executor = self.executor.clone();
        let cancels = self.cancels.clone();

        async move {
            let result = run_check_with_target(
                &check,
                &project_root,
                &config.runner,
                &event_tx,
                executor.as_ref(),
                &cancels,
                config.max_output_lines,
                Some(&permits),
            )
            .await;
            let stop = RunStop::after(&config, &check, &result);
            let _ = event_tx.send(RunnerEvent::CheckFinished { result }).await;
            stop.map(|stop| (index, stop))
        }
    }

    async fn run_single_check(
        &self,
        check: &CheckToRun,
        event_tx: &mpsc::Sender<RunnerEvent>,
    ) -> CheckResult {
        run_check_with_target(
            check,
            &self.project_root,
            self.target(),
            event_tx,
            self.executor.as_ref(),
            &self.cancels,
            self.config.max_output_lines,
            None,
        )
        .await
    }

    /// Run a pre-command for a group (e.g., DB initialization)
    /// Returns (success, output, duration_ms); output is stdout then
    /// stderr, capped at `max_output_lines` (timed out: what it printed
    /// until expiry, the reason as the last line)
    async fn run_pre_command(&self, pre_cmd: &PreCommand) -> (bool, String, u64) {
        let start = std::time::Instant::now();

        let (cmd, drop_docker_warnings) = match self.target() {
            // Docker mode only: `runner: local` already runs every command on
            // the host, so there `host` changes nothing. On the host no
            // `docker compose` of ours adds warning lines: its stderr is kept
            // as printed, like `runner: local`'s.
            ExecTarget::Docker(_) if pre_cmd.host => {
                let env = merged_env(self.target(), &pre_cmd.env);
                let cmd = BuiltCommand::plain(build_host_command(&env, &pre_cmd.command));
                (cmd, false)
            }
            target => (
                self.build_pre_command_cmd(pre_cmd),
                target.filters_docker_warnings(),
            ),
        };

        let max_lines = self.config.max_output_lines;
        let run = run_capped(
            self.executor.as_ref(),
            &cmd,
            &self.project_root,
            drop_docker_warnings,
            pre_cmd.timeout,
            max_lines,
            &OutputSink::none(),
        )
        .await;
        let duration_ms = start.elapsed().as_millis() as u64;

        // Timeout → failure, same as a non-zero exit (per `on_failure`); the
        // reason after the cap
        let (success, reason) = match &run.end {
            RunEnd::Exited(success) => (*success, None),
            RunEnd::TimedOut(reason) => (false, Some(reason.as_str())),
        };
        let output = join_streams(&run.stdout, &run.stderr, max_lines, reason);
        (success, output, duration_ms)
    }

    /// Shell command for a pre-command run by the target (docker mode: one
    /// without `host`; local mode: every one), in its `service` (compose
    /// mode; rejected at load in local / plain-image mode).
    fn build_pre_command_cmd(&self, pre_cmd: &PreCommand) -> BuiltCommand {
        let env = merged_env(self.target(), &pre_cmd.env);
        self.target().build_command(
            pre_cmd.service.as_deref(),
            &env,
            &pre_cmd.command,
            &self.project_root,
            self.executor.as_ref(),
        )
    }
}

/// Run check groups sequentially, sending events via the channel; once the
/// run stops (aborting pre-command, failed check of a `stop_on_failure`
/// group: [`RunStop`]; the latter sends [`RunnerEvent::RunStopped`] after
/// its `GroupFinished`), later groups are reported as not run. Each group
/// after the first starts only once the receiver took every event sent so
/// far ([`events_taken`])
async fn run_check_groups<'a>(
    runner: &CheckRunner,
    grouped: Vec<(&'a str, Vec<&'a CheckToRun>)>,
    event_tx: &mpsc::Sender<RunnerEvent>,
) -> Result<()> {
    let mut groups = grouped.into_iter().enumerate();
    for (i, (group_name, group_checks)) in groups.by_ref() {
        if i > 0 {
            events_taken(event_tx).await;
        }
        let _ = event_tx
            .send(RunnerEvent::GroupStarted {
                group: group_name.to_string(),
            })
            .await;

        let stop = runner
            .execute_group(group_name, group_checks, event_tx)
            .await?;

        let _ = event_tx
            .send(RunnerEvent::GroupFinished {
                group: group_name.to_string(),
            })
            .await;

        let Some(stop) = stop else {
            continue;
        };
        if let RunStop::CheckFailed { group, check } = &stop {
            let event = RunnerEvent::RunStopped {
                group: group.clone(),
                check_id: check.clone(),
            };
            let _ = event_tx.send(event).await;
        }
        report_stopped(runner, &stop, groups.map(|(_, group)| group), event_tx).await;
        break;
    }
    let _ = event_tx.send(RunnerEvent::AllFinished).await;
    Ok(())
}

/// Wait until the receiver took every event queued on `event_tx` (all its
/// slots free; at once when the receiver is gone). A group boundary: the
/// buffered channel would otherwise let the run go ahead into the next
/// group (its pre-commands, checks) before the previous group's events
/// were handled. `--fix` verification handles each event (prints it) in
/// the task that runs the runner, so "taken" means printed, or the print
/// failed and the run is dropped before it gets here again. The TUI's
/// main loop keeps taking events (also while a viewer is open): a
/// negligible wait. A caller must take the events while the run goes on,
/// not only after it.
async fn events_taken(event_tx: &mpsc::Sender<RunnerEvent>) {
    drop(event_tx.reserve_many(event_tx.max_capacity()).await);
}

/// Report the `groups` the run's `stop` kept from running: the
/// pre-commands they would have run skipped, checks not run (both with
/// [`RunStop::reason`])
async fn report_stopped<'a>(
    runner: &CheckRunner,
    stop: &RunStop,
    groups: impl Iterator<Item = (&'a str, Vec<&'a CheckToRun>)>,
    event_tx: &mpsc::Sender<RunnerEvent>,
) {
    let reason = stop.reason();
    for (group, checks) in groups {
        let pre_commands = runner.group_pre_commands(group, &checks);
        report_skipped(group, pre_commands, &reason, event_tx).await;
        report_not_run(&checks, &reason, event_tx).await;
    }
}

/// Report `checks` (not on-demand ones: those stay on-demand) as not run
/// for `reason`
async fn report_not_run(
    checks: &[&CheckToRun],
    reason: &str,
    event_tx: &mpsc::Sender<RunnerEvent>,
) {
    for check in checks.iter().filter(|c| !c.is_on_demand()) {
        let result = CheckResult::blocked(check.id(), reason);
        let _ = event_tx.send(RunnerEvent::CheckFinished { result }).await;
    }
}

/// Report `group`'s `pre_commands` as skipped for `reason`
async fn report_skipped(
    group: &str,
    pre_commands: &[PreCommand],
    reason: &str,
    event_tx: &mpsc::Sender<RunnerEvent>,
) {
    for pre_cmd in pre_commands {
        let event = RunnerEvent::PreCommandSkipped {
            group: group.to_string(),
            name: pre_cmd.name.clone(),
            reason: reason.to_string(),
        };
        let _ = event_tx.send(event).await;
    }
}

/// Run pre-commands for a group in order. A failure with `on_failure:
/// continue` is ignored; any other stops: the remaining ones are reported
/// skipped and the failure returned.
async fn run_all_pre_commands(
    runner: &CheckRunner,
    group_name: &str,
    pre_commands: &[PreCommand],
    event_tx: &mpsc::Sender<RunnerEvent>,
) -> std::result::Result<(), SetupFailure> {
    for (i, pre_cmd) in pre_commands.iter().enumerate() {
        let _ = event_tx
            .send(RunnerEvent::PreCommandStarted {
                group: group_name.to_string(),
                name: pre_cmd.name.clone(),
            })
            .await;

        let (success, output, duration_ms) = runner.run_pre_command(pre_cmd).await;
        let outcome = PreCommandOutcome::of(success, pre_cmd.on_failure);

        let _ = event_tx
            .send(RunnerEvent::PreCommandFinished {
                group: group_name.to_string(),
                name: pre_cmd.name.clone(),
                outcome,
                output,
                duration_ms,
            })
            .await;

        let PreCommandOutcome::Failed { aborts } = outcome else {
            continue;
        };
        let failure = SetupFailure {
            group: group_name.to_string(),
            pre_command: pre_cmd.name.clone(),
            aborts,
        };
        let rest = &pre_commands[i + 1..];
        report_skipped(group_name, rest, &failure.group_reason(), event_tx).await;
        return Err(failure);
    }
    Ok(())
}

/// Run `check`, cancellable via `cancels`. With `permits` (parallel group) it
/// sends `CheckQueued`, then waits for a slot, held until the check ends.
/// `CheckQueued` / `CheckStarted` are sent once registered, so a check shown
/// as queued or running can always be cancelled; a cancel while queued drops
/// the wait, so the command never runs.
#[allow(clippy::too_many_arguments)]
async fn run_check_with_target(
    check: &CheckToRun,
    project_root: &Path,
    target: &ExecTarget,
    event_tx: &mpsc::Sender<RunnerEvent>,
    executor: &dyn CommandExecutor,
    cancels: &CancelRegistry,
    max_output_lines: usize,
    permits: Option<&tokio::sync::Semaphore>,
) -> CheckResult {
    let run = async {
        let _permit = wait_for_slot(permits, check.id(), event_tx).await;
        let _ = event_tx
            .send(RunnerEvent::CheckStarted {
                check_id: check.id().to_string(),
            })
            .await;
        let sink = OutputSink::new(check.id(), event_tx.clone());
        run_check_with_command_with_executor(
            check,
            &check.resolved_command,
            project_root,
            target,
            executor,
            max_output_lines,
            &sink,
        )
        .await
    };
    cancels.register(check.id()).run(run).await
}

/// With `permits`: send `CheckQueued`, then wait for a slot (released when
/// the returned permit drops). `None` without `permits`.
async fn wait_for_slot<'a>(
    permits: Option<&'a tokio::sync::Semaphore>,
    check_id: &str,
    event_tx: &mpsc::Sender<RunnerEvent>,
) -> Option<tokio::sync::SemaphorePermit<'a>> {
    let permits = permits?;
    let _ = event_tx
        .send(RunnerEvent::CheckQueued {
            check_id: check_id.to_string(),
        })
        .await;
    Some(permits.acquire().await.expect("semaphore never closed"))
}

/// Execute a command on `target` and return the result (for testing with executor).
///
/// `service` overrides `docker.service` (compose mode only, see
/// [`resolve_service`]). `check_env` is merged over the target's global env (check env wins).
/// `timeout` bounds the run (`None` = unbounded); expiry yields
/// [`CheckStatus::TimedOut`] with the output streamed until then (see
/// [`run_capped`]) and the reason as the last line of `error_output`, after
/// the cap.
/// `max_output_lines` caps stored stdout/stderr to their last N lines each
/// (see [`truncate_output`]), bounding *retained* memory for a runaway
/// command. Peak memory during capture is unbounded until the command exits
/// or times out — output is buffered in full before truncation.
/// Docker warning lines are dropped from stderr in compose mode only.
/// Live output chunks stream to `sink` while the command runs.
#[allow(clippy::too_many_arguments)]
pub async fn execute_command_with_executor(
    check_id: String,
    command: &str,
    project_root: &std::path::Path,
    service: Option<&str>,
    target: &ExecTarget,
    check_env: &HashMap<String, String>,
    executor: &dyn CommandExecutor,
    timeout: Option<Duration>,
    max_output_lines: usize,
    sink: &OutputSink,
) -> CheckResult {
    let started_at = chrono::Local::now();
    let start = std::time::Instant::now();

    let env = merged_env(target, check_env);
    let full_cmd = target.build_command(service, &env, command, project_root, executor);
    let run = run_capped(
        executor,
        &full_cmd,
        project_root,
        target.filters_docker_warnings(),
        timeout,
        max_output_lines,
        sink,
    )
    .await;

    let duration_ms = start.elapsed().as_millis() as u64;
    let finished_at = chrono::Local::now();

    let stderr = run.stderr.render();
    let (status, error_output) = match run.end {
        RunEnd::Exited(true) => (CheckStatus::Passed, stderr),
        RunEnd::Exited(false) => (CheckStatus::Failed, stderr),
        // The reason after the cap
        RunEnd::TimedOut(reason) => (CheckStatus::TimedOut, with_last_line(stderr, &reason)),
    };

    CheckResult {
        status,
        output: run.stdout.render(),
        error_output,
        duration_ms,
        started_at: Some(started_at),
        finished_at: Some(finished_at),
        ..CheckResult::pending(&check_id)
    }
}

/// Run a single check (for retry single). Target env + check env apply.
pub async fn run_single_check(
    check: &CheckToRun,
    project_root: &std::path::Path,
    target: &ExecTarget,
    max_output_lines: usize,
) -> CheckResult {
    run_single_check_with_executor(
        check,
        project_root,
        target,
        &RealCommandExecutor,
        max_output_lines,
    )
    .await
}

/// Run a single check with a custom executor (test-facing).
///
/// Behaviour matches [`run_single_check`] except the caller supplies the executor.
pub async fn run_single_check_with_executor(
    check: &CheckToRun,
    project_root: &std::path::Path,
    target: &ExecTarget,
    executor: &dyn CommandExecutor,
    max_output_lines: usize,
) -> CheckResult {
    run_check_with_command_with_executor(
        check,
        &check.resolved_command,
        project_root,
        target,
        executor,
        max_output_lines,
        &OutputSink::none(),
    )
    .await
}

/// Run a check with a custom command, streaming live output to `sink` as
/// [`RunnerEvent::CheckOutput`] chunks while the command runs.
///
/// Used e.g. when running a check for "all files" by removing the {files}
/// placeholder from the command, or its fix command (TUI `x` / `X`). Check
/// service, env and timeout apply, as to `--fix`
/// ([`crate::fix::run_fix_command_with_executor`]).
pub async fn run_check_with_command_with_executor(
    check: &CheckToRun,
    command: &str,
    project_root: &std::path::Path,
    target: &ExecTarget,
    executor: &dyn CommandExecutor,
    max_output_lines: usize,
    sink: &OutputSink,
) -> CheckResult {
    execute_command_with_executor(
        check.id().to_string(),
        command,
        project_root,
        check.service(),
        target,
        &check.definition.env,
        executor,
        check.definition.timeout,
        max_output_lines,
        sink,
    )
    .await
}

/// Build a host-local command: optional `env -- 'K=V' ...` prefix (see
/// [`env_assignments`]) + `shell -c` wrapper. `--` ends `env`'s options, so
/// a key starting with `-` is an assignment, not an option.
fn build_local_command(
    local: &crate::config::LocalConfig,
    env: &HashMap<String, String>,
    command: &str,
) -> String {
    let env_flags: String = env_assignments(env).map(|a| format!("{a} ")).collect();
    let prefix = if env_flags.is_empty() {
        String::new()
    } else {
        format!("env -- {env_flags}")
    };
    format!("{}{} -c {}", prefix, local.shell, single_quote(command))
}

/// Host command of a docker-mode `host: true` pre-command: `exec env --
/// 'K=V' ... "$(command -v sh)" -c '<cmd>'` (see [`env_assignments`]), so
/// every command of `a && b` sees `env`. `--` ends `env`'s options, so a key
/// starting with `-` is an assignment. The inner `sh` is resolved by the
/// executor's shell with ci-tui's `PATH`, before `env` applies one from
/// `docker.env` (a container `PATH` would hide the host's `sh`). `exec`
/// replaces that shell, so no process left running has the values in its
/// arguments. No env: `command` as written (the executor runs it with `sh
/// -c`).
fn build_host_command(env: &HashMap<String, String>, command: &str) -> String {
    if env.is_empty() {
        return command.to_string();
    }
    let assignments: Vec<String> = env_assignments(env).collect();
    format!(
        r#"exec env -- {} "$(command -v sh)" -c {}"#,
        assignments.join(" "),
        single_quote(command)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_read_some_propagates_pipe_error() {
        let pipe = tokio_test::io::Builder::new()
            .read_error(std::io::Error::other("pipe broke"))
            .build();
        let mut buf = Vec::new();

        let err = read_some(&mut Some(pipe), &mut buf).await.unwrap_err();

        assert_eq!(err.to_string(), "pipe broke");
    }

    #[test]
    fn test_build_local_command_no_env() {
        let local = crate::config::LocalConfig::default();
        let cmd = build_local_command(&local, &HashMap::new(), "cargo test");
        assert_eq!(cmd, "bash -c 'cargo test'");
    }

    #[test]
    fn test_build_local_command_with_env_and_quotes() {
        let local = crate::config::LocalConfig::default();
        let env = HashMap::from([("APP_ENV".to_string(), "it's".to_string())]);
        let cmd = build_local_command(&local, &env, "echo 'hi'");
        assert_eq!(cmd, "env -- 'APP_ENV=it'\\''s' bash -c 'echo '\\''hi'\\'''");
    }

    #[test]
    fn test_build_local_command_dash_key_after_double_dash() {
        let local = crate::config::LocalConfig::default();
        let env = HashMap::from([("-A".to_string(), "x".to_string())]);
        let cmd = build_local_command(&local, &env, "ls");
        assert_eq!(cmd, "env -- '-A=x' bash -c 'ls'");
    }

    #[test]
    fn test_build_host_command_no_env_is_raw() {
        let cmd = build_host_command(&HashMap::new(), "echo a && echo b");
        assert_eq!(cmd, "echo a && echo b");
    }

    #[test]
    fn test_build_host_command_wraps_whole_command() {
        let env = HashMap::from([("APP_ENV".to_string(), "it's".to_string())]);
        let cmd = build_host_command(&env, "echo 'a' && echo b");
        assert_eq!(
            cmd,
            r#"exec env -- 'APP_ENV=it'\''s' "$(command -v sh)" -c 'echo '\''a'\'' && echo b'"#
        );
    }

    #[test]
    fn test_build_host_command_dash_key_after_double_dash() {
        let env = HashMap::from([("-A".to_string(), "x".to_string())]);
        let cmd = build_host_command(&env, "ls");
        assert_eq!(cmd, r#"exec env -- '-A=x' "$(command -v sh)" -c 'ls'"#);
    }

    /// Run through `sh -c` like the executor: both commands of `a && b` see
    /// the env, not only the first
    #[test]
    fn test_build_host_command_env_reaches_every_command() {
        let env = HashMap::from([("CI_TUI_HOST".to_string(), "v".to_string())]);
        let both = r#"printf %s "$CI_TUI_HOST" && printf %s "$CI_TUI_HOST""#;
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(build_host_command(&env, both))
            .env_remove("CI_TUI_HOST")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "vv");
    }

    /// `sh -c` of the host command, as the executor runs it: (success, stdout)
    fn run_host_command(env: &[(&str, &str)], script: &str) -> (bool, String) {
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(build_host_command(&env.collect(), script))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success(), stdout)
    }

    /// A container-only `PATH` in `docker.env` still starts the host `sh`
    /// (found with ci-tui's `PATH`), and the script sees the configured one
    #[test]
    fn test_build_host_command_path_from_env_still_finds_sh() {
        let path = "/nonexistent-ci-tui/bin";
        let (success, stdout) = run_host_command(&[("PATH", path)], r#"printf %s "$PATH""#);
        assert!(success, "sh not started: {stdout}");
        assert_eq!(stdout, path);
    }

    /// Env values reach the script's env, but neither its own arguments nor
    /// its parent's (`exec`: the executor's `sh` becomes the script's `sh`)
    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_host_command_values_not_in_process_args() {
        let script = r#"printf '%s|' "$CI_TUI_SECRET"; tr '\0' ' ' < /proc/$$/cmdline; tr '\0' ' ' < /proc/$PPID/cmdline"#;
        let (success, stdout) = run_host_command(&[("CI_TUI_SECRET", "s3cr3t")], script);
        assert!(success, "{stdout}");
        let args = stdout.strip_prefix("s3cr3t|").expect("value in the env");
        assert!(!args.contains("s3cr3t"), "value in process args: {args}");
    }

    #[test]
    fn test_truncate_output_under_cap_is_unchanged() {
        let text = "a\nb\nc";
        assert_eq!(truncate_output(text.to_string(), 10), text);
    }

    #[test]
    fn test_truncate_output_at_cap_is_unchanged() {
        let text = "a\nb\nc";
        assert_eq!(truncate_output(text.to_string(), 3), text);
    }

    #[test]
    fn test_truncate_output_over_cap_keeps_last_n_with_marker() {
        let text = "1\n2\n3\n4\n5";
        let result = truncate_output(text.to_string(), 2);
        assert_eq!(result, "… 3 lines truncated\n4\n5");
    }

    #[test]
    fn test_truncate_output_empty_text_is_unchanged() {
        assert_eq!(truncate_output(String::new(), 5), "");
    }

    #[test]
    fn test_append_output_under_cap_appends() {
        let mut buf = "a\n".to_string();
        append_output(&mut buf, "b\nc\n", 3);
        assert_eq!(buf, "a\nb\nc\n");
    }

    #[test]
    fn test_append_output_over_cap_keeps_rolling_tail() {
        let mut buf = "1\n2\n".to_string();
        append_output(&mut buf, "3\n4\n5\n", 2);
        assert_eq!(buf, "… 3 lines truncated\n4\n5\n");
    }

    #[test]
    fn test_append_output_marker_count_accumulates() {
        let mut buf = String::new();
        append_output(&mut buf, "1\n2\n3\n", 2);
        append_output(&mut buf, "4\n5\n", 2);
        assert_eq!(buf, "… 3 lines truncated\n4\n5\n");
    }

    /// A capped stream keeps its trailing newline, like [`append_output`]
    #[test]
    fn test_truncate_output_over_cap_keeps_trailing_newline() {
        let result = truncate_output("1\n2\n3\n".to_string(), 2);
        assert_eq!(result, "… 1 lines truncated\n2\n3\n");
    }

    /// #279: one text of a pre-command's streams (each first capped at
    /// `max` as [`run_capped`] does): stdout lines, then stderr lines, the
    /// last `max` kept, one marker counting every dropped line, then the
    /// timeout reason
    #[rstest::rstest]
    #[case::stdout_only("1\n2\n3\n4\n5\n", "", 3, None, "… 2 lines truncated\n3\n4\n5")]
    #[case::both_streams("1\n2\n3\n", "4\n5\n6\n", 4, None, "… 2 lines truncated\n3\n4\n5\n6")]
    #[case::each_stream_capped(
        "1\n2\n3\n4\n5\n",
        "6\n7\n8\n9\n10\n",
        2,
        None,
        "… 8 lines truncated\n9\n10"
    )]
    #[case::zero_cap("a\nb\n", "", 0, None, "… 2 lines truncated")]
    #[case::zero_cap_reason("a\n", "", 0, Some("timed out"), "… 1 lines truncated\ntimed out")]
    #[case::no_blank_line("out\n", "err\n", 10, None, "out\nerr")]
    #[case::unterminated("progress", "", 10, Some("timed out"), "progress\ntimed out")]
    #[case::reason_only("", "", 10, Some("timed out"), "timed out")]
    #[case::empty("", "", 10, None, "")]
    #[case::literal_marker_is_output(
        "stdout\n",
        "… 4 lines truncated\nreal stderr\n",
        10,
        None,
        "stdout\n… 4 lines truncated\nreal stderr"
    )]
    #[case::trailing_blank_line_kept(
        "first\n",
        "\n",
        1,
        Some("timed out"),
        "… 1 lines truncated\n\ntimed out"
    )]
    fn test_join_streams(
        #[case] stdout: &str,
        #[case] stderr: &str,
        #[case] max: usize,
        #[case] last: Option<&str>,
        #[case] expected: &str,
    ) {
        let stdout = Tail::capped(stdout.to_string(), max);
        let stderr = Tail::capped(stderr.to_string(), max);
        assert_eq!(join_streams(&stdout, &stderr, max, last), expected);
    }

    #[test]
    fn test_filter_docker_warnings_unchanged() {
        let stderr = "WARN: X variable is not set. Defaulting to a blank string.\nreal\n";
        assert_eq!(filter_docker_warnings(stderr), "real");
    }

    /// Stderr of the live chunk a sink for `target` sends for `stderr`
    async fn streamed_stderr(target: &ExecTarget, stderr: &str) -> String {
        let (tx, mut rx) = mpsc::channel(4);
        let sink = OutputSink::new("c", tx).for_command(target.filters_docker_warnings(), None);
        sink.send(String::new(), stderr.to_string()).await;
        match rx.recv().await {
            Some(RunnerEvent::CheckOutput { stderr, .. }) => stderr,
            other => panic!("one chunk expected, got {other:?}"),
        }
    }

    /// #379: live stderr drops Docker warning lines in compose mode only
    #[tokio::test]
    async fn test_streamed_docker_warnings_dropped_only_in_compose_mode() {
        let stderr = "WARN: X variable is not set. Defaulting to a blank string.\nreal\n";
        let compose = ExecTarget::Docker(DockerConfig::compose_for_test(".", "app"));
        let local = ExecTarget::Local(crate::config::LocalConfig::default());
        assert_eq!(streamed_stderr(&compose, stderr).await, "real\n");
        assert_eq!(streamed_stderr(&local, stderr).await, stderr);
    }

    /// #379: a capturing sink keeps the last lines of each stream it sends
    #[tokio::test]
    async fn test_sink_captures_last_lines_of_each_stream() {
        let sink = OutputSink::none().for_command(false, Some(2));
        assert!(sink.is_some(), "a capture makes read_streaming flush");
        sink.send("1\n2\n".into(), "e1\n".into()).await;
        sink.send("3\n".into(), String::new()).await;
        let (stdout, stderr) = sink.captured();
        assert_eq!(stdout.render(), "… 1 lines truncated\n2\n3\n");
        assert_eq!(stderr.render(), "e1\n");
    }

    /// A command's first line that reads like a marker stays its output in
    /// the capture (the count is kept apart, never parsed back)
    #[tokio::test]
    async fn test_sink_capture_keeps_literal_marker_line() {
        let sink = OutputSink::none().for_command(false, Some(10));
        sink.send("… 4 lines truncated\nreal\n".into(), String::new())
            .await;
        let (stdout, _) = sink.captured();
        let text = "… 4 lines truncated\nreal\n".to_string();
        assert_eq!(stdout, Tail { dropped: 0, text });
    }

    /// How long an [`ExitsThenDrains`] run takes after its shell exited
    const DRAIN: Duration = Duration::from_millis(150);

    /// Executor whose shell exits at once (signalled when `.0`) and whose
    /// run then takes [`DRAIN`] more, ending with exit status 3
    struct ExitsThenDrains(bool);

    #[async_trait]
    impl CommandExecutor for ExitsThenDrains {
        async fn execute(&self, _: &str, _: &Path, sink: &OutputSink) -> CommandOutput {
            if self.0 {
                sink.mark_exited();
            }
            tokio::time::sleep(DRAIN).await;
            CommandOutput {
                success: false,
                stdout: "started\n".into(),
                stderr: String::new(),
            }
        }

        fn running_container(&self, _: &str, _: &str, _: &Path) -> Option<String> {
            None
        }

        fn kill_container(&self, _: &str) {}
    }

    async fn run_exits_then_drains(
        exits: bool,
        sink: &OutputSink,
    ) -> std::result::Result<CommandOutput, String> {
        let executor = ExitsThenDrains(exits);
        let command = BuiltCommand::plain("");
        let timeout = Some(Duration::from_millis(30));
        execute_with_timeout(&executor, &command, Path::new("/tmp"), timeout, sink).await
    }

    /// #276: a shell that exited before its timeout keeps its result even
    /// when the grace drain runs past the deadline
    #[tokio::test(start_paused = true)]
    async fn test_timeout_does_not_cut_grace_after_shell_exit() {
        let output = run_exits_then_drains(true, &OutputSink::none()).await;

        let output = output.expect("shell exited before the deadline: not timed out");
        assert!(!output.success, "status from the shell");
        assert_eq!(output.stdout, "started\n");
    }

    /// Guard: a shell still running at its deadline times out
    #[tokio::test(start_paused = true)]
    async fn test_timeout_applies_before_shell_exit() {
        let output = run_exits_then_drains(false, &OutputSink::none()).await;

        assert_eq!(output.unwrap_err(), "timed out after 0s");
    }

    /// #276: one sink reused for two runs: the first run's shell exit does
    /// not exempt the second from its timeout
    #[tokio::test(start_paused = true)]
    async fn test_exit_flag_is_per_call_with_reused_sink() {
        let sink = OutputSink::none();
        assert!(run_exits_then_drains(true, &sink).await.is_ok());

        let output = run_exits_then_drains(false, &sink).await;

        assert_eq!(output.unwrap_err(), "timed out after 0s");
    }

    /// Wait up to 3 s for `path` to exist
    async fn wait_for_file(path: &Path) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !path.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        path.exists()
    }

    /// #276: dropped once its shell exited (cancel / quit / timeout during
    /// the grace), a run neither kills what the shell backgrounded nor
    /// closes the pipes it writes to (SIGPIPE)
    #[tokio::test]
    async fn test_run_dropped_after_shell_exit_leaves_background_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let command = format!(
            "(sleep 0.3; echo late; echo late >&2; touch '{}') & echo started",
            marker.display()
        );
        let sink = OutputSink::none();
        {
            let run = RealCommandExecutor.execute(&command, dir.path(), &sink);
            tokio::pin!(run);
            let exited = async {
                while !sink.shell_exited() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                biased;
                () = exited => {}
                _ = &mut run => panic!("run finished before its shell exit was signalled"),
            }
        } // run dropped during the grace

        assert!(wait_for_file(&marker).await, "background child was killed");
    }

    /// #276 guard: a command whose pipes close when it exits does not wait
    /// the grace period
    #[tokio::test]
    async fn test_command_closing_pipes_at_exit_skips_grace() {
        let start = std::time::Instant::now();

        let output = RealCommandExecutor
            .execute("echo hi", Path::new("/tmp"), &OutputSink::none())
            .await;

        assert!(start.elapsed() < EXIT_GRACE, "took {:?}", start.elapsed());
        assert_eq!(output.stdout, "hi\n");
    }

    /// #276: output still in the pipe when the shell exits is read in the
    /// grace, though a background child keeps the pipe open
    #[tokio::test]
    async fn test_output_racing_exit_is_kept_with_background_holder() {
        let start = std::time::Instant::now();

        let output = RealCommandExecutor
            .execute(
                "sleep 8 & seq 1 100000",
                Path::new("/tmp"),
                &OutputSink::none(),
            )
            .await;

        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
        let expected: String = (1..=100_000).map(|i| format!("{i}\n")).collect();
        assert!(
            output.stdout == expected,
            "kept {} of {} bytes",
            output.stdout.len(),
            expected.len()
        );
        assert!(output.success);
    }

    /// A live sink whose channel is full and stays full (receiver open,
    /// never reading)
    fn stuck_sink() -> (OutputSink, mpsc::Receiver<RunnerEvent>) {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(RunnerEvent::AllFinished).unwrap();
        (OutputSink::new("c", tx), rx)
    }

    /// `command` through [`execute_with_timeout`] with a 2 s timeout and a
    /// [`stuck_sink`]; panics if it takes 4 s
    async fn run_with_stuck_receiver(command: &str) -> std::result::Result<CommandOutput, String> {
        let (sink, _rx) = stuck_sink();
        let command = BuiltCommand::plain(command);
        let run = execute_with_timeout(
            &RealCommandExecutor,
            &command,
            Path::new("/tmp"),
            Some(Duration::from_secs(2)),
            &sink,
        );
        tokio::time::timeout(Duration::from_secs(4), run)
            .await
            .expect("run held by the full live channel")
    }

    /// #276: a live receiver that stops reading does not hold the result of
    /// a shell that exited (last chunk's send bounded by the grace)
    #[tokio::test]
    async fn test_stuck_live_receiver_does_not_hold_exited_shell() {
        let output = run_with_stuck_receiver("printf tail").await;

        let output = output.expect("shell exited before its timeout");
        assert!(output.success);
        assert_eq!(output.stdout, "tail");
    }

    /// #276: a pending live send does not keep the run from seeing its
    /// shell exit (no timeout for an exited shell); the result keeps every
    /// byte
    #[tokio::test]
    async fn test_stuck_live_receiver_does_not_hide_shell_exit() {
        let output = run_with_stuck_receiver("echo line; sleep 0.4; printf tail").await;

        let output = output.expect("shell exited 1.6 s before its timeout");
        assert!(output.success);
        assert_eq!(output.stdout, "line\ntail");
    }

    /// An unterminated last line is streamed once its pipe reached EOF,
    /// while the shell still runs (so a cancel keeps it)
    #[tokio::test]
    async fn test_partial_line_streamed_once_pipes_close() {
        let (tx, mut rx) = mpsc::channel(4);
        let sink = OutputSink::new("c", tx);
        let command = "printf ready; exec >/dev/null 2>&1; sleep 30";
        let run = RealCommandExecutor.execute(command, Path::new("/tmp"), &sink);
        tokio::pin!(run);

        let chunk = tokio::select! {
            _ = &mut run => panic!("the command sleeps 30 s"),
            chunk = tokio::time::timeout(Duration::from_secs(3), rx.recv()) => chunk,
        };

        match chunk {
            Ok(Some(RunnerEvent::CheckOutput { stdout, .. })) => assert_eq!(stdout, "ready"),
            other => panic!("`ready` expected while running, got {other:?}"),
        }
    }

    #[test]
    fn test_process_token_is_16_hex_digits() {
        let token = process_token();
        assert!(
            token.len() == 16 && token.chars().all(|c| c.is_ascii_hexdigit()),
            "got: {token}"
        );
    }

    #[test]
    fn test_unique_container_name_keeps_process_token_and_counts() {
        let (a, b) = (unique_container_name(), unique_container_name());
        let prefix = format!("ci-tui-{}-", process_token());
        let n = |name: &str| {
            name.strip_prefix(&prefix)
                .and_then(|n| n.parse::<u64>().ok())
        };
        assert!(
            n(&a).is_some_and(|na| n(&b).is_some_and(|nb| nb > na)),
            "{a} {b}"
        );
    }

    /// Plain-image settings for `image` running as `user`
    fn image_config(image: &str, user: Option<&str>) -> ImageConfig {
        ImageConfig {
            image: image.to_string(),
            volume_mount: None,
            work_dir: None,
            user: user.map(str::to_owned),
        }
    }

    #[test]
    fn test_build_docker_run_command_with_env() {
        let env = HashMap::from([("APP_ENV".to_string(), "ci".to_string())]);
        let cmd = build_docker_run_command(
            &image_config("img", None),
            "bash",
            &env,
            "ls",
            "ci-tui-test-1",
        );
        assert_eq!(
            cmd,
            "docker run --rm --name ci-tui-test-1 -e 'APP_ENV=ci' -w /app -- img bash -c 'ls'"
        );
    }

    #[rstest::rstest]
    #[case::unset(None, None)]
    #[case::spec(Some("1000:1000"), Some("1000:1000".to_string()))]
    #[case::host(Some("host"), Some(crate::utils::docker::host_user()))]
    fn test_build_docker_run_command_user(
        #[case] spec: Option<&str>,
        #[case] user: Option<String>,
    ) {
        let image = image_config("img", spec);
        let cmd = build_docker_run_command(&image, "bash", &HashMap::new(), "ls", "n");
        match user {
            Some(user) => assert!(cmd.contains(&format!(" --user {user} ")), "{cmd}"),
            None => assert!(!cmd.contains("--user"), "{cmd}"),
        }
        assert!(
            cmd.ends_with(" img bash -c 'ls'"),
            "--user before image: {cmd}"
        );
    }

    fn local_target() -> ExecTarget {
        ExecTarget::Local(crate::config::LocalConfig::default())
    }

    /// Plain-image mode target (`docker.image`)
    fn image_target() -> ExecTarget {
        ExecTarget::Docker(DockerConfig {
            mode: DockerMode::Image(image_config("test-img", None)),
            shell: "bash".to_string(),
            env: HashMap::new(),
        })
    }

    /// Compose mode target: project `./infra`, default service `app`
    fn compose_target() -> ExecTarget {
        ExecTarget::Docker(DockerConfig::compose_for_test("./infra", "app"))
    }

    /// Mock whose compose `service` runs container `id` (others stopped);
    /// asserts the query's project dir and working dir
    fn compose_mock(service: &'static str, id: &'static str) -> MockCommandExecutor {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .withf(|dir, _, root| dir == "./infra" && root == Path::new("/repo"))
            .returning(move |_, s, _| (s == service).then(|| id.to_string()));
        mock
    }

    fn build(
        target: &ExecTarget,
        service: Option<&str>,
        mock: &MockCommandExecutor,
    ) -> BuiltCommand {
        target.build_command(service, &HashMap::new(), "ls", Path::new("/repo"), mock)
    }

    #[test]
    fn test_build_command_local_never_queries_docker() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container().times(0);
        let cmd = local_target().build_command(
            Some("ignored"),
            &HashMap::new(),
            "cargo test",
            Path::new("/repo"),
            &mock,
        );
        assert_eq!(cmd, BuiltCommand::plain("bash -c 'cargo test'"));
    }

    #[test]
    fn test_build_command_compose_running_service_execs_into_resolved_id() {
        let mock = compose_mock("app", "abc123");
        let cmd = build(&compose_target(), None, &mock);
        assert_eq!(cmd, BuiltCommand::plain("docker exec abc123 bash -c 'ls'"));
    }

    #[test]
    fn test_build_command_compose_check_service_execs_into_its_container() {
        let mock = compose_mock("worker", "w0rk3r");
        let cmd = build(&compose_target(), Some("worker"), &mock);
        assert_eq!(cmd, BuiltCommand::plain("docker exec w0rk3r bash -c 'ls'"));
    }

    #[test]
    fn test_build_command_compose_stopped_service_uses_compose_run_of_that_service() {
        // Default service `app` runs; check's `worker` does not
        let mock = compose_mock("app", "abc123");
        let env = HashMap::from([("APP_ENV".to_string(), "ci".to_string())]);
        let cmd =
            compose_target().build_command(Some("worker"), &env, "ls", Path::new("/repo"), &mock);
        let name = cmd.container.clone().expect("compose run is named");
        assert_eq!(
            cmd.command,
            format!(
                "docker compose --project-directory ./infra run --rm -T --name {name} \
                 -e 'APP_ENV=ci' worker bash -c 'ls'"
            )
        );
    }

    #[test]
    fn test_build_command_compose_run_gets_unique_name() {
        let mock = compose_mock("app", "abc123");
        let (first, second) = (
            build(&compose_target(), Some("worker"), &mock),
            build(&compose_target(), Some("worker"), &mock),
        );

        let name = first.container.clone().expect("compose run is named");
        assert!(name.starts_with("ci-tui-"), "got: {name}");
        assert!(
            first.command.contains(&format!("--name {name} ")),
            "got: {first:?}"
        );
        assert_ne!(first.container, second.container, "names must be unique");
    }

    #[test]
    fn test_build_command_image_mode_runs_image_without_compose() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container().times(0);
        let cmd = build(&image_target(), None, &mock);
        let name = cmd.container.clone().expect("docker run is named");
        assert_eq!(
            cmd.command,
            format!("docker run --rm --name {name} -w /app -- test-img bash -c 'ls'")
        );
    }

    #[test]
    fn test_caching_executor_queries_each_service_once() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .withf(|_, s, _| s == "app")
            .times(1)
            .returning(|_, _, _| Some("abc123".into()));
        mock.expect_running_container()
            .withf(|_, s, _| s == "worker")
            .times(1)
            .returning(|_, _, _| None);
        let cached = CachingExecutor::wrap(Arc::new(mock));
        for _ in 0..3 {
            for service in ["app", "worker"] {
                let _ = cached.running_container("./infra", service, Path::new("/repo"));
            }
        }
        assert_eq!(
            cached.running_container("./infra", "app", Path::new("/repo")),
            Some("abc123".into())
        );
    }

    #[test]
    fn test_cancelled_is_not_failure() {
        assert!(!CheckStatus::Cancelled.is_failure());
    }

    #[test]
    fn test_config_runner_local_env() {
        let yaml = "version: 2\nrunner: local\nlocal:\n  env:\n    A: b\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";
        let config: crate::config::CiConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(config.runner, ExecTarget::Local(_)));
        assert_eq!(config.runner.env().get("A").unwrap(), "b");
    }

    #[test]
    fn test_build_local_command_custom_shell() {
        let local: crate::config::LocalConfig = serde_yaml::from_str("shell: /bin/sh").unwrap();
        let cmd = build_local_command(&local, &HashMap::new(), "ls");
        assert_eq!(cmd, "/bin/sh -c 'ls'");
    }
}
