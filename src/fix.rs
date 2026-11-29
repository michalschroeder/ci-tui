//! Fix mode for running auto-fix commands on changed files.
//!
//! This module provides functionality to run fix commands (like `cargo fmt`,
//! `php-cs-fixer`, etc.) on files that have changed. It iterates through all
//! checks with `fix_command` defined and executes them.
//!
//! # Usage
//!
//! Invoked via `--fix` CLI flag. Runs fix commands sequentially and reports
//! success/failure for each. Once all fixes ran, the checks of passing fixes
//! are verified by re-running them (unless `--no-verify`): only checks the
//! run selected (not on-demand / skipped), through [`CheckRunner`] like a
//! normal run (group order, pre-commands, parallel limits).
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
use crate::config::CiConfig;
use crate::git::ChangedFiles;
use crate::report;
use crate::runner::{
    CachingExecutor, CheckResult, CheckRunner, CheckStatus, CommandExecutor, ExecTarget,
    PreCommandOutcome, RunnerEvent,
};
use crate::utils::time;
use anyhow::Result;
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
    summary.verify = verify.is_some();

    let mut fixed = Vec::new();
    for (group_name, group_config) in config.groups() {
        run_group_fixes(&ctx, group_name, group_config, summary, &mut fixed).await?;
    }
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
    if summary.has_failures {
        format!(
            "\x1b[31m✗ {}/{} fixes passed, {} failed{verified} in {elapsed}\x1b[0m",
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
    check: &crate::config::CheckDefinition,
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

        cprintln!(
            "  \x1b[33m●\x1b[0m {} \x1b[90m(running fix...)\x1b[0m",
            check_id
        )?;

        let result = run_fix_command_with_executor(
            &resolved_command,
            check_id,
            ctx.project_root,
            target,
            check.service.as_deref(),
            ctx.executor,
        )
        .await;

        let success = result.is_ok();
        summary.fix_count += 1;
        summary.pass_count += usize::from(success);
        summary.fail_count += usize::from(!success);
        summary.has_failures |= !success;
        if success {
            fixed.push(check_id.clone());
        }
        cprintln!("{}", format_fix_result(check_id, &result))?;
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
    check: &'a crate::config::CheckDefinition,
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

/// Colored status line(s) for a fix result: green check and duration, or
/// red X plus the error
fn format_fix_result(check_id: &str, result: &Result<u64>) -> String {
    match result {
        Ok(duration_ms) => format!(
            "  \x1b[32m✓\x1b[0m {} \x1b[90m{}\x1b[0m",
            check_id,
            time::format(*duration_ms)
        ),
        Err(e) => format!(
            "  \x1b[31m✗\x1b[0m {} \x1b[90mfailed\x1b[0m\n  \x1b[31mError:\x1b[0m {}",
            check_id, e
        ),
    }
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

/// Select the error message for a failed Docker command.
///
/// Precedence: non-empty stderr > non-empty stdout > formatted fallback with exit code.
fn select_fix_error_message(
    stderr: &str,
    stdout: &str,
    check_id: &str,
    exit_code: Option<i32>,
) -> String {
    if !stderr.is_empty() {
        stderr.to_string()
    } else if !stdout.is_empty() {
        stdout.to_string()
    } else {
        format!(
            "Fix command '{}' failed with exit code {:?}",
            check_id, exit_code
        )
    }
}

/// Execute a fix command via the injected executor (test-facing).
///
/// Returns `Ok(duration_ms)` on success, or `Err(anyhow::Error)` with a message
/// selected by [`select_fix_error_message`]. Exit code is `None` at this boundary —
/// `CommandOutput` only carries a boolean success flag.
pub async fn run_fix_command_with_executor(
    command: &str,
    check_id: &str,
    project_root: &Path,
    target: &ExecTarget,
    check_service: Option<&str>,
    executor: &dyn crate::runner::CommandExecutor,
) -> Result<u64> {
    let start = Instant::now();

    let full_cmd =
        target.build_command(check_service, target.env(), command, project_root, executor);
    let output = crate::runner::execute_built(
        executor,
        &full_cmd,
        project_root,
        &crate::runner::OutputSink::none(),
    )
    .await;
    let duration_ms = start.elapsed().as_millis() as u64;

    if !output.success {
        let error_msg = select_fix_error_message(&output.stderr, &output.stdout, check_id, None);
        anyhow::bail!("{}", error_msg);
    }

    Ok(duration_ms)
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

    #[test]
    fn test_fix_result_has_ansi_only_with_color() {
        for result in [Ok(1500), Err(anyhow::anyhow!("boom"))] {
            let line = format_fix_result("fmt", &result);
            assert!(crate::color::paint(&line, true).contains("\x1b["));
            let plain = crate::color::paint(&line, false);
            assert!(!plain.contains("\x1b["), "got: {plain:?}");
            assert!(plain.contains("fmt"));
        }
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

    mod select_fix_error_message {
        use super::*;

        #[test]
        fn stderr_preferred_over_stdout() {
            let msg = select_fix_error_message("bad things", "also things", "fmt", Some(1));
            assert_eq!(msg, "bad things");
        }

        #[test]
        fn stdout_used_when_stderr_empty() {
            let msg = select_fix_error_message("", "stdout-only", "fmt", Some(1));
            assert_eq!(msg, "stdout-only");
        }

        #[test]
        fn fallback_when_both_streams_empty() {
            let msg = select_fix_error_message("", "", "clippy", Some(42));
            assert_eq!(msg, "Fix command 'clippy' failed with exit code Some(42)");
        }

        #[test]
        fn fallback_uses_none_when_exit_code_missing() {
            let msg = select_fix_error_message("", "", "test", None);
            assert_eq!(msg, "Fix command 'test' failed with exit code None");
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

    mod env_tests {
        use super::*;
        use crate::runner::{CommandOutput, MockCommandExecutor};

        #[tokio::test]
        async fn fix_command_includes_global_env() {
            let mut docker = cfg_with_pattern("rust", r"\.rs$").docker().unwrap().clone();
            docker.env.insert("APP_ENV".into(), "ci".into());
            let target = ExecTarget::Docker(docker);
            let mut mock = MockCommandExecutor::new();
            mock.expect_running_container()
                .returning(|_, _, _| Some("cid".into()));
            mock.expect_execute()
                .withf(|cmd, _, _| cmd.contains("-e 'APP_ENV=ci'"))
                .times(1)
                .returning(|_, _, _| CommandOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            let res =
                run_fix_command_with_executor("fmt", "fmt", Path::new("."), &target, None, &mock)
                    .await;
            assert!(res.is_ok());
        }
    }
}
