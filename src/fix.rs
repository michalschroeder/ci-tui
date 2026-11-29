//! Fix mode for running auto-fix commands on changed files.
//!
//! This module provides functionality to run fix commands (like `cargo fmt`,
//! `php-cs-fixer`, etc.) on files that have changed. It iterates through all
//! checks with `fix_command` defined and executes them.
//!
//! # Usage
//!
//! Invoked via `--fix` CLI flag. Runs fix commands sequentially and reports
//! success/failure for each. A fix runs like TUI `x`
//! ([`run_fix_command_with_executor`]): the check's compose `service`, its
//! `env` over the global one and its `timeout` apply. A failed or timed-out
//! fix prints its stdout and stderr like a failed `--simple` check
//! ([`crate::simple::format_failed_check`]); a timeout is a failed fix. A
//! fix that times out in a `docker exec` may still be running in its
//! container, so the run stops there: later fixes are reported not run and
//! the verification is skipped (exit 1).
//! Once all fixes ran, the checks of passing fixes are verified by re-running
//! them (unless `--no-verify`): only checks the run selected (not on-demand /
//! skipped), through [`CheckRunner`] like a normal run (group order,
//! pre-commands, parallel limits).
//!
//! A failed stdout write (see [`crate::color`]) stops the run at that
//! write, i.e. at the next line after a reader went away: the running fix
//! command or verification is killed (except a command run via `docker
//! exec` in an already running Compose container: only the local client is
//! killed, the command finishes inside the container), nothing later
//! starts (the runner starts a verification group only once the previous
//! one's events were printed), no summary is printed. Every fix and
//! verification that finished counts, also one whose line was never
//! printed (still queued when the write failed), and so do the
//! verifications a failed pre-command blocked.
//!
//! # Exit Codes
//!
//! - `0`: All fix commands (and verifications) passed; a failing
//!   verification of an `allow_failure` check is not a failure
//! - `1`: One or more fix commands, verifications or verification group
//!   pre-commands failed
//! - Stdout closed (`| head`): `0` / `1` as above, from the fixes and
//!   verifications that finished before the cut; any other stdout write
//!   error (full disk) is an error (`3`)

use crate::checks::{keeps, severity_in, CheckToRun, Decision, FilePatternEval, Severity};
use crate::color::{closed_pipe_ok, cprint, cprintln, Printed};
use crate::config::{CheckDefinition, CiConfig};
use crate::git::ChangedFiles;
use crate::report;
use crate::runner::{
    is_truncation_marker, CachingExecutor, CheckResult, CheckRunner, CheckStatus, CommandExecutor,
    ExecTarget, OutputSink, PreCommandOutcome, RunnerEvent,
};
use crate::utils::time;
use anyhow::Result;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Summary of a fix run — consumed by `run` (prints, exit code) or by tests.
#[derive(Debug, Clone, Default)]
pub struct FixSummary {
    /// Checks with a `fix_command` in the config (after `--only` /
    /// `--group`), whether their fix ran or not
    pub fix_checks: usize,
    pub fix_count: usize,
    pub pass_count: usize,
    pub fail_count: usize,
    /// Verification on (not `--no-verify`)
    pub verify: bool,
    /// Passed fixes whose check was re-run and passed / failed (or whose
    /// group setup failed) / failed as an allowed failure (warning)
    pub verify_pass_count: usize,
    pub verify_fail_count: usize,
    pub verify_warning_count: usize,
    /// Passed fixes not verified: check not selected, or on-demand
    pub unverified_count: usize,
    /// Fix that timed out in a `docker exec` and may still be running in
    /// its container: the fixes after it and the verification were skipped
    pub stopped_by: Option<String>,
    /// Fixes not run because of [`Self::stopped_by`]
    pub not_run_count: usize,
    /// A fix, a verification (not of an `allow_failure` check) or a
    /// verification pre-command failed
    pub has_failures: bool,
    pub elapsed: std::time::Duration,
}

impl FixSummary {
    /// Passed fixes whose check was re-run (or whose group setup failed)
    pub fn verify_count(&self) -> usize {
        self.verify_pass_count + self.verify_fail_count + self.verify_warning_count
    }
}

/// Run fix commands for all checks using the supplied executor (test-facing).
///
/// `verify`: the checks the run selected ([`crate::checks::select_checks`]),
/// to verify passing fixes against; `None` skips verification.
///
/// # Errors
///
/// Returns the [`crate::color::StdoutError`] when stdout cannot be written.
pub async fn run_with_executor(
    config: CiConfig,
    changed_files: ChangedFiles,
    project_root: PathBuf,
    verify: Option<Vec<CheckToRun>>,
    executor: Arc<dyn CommandExecutor>,
) -> Result<FixSummary> {
    let mut summary = FixSummary::default();
    run_fixes(
        config,
        &changed_files,
        &project_root,
        verify,
        executor,
        &mut summary,
    )
    .await?;
    Ok(summary)
}

/// Run fix commands for all checks with fix_command defined, verifying
/// passing ones against `verify` (see [`run_with_executor`]).
/// `filtered_out`: `--only` / `--group` left out every fix command of the
/// loaded config (worded in the no-fix message). Exit code 1 when a fix or
/// verification failed, else 0; a closed stdout stops the run with the code
/// of what finished before (see the module docs).
///
/// # Errors
///
/// Returns the [`crate::color::StdoutError`] when stdout fails other than
/// by a closed pipe.
pub async fn run(
    config: CiConfig,
    changed_files: ChangedFiles,
    project_root: PathBuf,
    verify: Option<Vec<CheckToRun>>,
    filtered_out: bool,
) -> Result<i32> {
    let mut summary = FixSummary::default();
    let run = print_and_fix(
        config,
        &changed_files,
        &project_root,
        verify,
        filtered_out,
        &mut summary,
    );
    closed_pipe_ok(run.await)?;
    Ok(match summary.has_failures {
        true => crate::exit::CHECKS_FAILED,
        false => crate::exit::SUCCESS,
    })
}

/// Header, [`run_fixes`] with real commands, then the summary (the no-fix
/// message when no fix ran, see [`run`] for `filtered_out`)
async fn print_and_fix(
    config: CiConfig,
    changed_files: &ChangedFiles,
    project_root: &Path,
    verify: Option<Vec<CheckToRun>>,
    filtered_out: bool,
    summary: &mut FixSummary,
) -> Printed {
    cprintln!(
        "\x1b[1mFix Mode\x1b[0m - {} vs {}",
        crate::report::changed_text(changed_files),
        changed_files.base_ref
    )?;
    cprintln!()?;

    let executor = Arc::new(crate::runner::RealCommandExecutor);
    run_fixes(
        config,
        changed_files,
        project_root,
        verify,
        executor,
        summary,
    )
    .await?;

    if summary.fix_count == 0 {
        let message = no_fix_message(summary.fix_checks, filtered_out);
        return cprintln!("\x1b[33m{message}\x1b[0m");
    }
    cprintln!("\x1b[1m── Summary ──\x1b[0m")?;
    cprintln!("{}", format_summary(summary))
}

/// Fix commands, then the verification of passing ones against `verify`,
/// counting into `summary`. A failed stdout write stops the run there:
/// the running command is killed (its future dropped), nothing later
/// starts.
async fn run_fixes(
    config: CiConfig,
    changed_files: &ChangedFiles,
    project_root: &Path,
    verify: Option<Vec<CheckToRun>>,
    executor: Arc<dyn CommandExecutor>,
    summary: &mut FixSummary,
) -> Printed {
    let start_time = Instant::now();
    // One fix run (verification included): each service resolved once
    let executor = CachingExecutor::wrap(executor);
    let ctx = FixCtx {
        config: &config,
        changed_files,
        project_root,
        executor: executor.as_ref(),
    };
    summary.fix_checks = count_fix_checks(&config);

    let mut fixed = Vec::new();
    for (group_name, group_config) in config.groups() {
        run_group_fixes(&ctx, group_name, group_config, summary, &mut fixed).await?;
    }
    // A fix still running in its container could undo a verification
    let verify = verify.filter(|_| summary.stopped_by.is_none());
    summary.verify = verify.is_some();
    if let Some(selected) = verify {
        let runner = CheckRunner::with_executor(config, project_root, executor);
        verify_fixes(&runner, &selected, &fixed, summary).await?;
    }

    summary.elapsed = start_time.elapsed();
    Ok(())
}

/// Why no fix command ran: the config has none (`filtered_out`: `--only` /
/// `--group` left out the ones it has), or none of its `fix_checks` checks
/// with one had a file for its `{files}` (no match, or only deleted /
/// `files_filter`-dropped ones)
fn no_fix_message(fix_checks: usize, filtered_out: bool) -> String {
    match (fix_checks, filtered_out) {
        (0, false) => "No fix commands in config.".to_string(),
        (0, true) => "No fix commands in the selected checks.".to_string(),
        (n, _) => {
            let checks = match n {
                1 => "1 check".to_string(),
                n => format!("{n} checks"),
            };
            format!(
                "No fix commands apply to the changed files \
                 ({checks} with a fix command, no eligible files for {{files}})."
            )
        }
    }
}

/// Colored summary line: fix counts, then verification counts when on
fn format_summary(summary: &FixSummary) -> String {
    let elapsed = time::format_from_duration(summary.elapsed);
    let mut verified = String::new();
    if summary.verify {
        verified = format!(
            ", {}/{} verified",
            summary.verify_pass_count,
            summary.verify_count()
        );
        if summary.unverified_count > 0 {
            verified += &format!(", {} not verified", summary.unverified_count);
        }
        if summary.verify_warning_count > 0 {
            verified += &format!(", {}", report::warning_count(summary.verify_warning_count));
        }
    }
    let not_run = match summary.not_run_count {
        0 => String::new(),
        n => format!(", {n} not run"),
    };
    if summary.has_failures {
        format!(
            "\x1b[31m✗ {}/{} fixes passed, {} failed{not_run}{verified} in {elapsed}\x1b[0m",
            summary.pass_count, summary.fix_count, summary.fail_count,
        )
    } else if summary.verify_warning_count > 0 {
        format!(
            "\x1b[33mAll {} fixes passed{verified} in {elapsed}\x1b[0m",
            summary.fix_count
        )
    } else {
        format!(
            "\x1b[32m✓ All {} fixes passed{verified} in {elapsed}\x1b[0m",
            summary.fix_count
        )
    }
}

/// Resolve whether a check's fix command should run and return the resolved command
fn resolve_check_fix(
    config: &CiConfig,
    check: &CheckDefinition,
    changed_files: &ChangedFiles,
) -> Option<String> {
    let fix_command = check.fix_command.as_ref()?;
    let matching_files = resolve_matching_files(config, check, changed_files);
    if matching_files.is_empty() && fix_command.contains("{files}") {
        return None;
    }
    Some(resolve_fix_command(fix_command, &matching_files))
}

/// Checks of `config` with a `fix_command`
pub fn count_fix_checks(config: &CiConfig) -> usize {
    config
        .iter_checks()
        .filter(|(_, _, check)| check.fix_command.is_some())
        .count()
}

/// Whether fix mode would run any fix command
pub fn has_fixes(config: &CiConfig, changed_files: &ChangedFiles) -> bool {
    config.groups().any(|(_, group)| {
        group
            .checks
            .values()
            .any(|check| resolve_check_fix(config, check, changed_files).is_some())
    })
}

/// Shared inputs of one fix run
struct FixCtx<'a> {
    config: &'a CiConfig,
    changed_files: &'a ChangedFiles,
    project_root: &'a Path,
    executor: &'a dyn CommandExecutor,
}

/// Run fix commands for a single group, counting into `summary`; the ids of
/// passing ones go to `fixed`
async fn run_group_fixes(
    ctx: &FixCtx<'_>,
    group_name: &str,
    group_config: &crate::config::GroupConfig,
    summary: &mut FixSummary,
    fixed: &mut Vec<String>,
) -> Printed {
    let target: &ExecTarget = &ctx.config.runner;
    let mut group_has_fixes = false;

    for (check_id, check) in &group_config.checks {
        let Some(resolved_command) = resolve_check_fix(ctx.config, check, ctx.changed_files) else {
            continue;
        };

        if !group_has_fixes {
            let display_name = group_config.display_name(group_name);
            cprintln!("\x1b[1;36m── {} ──\x1b[0m", display_name.to_uppercase())?;
            group_has_fixes = true;
        }

        if let Some(running) = &summary.stopped_by {
            cprintln!("{}", format_not_run(check_id, running))?;
            summary.not_run_count += 1;
            continue;
        }

        cprintln!(
            "  \x1b[33m●\x1b[0m {} \x1b[90m(running fix...)\x1b[0m",
            check_id
        )?;

        let result = run_fix_command_with_executor(
            &resolved_command,
            check_id,
            check,
            ctx.project_root,
            target,
            ctx.executor,
            ctx.config.max_output_lines,
        )
        .await;

        let success = result.status == CheckStatus::Passed;
        summary.fix_count += 1;
        summary.pass_count += usize::from(success);
        summary.fail_count += usize::from(!success);
        summary.has_failures |= !success;
        if success {
            fixed.push(check_id.clone());
        }
        // Killing a `docker exec` client leaves the fixer running
        let service = check.service.as_deref();
        let still_running = result.status == CheckStatus::TimedOut
            && target.runs_in_exec(service, ctx.project_root, ctx.executor);
        if still_running {
            summary.stopped_by = Some(check_id.clone());
        }
        cprint!("{}", format_fix_result(&result))?;
        if still_running {
            cprintln!("{}", format_still_running(check_id))?;
        }
    }

    if group_has_fixes {
        cprintln!()?;
    }
    Ok(())
}

/// Re-run the checks of the `fixed` ids the run `selected` (not on-demand)
/// with `runner`, counting into `summary`; the others are only reported as
/// not verified. Checks a failed pre-command kept from running fail (the
/// runner reports them). The not-run fallback after the run is only a
/// safety net for a check the runner reported nothing for (panicked task).
/// A failed print drops the verification run, which kills its checks.
async fn verify_fixes(
    runner: &CheckRunner,
    selected: &[CheckToRun],
    fixed: &[String],
    summary: &mut FixSummary,
) -> Printed {
    if fixed.is_empty() {
        return Ok(());
    }
    cprintln!("\x1b[1;36m── VERIFY ──\x1b[0m")?;
    let mut checks = Vec::new();
    for id in fixed {
        let check = selected.iter().find(|c| c.id() == id);
        match check.map(|c| (c, c.decision())) {
            Some((check, Decision::Run)) => checks.push(check.clone()),
            Some((_, Decision::OnDemand)) => unverified(id, "on-demand", summary)?,
            _ => unverified(id, "not selected", summary)?,
        }
    }

    let mut tally = VerifyTally {
        checks: selected,
        not_run: checks.iter().map(|c| c.id().to_string()).collect(),
        failed_setups: Vec::new(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    // `tx` dropped when the run ends, ending `report`
    let run = async move {
        let _ = runner.run_checks(checks, tx).await;
        Ok(())
    };
    let report = async {
        while let Some(event) = rx.recv().await {
            tally.count(&event, summary);
            print_verify_event(&event, selected)?;
        }
        Ok(())
    };
    if let Err(e) = tokio::try_join!(run, report) {
        // The run is dropped (its checks killed): count what it sent before
        while let Ok(event) = rx.try_recv() {
            tally.count(&event, summary);
        }
        tally.count_blocked(summary);
        return Err(e);
    }

    for id in tally.not_run {
        let result = CheckResult::blocked(&id, NO_RESULT);
        count_verified(&result, selected, summary);
        cprint!("{}", format_verify_result(&result, Severity::Error))?;
    }
    cprintln!()
}

/// Why a verified check has no result (the runner reported none)
const NO_RESULT: &str = "Not run: the runner reported no result";

/// What a verification run reported so far, counted whether or not it gets
/// printed
struct VerifyTally<'a> {
    /// The selected checks (severity lookup)
    checks: &'a [CheckToRun],
    /// Verified checks without a result yet
    not_run: Vec<String>,
    /// Groups a failed pre-command stopped (`on_failure: abort` /
    /// `skip_group`)
    failed_setups: Vec<String>,
}

impl VerifyTally<'_> {
    /// Count `event` into `summary`: a finished check (dropped from
    /// `not_run`), or a group's failed setup. A failed pre-command does not
    /// fail the run itself: the checks it kept from running do
    fn count(&mut self, event: &RunnerEvent, summary: &mut FixSummary) {
        match event {
            RunnerEvent::CheckFinished { result } => self.finished(result, summary),
            RunnerEvent::PreCommandFinished {
                group,
                outcome: PreCommandOutcome::Failed { .. },
                ..
            } => self.failed_setups.push(group.clone()),
            _ => (),
        }
    }

    fn finished(&mut self, result: &CheckResult, summary: &mut FixSummary) {
        self.not_run.retain(|id| *id != result.check_id);
        count_verified(result, self.checks, summary);
    }

    /// After the run was dropped: count the checks without a result of a
    /// group whose setup failed as not run (failures), as the runner would
    /// have reported them
    fn count_blocked(&self, summary: &mut FixSummary) {
        let blocked = self.not_run.iter().filter(|id| self.setup_failed(id));
        for id in blocked {
            count_verified(&CheckResult::blocked(id, NO_RESULT), self.checks, summary);
        }
    }

    /// Check `id`'s group had a failed setup
    fn setup_failed(&self, id: &str) -> bool {
        let check = self.checks.iter().find(|c| c.id() == id);
        check.is_some_and(|c| self.failed_setups.iter().any(|g| g == c.group()))
    }
}

/// Count a verification `result` into `summary`; a [`Severity::Warning`]
/// (check looked up in `checks`) does not fail the run
fn count_verified(result: &CheckResult, checks: &[CheckToRun], summary: &mut FixSummary) {
    let count = match severity_in(checks, result) {
        _ if result.status == CheckStatus::Passed => &mut summary.verify_pass_count,
        Severity::Warning => &mut summary.verify_warning_count,
        _ => {
            summary.has_failures = true;
            &mut summary.verify_fail_count
        }
    };
    *count += 1;
}

/// Count and print a passing fix not verified, with the `reason`
fn unverified(check_id: &str, reason: &str, summary: &mut FixSummary) -> Printed {
    summary.unverified_count += 1;
    cprintln!("{}", format_unverified(check_id, reason))
}

/// Print a verification run event: check started / finished (a finished
/// one of `checks` with its output), failed or ignored pre-command with its
/// output, skipped pre-command with the reason; others print nothing
fn print_verify_event(event: &RunnerEvent, checks: &[CheckToRun]) -> Printed {
    match event {
        RunnerEvent::CheckStarted { check_id } => {
            cprintln!("  \x1b[33m●\x1b[0m {check_id} \x1b[90m(verifying...)\x1b[0m")
        }
        RunnerEvent::CheckFinished { result } => {
            let severity = severity_in(checks, result);
            cprint!("{}", format_verify_result(result, severity))
        }
        event => match report::format_pre_command_event(event) {
            Some(line) => cprint!("{line}"),
            None => Ok(()),
        },
    }
}

/// Warning after `check_id`'s fix timed out in a `docker exec`: only the
/// local client was killed (see [`crate::runner::execute_built`])
fn format_still_running(check_id: &str) -> String {
    format!(
        "  \x1b[33m⚠ fix of {check_id} may still be running inside its container (docker exec \
         cannot be stopped): remaining fixes and verification skipped\x1b[0m"
    )
}

/// Line for a fix not run because the timed-out fix of `running` may still
/// be running
fn format_not_run(check_id: &str, running: &str) -> String {
    format!(
        "  \x1b[31m⊘\x1b[0m {check_id} \x1b[31mnot run\x1b[0m \
         \x1b[90m(fix of {running} may still be running)\x1b[0m"
    )
}

/// Line for a passing fix that is not verified, with the `reason`
fn format_unverified(check_id: &str, reason: &str) -> String {
    format!("  \x1b[90m○ {check_id} not verified ({reason})\x1b[0m")
}

/// Verification result: green "verified", or red `✗` "still failing" (yellow
/// `⚠` "still failing (allowed)" for a [`Severity::Warning`]), or red `⊘`
/// "not run" when it never ran, plus the check's output (the reason when
/// not run)
fn format_verify_result(result: &CheckResult, severity: Severity) -> String {
    let (id, duration) = (&result.check_id, time::format(result.duration_ms));
    if result.status == CheckStatus::Passed {
        return format!("  \x1b[32m✓\x1b[0m {id} \x1b[90mverified {duration}\x1b[0m\n");
    }
    if result.not_run {
        // Never ran: a real failure whatever `allow_failure`, so a red box
        let reason = crate::simple::format_failed_check(result, None, Severity::Error);
        return format!("  \x1b[31m⊘\x1b[0m {id} \x1b[31mnot run\x1b[0m\n{reason}");
    }
    let failed = crate::simple::format_failed_check(result, None, severity);
    let (color, glyph, note) = match severity {
        Severity::Warning => (33, "⚠", " (allowed)"),
        _ => (31, "✗", ""),
    };
    format!(
        "  \x1b[{color}m{glyph}\x1b[0m {id} \x1b[{color}mstill failing{note}\x1b[0m \x1b[90m{duration}\x1b[0m\n{failed}"
    )
}

/// Determine which changed files a check applies to based on its triggers:
/// `file_pattern` matches (all changed files without one), minus the ones
/// `files_filter` drops
fn resolve_matching_files<'a>(
    config: &CiConfig,
    check: &'a CheckDefinition,
    changed_files: &'a ChangedFiles,
) -> Vec<&'a str> {
    let all = || changed_files.files.iter().map(String::as_str);
    let Some(triggers) = &check.triggers else {
        return all().collect();
    };
    let filter = triggers.files_filter.as_ref();
    match triggers.file_pattern.as_deref() {
        Some(key) => FilePatternEval::evaluate(config, changed_files, key, filter).kept,
        None => all().filter(|f| keeps(filter, f)).collect(),
    }
}

/// Colored lines for a fix result: green `✓` and duration when it passed,
/// else red `✗` "failed" / "timed out" and duration, then its output in a
/// red box like a failed `--simple` check
/// ([`crate::simple::format_failed_check`]: stdout, then stderr in red; a
/// timeout's reason is its stderr). A failure that printed nothing (or only
/// whitespace) gets `Fix command '<id>' failed with no output` in the box.
fn format_fix_result(result: &CheckResult) -> String {
    let (id, duration) = (&result.check_id, time::format(result.duration_ms));
    if result.status == CheckStatus::Passed {
        return format!("  \x1b[32m✓\x1b[0m {id} \x1b[90m{duration}\x1b[0m\n");
    }
    let outcome = match result.status {
        CheckStatus::TimedOut => "timed out",
        _ => "failed",
    };
    let shown = if blank_output(&result.output) && blank_output(&result.error_output) {
        Cow::Owned(CheckResult {
            error_output: format!("Fix command '{id}' failed with no output"),
            ..result.clone()
        })
    } else {
        Cow::Borrowed(result)
    };
    let output = crate::simple::format_failed_check(&shown, None, Severity::Error);
    format!("  \x1b[31m✗\x1b[0m {id} \x1b[31m{outcome}\x1b[0m \x1b[90m{duration}\x1b[0m\n{output}")
}

/// Nothing in `text` but whitespace and the runner's truncation marker
fn blank_output(text: &str) -> bool {
    text.lines().all(blank_line)
}

/// Whitespace, or the runner's `… N lines truncated` marker (dropped lines,
/// not output)
fn blank_line(line: &str) -> bool {
    line.trim().is_empty() || is_truncation_marker(line)
}

/// Resolve {files} placeholder in fix command
///
/// Replaces the `{files}` placeholder with a space-separated list of shell-quoted file paths.
/// If no files are provided and the command contains `{files}`, the placeholder
/// is removed and the result is trimmed.
///
/// # Examples
///
/// ```
/// use ci_tui::fix::resolve_fix_command;
///
/// let cmd = resolve_fix_command("cargo fmt -- {files}", &["src/main.rs", "src/lib.rs"]);
/// assert_eq!(cmd, "cargo fmt -- src/main.rs src/lib.rs");
/// ```
pub fn resolve_fix_command(command: &str, files: &[&str]) -> String {
    crate::utils::shell::expand_files(command, files)
}

/// Run fix `command` of the check `check_id` (`check`) via `executor`
/// (test-facing), the way TUI `x` runs one
/// ([`crate::runner::run_check_with_command_with_executor`]): the check's
/// compose `service`, its `env` over the global env (check wins) and its
/// `timeout` (the top-level default when it sets none) apply. Output is not
/// streamed; the result keeps the last `max_output_lines` lines of stdout and
/// of stderr. On expiry the fix is killed and the result is
/// [`CheckStatus::TimedOut`] with the reason as its stderr.
pub async fn run_fix_command_with_executor(
    command: &str,
    check_id: &str,
    check: &CheckDefinition,
    project_root: &Path,
    target: &ExecTarget,
    executor: &dyn CommandExecutor,
    max_output_lines: usize,
) -> CheckResult {
    crate::runner::execute_command_with_executor(
        check_id.to_string(),
        command,
        project_root,
        check.service.as_deref(),
        target,
        &check.env,
        executor,
        check.timeout,
        max_output_lines,
        &OutputSink::none(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        CheckDefinition, CheckTriggers, CiConfig, DockerConfig, FilePattern, GitConfig,
    };
    use crate::git::ChangedFiles;
    use indexmap::IndexMap;
    use std::collections::HashMap;

    /// Fix result of `fmt` with `status`, `stdout` / `stderr`, run 1.5s
    fn fix_result(status: CheckStatus, stdout: &str, stderr: &str) -> CheckResult {
        CheckResult {
            status,
            output: stdout.into(),
            error_output: stderr.into(),
            duration_ms: 1500,
            ..CheckResult::pending("fmt")
        }
    }

    /// [`format_fix_result`] without colour
    fn plain_fix_result(result: &CheckResult) -> String {
        let text = format_fix_result(result);
        crate::color::paint(&text, false).into_owned()
    }

    #[test]
    fn test_fix_result_has_ansi_only_with_color() {
        let passed = fix_result(CheckStatus::Passed, "", "");
        let failed = fix_result(CheckStatus::Failed, "", "boom");
        for result in [passed, failed] {
            let line = format_fix_result(&result);
            assert!(crate::color::paint(&line, true).contains("\x1b["));
            let plain = crate::color::paint(&line, false);
            assert!(!plain.contains("\x1b["), "got: {plain:?}");
            assert!(plain.contains("fmt"));
        }
    }

    /// guard: a passing fix prints only its `✓` line, whatever its output
    #[test]
    fn test_passed_fix_result_is_one_line() {
        let passed = fix_result(CheckStatus::Passed, "formatted 3 files", "note");
        assert_eq!(plain_fix_result(&passed), "  ✓ fmt 1.5s\n");
    }

    /// #315: a failed fix prints the `--simple` failed-check layout: status
    /// line, then a box with its stdout lines, then its stderr lines (red)
    #[rstest::rstest]
    #[case::stdout_only("diff in a.rs\ndiff in b.rs", "", "  diff in a.rs\n  diff in b.rs\n")]
    #[case::stderr_only("", "error: bad syntax", "  error: bad syntax\n")]
    #[case::both(
        "diff in a.rs",
        "error: bad syntax",
        "  diff in a.rs\n  error: bad syntax\n"
    )]
    fn test_failed_fix_result_shows_both_streams(
        #[case] stdout: &str,
        #[case] stderr: &str,
        #[case] body: &str,
    ) {
        let failed = fix_result(CheckStatus::Failed, stdout, stderr);
        assert_eq!(
            plain_fix_result(&failed),
            format!("  ✗ fmt failed 1.5s\n┌─ fmt ─┐\n{body}└───────┘\n")
        );
        let line = format_fix_result(&failed);
        assert!(line.starts_with("  \x1b[31m✗"), "red glyph: {line:?}");
        if !stderr.is_empty() {
            assert!(line.contains("\x1b[31merror: bad syntax"), "{line:?}");
        }
    }

    /// #315: a failure without any output (or only whitespace) says so,
    /// without an exit code
    #[rstest::rstest]
    #[case::empty("", "")]
    #[case::whitespace("\n", " \n")]
    fn test_failed_fix_result_without_output(#[case] stdout: &str, #[case] stderr: &str) {
        let text = plain_fix_result(&fix_result(CheckStatus::Failed, stdout, stderr));
        assert!(
            text.contains("\n  Fix command 'fmt' failed with no output\n"),
            "{text}"
        );
        assert!(!text.contains("None"), "{text}");
        assert!(!text.contains("exit code"), "{text}");
    }

    /// #379: the runner's `… N lines truncated` marker is not output:
    /// whitespace capped to its last line still gets the no-output note
    #[test]
    fn test_failed_fix_result_blank_after_output_cap() {
        let stdout = crate::runner::truncate_output("  \n \n".to_string(), 1);
        let text = plain_fix_result(&fix_result(CheckStatus::Failed, &stdout, ""));
        assert!(
            text.contains("\n  Fix command 'fmt' failed with no output\n"),
            "{text}"
        );
    }

    /// #379: fixes skipped after a fix stuck in `docker exec` are counted
    #[test]
    fn test_summary_line_counts_fixes_not_run() {
        let summary = FixSummary {
            fix_count: 2,
            pass_count: 1,
            fail_count: 1,
            not_run_count: 1,
            has_failures: true,
            ..FixSummary::default()
        };
        let line = format_summary(&summary);
        assert_eq!(
            crate::color::paint(&line, false),
            "✗ 1/2 fixes passed, 1 failed, 1 not run in 0s"
        );
    }

    /// #317: a timed-out fix reads `timed out`, the reason in its box
    #[test]
    fn test_timed_out_fix_result() {
        let timed_out = fix_result(CheckStatus::TimedOut, "", "timed out after 2s");
        assert_eq!(
            plain_fix_result(&timed_out),
            "  ✗ fmt timed out 1.5s\n┌─ fmt ─┐\n  timed out after 2s\n└───────┘\n"
        );
    }

    #[test]
    fn test_verify_result_lines() {
        let paint = |line: &str| crate::color::paint(line, false).into_owned();
        let passed = CheckResult {
            status: CheckStatus::Passed,
            ..CheckResult::pending("fmt")
        };
        assert!(
            paint(&format_verify_result(&passed, Severity::Ok)).starts_with("  ✓ fmt verified ")
        );

        let failed = CheckResult {
            status: CheckStatus::Failed,
            output: "diff in src/main.rs".into(),
            ..CheckResult::pending("fmt")
        };
        let text = paint(&format_verify_result(&failed, Severity::Error));
        assert!(text.starts_with("  ✗ fmt still failing "), "{text}");
        assert!(text.contains("diff in src/main.rs"), "output shown: {text}");
        let text = paint(&format_verify_result(&failed, Severity::Warning));
        assert!(
            text.starts_with("  ⚠ fmt still failing (allowed) "),
            "{text}"
        );
        assert!(text.contains("diff in src/main.rs"), "output shown: {text}");

        let line = paint(&format_unverified("fmt", "on-demand"));
        assert_eq!(line, "  ○ fmt not verified (on-demand)");
    }

    /// Colours per outcome: real failure red `✗`, allowed yellow `⚠`
    #[rstest::rstest]
    #[case::real(Severity::Error, "  \x1b[31m✗")]
    #[case::allowed(Severity::Warning, "  \x1b[33m⚠")]
    fn test_verify_result_failed_glyph(#[case] severity: Severity, #[case] head: &str) {
        let failed = CheckResult {
            status: CheckStatus::Failed,
            ..CheckResult::pending("fmt")
        };
        let line = format_verify_result(&failed, severity);
        assert!(line.starts_with(head), "{line:?}");
    }

    /// A verification the runner never ran: red `⊘ <id> not run` and the
    /// reason box, whatever the check's `allow_failure`
    #[rstest::rstest]
    #[case::error(Severity::Error)]
    #[case::allowed_check(Severity::Warning)]
    fn test_verify_result_not_run(#[case] severity: Severity) {
        let blocked = CheckResult::blocked("fmt", "Not run: the runner reported no result");
        let line = format_verify_result(&blocked, severity);
        let text = crate::color::paint(&line, false).into_owned();
        assert_eq!(text.lines().next(), Some("  ⊘ fmt not run"), "{text}");
        assert!(line.starts_with("  \x1b[31m⊘"), "{line:?}");
        assert!(
            text.contains("┌─ fmt ─┐\n  Not run: the runner reported no result"),
            "reason box: {text}"
        );
        assert!(line.contains("\x1b[31m┌─ fmt ─┐"), "red box: {line:?}");
    }

    #[rstest::rstest]
    #[case::no_verify(false, (0, 0, 0), false, "✓ All 2 fixes passed in 0s")]
    #[case::verified(true, (2, 0, 0), false, "✓ All 2 fixes passed, 2/2 verified in 0s")]
    #[case::unverified(true, (1, 0, 1), false, "✓ All 2 fixes passed, 1/1 verified, 1 not verified in 0s")]
    #[case::still_failing(true, (1, 1, 0), true, "✗ 2/2 fixes passed, 0 failed, 1/2 verified in 0s")]
    fn test_summary_line(
        #[case] verify: bool,
        #[case] (verify_pass_count, verify_fail_count, unverified_count): (usize, usize, usize),
        #[case] has_failures: bool,
        #[case] expected: &str,
    ) {
        let summary = FixSummary {
            fix_count: 2,
            pass_count: 2,
            verify,
            verify_pass_count,
            verify_fail_count,
            unverified_count,
            has_failures,
            ..FixSummary::default()
        };
        let line = format_summary(&summary);
        let line = crate::color::paint(&line, false);
        assert_eq!(line, expected);
    }

    #[test]
    fn test_summary_line_allowed_verify_failure_is_yellow_warning() {
        let summary = FixSummary {
            fix_count: 2,
            pass_count: 2,
            verify: true,
            verify_pass_count: 1,
            verify_warning_count: 1,
            ..FixSummary::default()
        };
        assert_eq!(
            format_summary(&summary),
            "\x1b[33mAll 2 fixes passed, 1/2 verified, 1 warning in 0s\x1b[0m"
        );
    }

    /// #325: no fix ran because the config has none, or `--only` /
    /// `--group` left out the ones it has
    #[rstest::rstest]
    #[case::config(false, "No fix commands in config.")]
    #[case::selection(true, "No fix commands in the selected checks.")]
    fn test_no_fix_message_without_fix_commands(
        #[case] filtered_out: bool,
        #[case] expected: &str,
    ) {
        assert_eq!(no_fix_message(0, filtered_out), expected);
    }

    /// #325: no fix ran because none of the checks with one matched a
    /// file for `{files}`; filtered or not, they are counted (singular for one)
    #[rstest::rstest]
    #[case::one(1, false, "1 check")]
    #[case::one_filtered(1, true, "1 check")]
    #[case::many(3, false, "3 checks")]
    #[case::many_filtered(2, true, "2 checks")]
    fn test_no_fix_message_none_matched(
        #[case] fix_checks: usize,
        #[case] filtered_out: bool,
        #[case] checks: &str,
    ) {
        assert_eq!(
            no_fix_message(fix_checks, filtered_out),
            format!(
                "No fix commands apply to the changed files \
                 ({checks} with a fix command, no eligible files for {{files}})."
            )
        );
    }

    fn cfg_with_pattern(key: &str, pattern: &str) -> CiConfig {
        let mut patterns = HashMap::new();
        patterns.insert(
            key.to_string(),
            FilePattern {
                pattern: pattern.to_string(),
                color: None,
            },
        );
        CiConfig::new(
            2,
            DockerConfig::compose_for_test(".", "app"),
            GitConfig {
                base_branch: "main".into(),
                fallback_branch: "HEAD~1".into(),
            },
            patterns,
            IndexMap::new(),
            Vec::new(),
        )
    }

    fn mk_check_with_triggers(triggers: Option<CheckTriggers>) -> CheckDefinition {
        CheckDefinition {
            name: "N".into(),
            command: "cmd".into(),
            service: None,
            fix_command: Some("fix {files}".into()),
            triggers,
            on_demand: false,
            allow_failure: false,
            env: HashMap::new(),
            timeout: None,
            error_pattern: None,
        }
    }

    fn changed(files: &[&str]) -> ChangedFiles {
        ChangedFiles {
            files: files.iter().map(|s| s.to_string()).collect(),
            base_ref: "main".into(),
            ..Default::default()
        }
    }

    mod resolve_matching_files_tests {
        use super::*;

        /// guard: deletions never reach a fix command; matched only by
        /// deletions, a `{files}` fix has nothing to run (no preflight)
        #[test]
        fn deletions_never_reach_fix_commands() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                ..Default::default()
            }));
            let deleted = |files: &[&str]| ChangedFiles {
                deleted: vec!["src/gone.rs".into()],
                ..changed(files)
            };
            let fix = resolve_check_fix(&cfg, &check, &deleted(&["src/a.rs"]));
            assert_eq!(fix.as_deref(), Some("fix src/a.rs"));
            assert_eq!(resolve_check_fix(&cfg, &check, &deleted(&[])), None);
        }

        #[test]
        fn no_triggers_returns_all_files() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(None);
            let cf = changed(&["src/main.rs", "README.md"]);
            let files = resolve_matching_files(&cfg, &check, &cf);
            assert_eq!(files, vec!["src/main.rs", "README.md"]);
        }

        #[test]
        fn triggers_present_but_no_file_pattern_returns_all_files() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers::default()));
            let cf = changed(&["src/main.rs", "README.md"]);
            let files = resolve_matching_files(&cfg, &check, &cf);
            assert_eq!(files, vec!["src/main.rs", "README.md"]);
        }

        #[test]
        fn file_pattern_filters_changed_files() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                ..Default::default()
            }));
            let cf = changed(&["src/main.rs", "README.md", "lib/a.rs"]);
            let files = resolve_matching_files(&cfg, &check, &cf);
            assert_eq!(files, vec!["src/main.rs", "lib/a.rs"]);
        }

        #[test]
        fn unknown_file_pattern_key_returns_empty() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("nonexistent".into()),
                ..Default::default()
            }));
            let cf = changed(&["src/main.rs"]);
            let files = resolve_matching_files(&cfg, &check, &cf);
            assert!(files.is_empty());
        }

        #[test]
        fn files_filter_drops_non_matching_files() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let filter = Some(regex::Regex::new(r"_test\.rs$").unwrap());
            let with_pattern = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                files_filter: filter.clone(),
                ..Default::default()
            }));
            let without_pattern = mk_check_with_triggers(Some(CheckTriggers {
                files_filter: filter,
                ..Default::default()
            }));
            let cf = changed(&["tests/a_test.rs", "tests/fixtures/case.rs", "README.md"]);
            for check in [&with_pattern, &without_pattern] {
                let files = resolve_matching_files(&cfg, check, &cf);
                assert_eq!(files, vec!["tests/a_test.rs"]);
            }
        }
    }

    mod resolve_check_fix_tests {
        use super::*;

        #[test]
        fn returns_none_when_no_fix_command() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let mut check = mk_check_with_triggers(None);
            check.fix_command = None;
            let cf = changed(&["src/main.rs"]);
            assert!(resolve_check_fix(&cfg, &check, &cf).is_none());
        }

        #[test]
        fn returns_none_when_no_files_match_and_command_uses_files_placeholder() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                ..Default::default()
            }));
            let cf = changed(&["README.md"]);
            assert!(resolve_check_fix(&cfg, &check, &cf).is_none());
        }

        #[test]
        fn returns_none_when_files_filter_drops_every_match() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                files_filter: Some(regex::Regex::new(r"_test\.rs$").unwrap()),
                ..Default::default()
            }));
            let cf = changed(&["tests/fixtures/case.rs"]);
            assert!(resolve_check_fix(&cfg, &check, &cf).is_none());
        }

        #[test]
        fn returns_resolved_command_when_files_match() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                ..Default::default()
            }));
            let cf = changed(&["src/main.rs", "README.md"]);
            let out = resolve_check_fix(&cfg, &check, &cf).unwrap();
            assert_eq!(out, "fix src/main.rs");
        }

        #[test]
        fn runs_when_command_has_no_files_placeholder_even_with_no_matches() {
            let cfg = cfg_with_pattern("rust", r"\.rs$");
            let mut check = mk_check_with_triggers(Some(CheckTriggers {
                file_pattern: Some("rust".into()),
                ..Default::default()
            }));
            check.fix_command = Some("fmt-all".into());
            let cf = changed(&["README.md"]);
            let out = resolve_check_fix(&cfg, &check, &cf).unwrap();
            assert_eq!(out, "fmt-all");
        }
    }
}
