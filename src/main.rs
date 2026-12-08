use anyhow::Result;
use ci_tui::cli::{filter_error, missing_config_error, run_config, Cli, Command, RunConfig};
use ci_tui::exit;
use ci_tui::runner::ExecTarget;
use ci_tui::{
    cache, checks, color, commands, config, filter, fix, git, list, preflight, report, schema,
    simple, ui,
};
use std::io::IsTerminal;

/// `eprintln!` that never panics: a failed stderr write (closed pipe, full
/// disk) is ignored, there is nowhere left to report it
macro_rules! stderr_line {
    ($($arg:tt)*) => {
        color::write_stderr(&format!("{}\n", format_args!($($arg)*)))
    };
}

fn git_detect_changes_or_exit(
    exec_root: &std::path::Path,
    git_config: &ci_tui::config::GitConfig,
    base_override: Option<&str>,
    staged: bool,
) -> git::ChangedFiles {
    let result = match (staged, base_override) {
        (true, _) => git::get_staged_files(exec_root),
        (false, Some(base_ref)) => git::get_changed_files(exec_root, base_ref),
        (false, None) => git::detect_changes(exec_root, git_config),
    };
    result.unwrap_or_else(|e| {
        stderr_line!("Error: {e:#}");
        // Any other git error says what is wrong; a hint would blame the base ref
        if e.is::<git::BaseRefNotFound>() {
            stderr_line!("\n{}", base_ref_hint(base_override));
        }
        std::process::exit(exit::ENV_ERROR);
    })
}

/// What to do about a base ref that does not exist
fn base_ref_hint(base_override: Option<&str>) -> String {
    match base_override {
        Some(base_ref) => format!(
            "Check that `{base_ref}` exists locally (tags / remote branches may need `git fetch`)."
        ),
        None => "No base ref could be resolved against the current repository. \
            Set `git.base_branch` in the config to your default branch, or pass \
            `--base <ref>`; `--files <paths...>` bypasses git."
            .to_string(),
    }
}

/// Changed files minus `ignore_patterns`, relative to `exec_root` (where
/// checks run): from --files, the git index (--staged) or git detection.
/// Git lists only files under `exec_root` (docker mode: the project dir;
/// local mode: the repo root, so the whole repo). `--files` (cwd-relative)
/// are resolved against it by [`git::resolve_cli_files`]; plus its warnings.
/// Err (exit 2) when no `--files` path is inside `exec_root`.
fn changed_files(
    cli: &Cli,
    config: &config::CiConfig,
    cwd: &std::path::Path,
    exec_root: &std::path::Path,
) -> Result<(git::ChangedFiles, Vec<String>)> {
    let (mut changed_files, warnings) = if cli.files.is_empty() {
        let base = cli.base.as_deref();
        let detected = git_detect_changes_or_exit(exec_root, &config.git, base, cli.staged);
        (detected, Vec::new())
    } else {
        cli_files(&cli.files, cwd, exec_root)?
    };
    changed_files.apply_ignore_patterns(config.compiled_ignore_patterns());
    if let Some(output) = &cli.output {
        let report = report_paths(output, cwd, exec_root, &changed_files);
        changed_files.exclude(&report);
    }
    Ok((changed_files, warnings))
}

/// Names of the `--output` file relative to `exec_root`: the path as given
/// (when inside it) and every changed file that is the report itself (same
/// device and inode: its symlink target, a hard link). It was truncated at
/// start, so it would otherwise be a change selecting checks.
fn report_paths(
    output: &std::path::Path,
    cwd: &std::path::Path,
    exec_root: &std::path::Path,
    changed: &git::ChangedFiles,
) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut paths = git::resolve_cli_files(cwd, exec_root, &[output.to_path_buf()]).files;
    if let Ok(report) = std::fs::metadata(cwd.join(output)) {
        let is_report = |path: &&String| {
            std::fs::symlink_metadata(exec_root.join(path))
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == (report.dev(), report.ino()))
        };
        paths.extend(changed.files.iter().filter(is_report).cloned());
    }
    paths
}

/// `--files` resolved against `exec_root`, plus warnings about dropped /
/// missing paths. None inside it: the warnings go to stderr (the error
/// stops every mode before it could show them) and Err (exit 2).
fn cli_files(
    paths: &[std::path::PathBuf],
    cwd: &std::path::Path,
    exec_root: &std::path::Path,
) -> Result<(git::ChangedFiles, Vec<String>)> {
    let git::CliFiles { files, warnings } = git::resolve_cli_files(cwd, exec_root, paths);
    if files.is_empty() {
        print_warnings(&warnings);
        let root = exec_root.display();
        let e = anyhow::anyhow!("no --files path is inside the project ({root})");
        return Err(exit::ConfigError(e).into());
    }
    let base_ref = git::CLI_FILES_BASE_REF.to_string();
    let changed = git::ChangedFiles {
        files,
        base_ref,
        ..Default::default()
    };
    Ok((changed, warnings))
}

/// Console modes' non-fatal warnings, on stderr (stdout stays the output)
fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        stderr_line!("Warning: {warning}");
    }
}

/// Local-mode execution root: the git repo root, or `cwd` (with a warning)
/// when it cannot be resolved (e.g. `--files` outside a repo).
fn local_exec_root(cwd: &std::path::Path) -> std::path::PathBuf {
    git::repo_root(cwd).unwrap_or_else(|e| {
        stderr_line!("Warning: {e:#}; running checks from the current directory");
        cwd.to_path_buf()
    })
}

/// Print `text` to stdout as is, never panicking: a closed pipe (`ci-tui
/// schema | head`) is not an error, any other write error is (exit 3)
fn print_stdout(text: &str) -> Result<()> {
    Ok(color::closed_pipe_ok(color::write_stdout(text))?)
}

/// Run `init` / `validate` / `schema` and print the outcome.
fn run_subcommand(command: Command, config: Option<std::path::PathBuf>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let Some(path) = command.config_path(config, &cwd) else {
        return print_stdout(&schema::generate());
    };
    if let Command::Init { .. } = command {
        // The repo the config lands in, not the one `init` runs from
        let config_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        let base_branch = commands::detect_base_branch(config_dir.unwrap_or(&cwd));
        commands::init(&path, &base_branch)?;
        let path = path.display();
        print_stdout(&format!(
            "Wrote {path} (git.base_branch: {base_branch})\n\
            Edit the checks section, then run: ci-tui --config {path}\n"
        ))
    } else {
        print_warnings(&commands::validate(&path)?);
        print_stdout(&format!("OK: {} is valid\n", path.display()))
    }
}

fn main() {
    // The runtime is dropped at the end of this statement, before exiting:
    // that drops every still-running command future, whose guards kill its
    // process group / `docker run` container (quit, Ctrl-C).
    let result = tokio::runtime::Runtime::new()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(run()));
    let code = result.unwrap_or_else(|e| {
        stderr_line!("Error: {e:?}");
        exit::code_for(&e)
    });
    if code != exit::SUCCESS {
        std::process::exit(code);
    }
}

/// Run `fut`, or stop at Ctrl-C. Commands run in their own process group,
/// so the terminal's SIGINT no longer reaches them: dropping `fut` (and then
/// the runtime) kills them instead.
async fn interruptible(fut: impl std::future::Future<Output = Result<i32>>) -> Result<i32> {
    tokio::select! {
        result = fut => result,
        _ = tokio::signal::ctrl_c() => {
            stderr_line!("\nInterrupted");
            Ok(exit::INTERRUPTED)
        }
    }
}

/// Set the console color switches and install color-eyre for better panic
/// reports (errors are ignored if it fails), without ANSI escapes when
/// stderr color is off ([`color::panic_hook`])
fn init_color(colors: color::ConsoleColor) {
    color::set_enabled(colors);
    let _ = color::panic_hook(colors).install();
}

/// Process exit code of the whole run
async fn run() -> Result<i32> {
    let cli = Cli::parse_checked();
    // Probed once: the `--watch` check and the run mode below must agree
    let stdout_tty = std::io::stdout().is_terminal();
    let colors = cli.color(stdout_tty);
    init_color(colors);
    // `--watch` needs the TUI: a usage error before any config is read, like
    // the flag conflicts clap reports
    if let Some(e) = cli.terminal_error(stdout_tty, colors.stderr) {
        e.exit();
    }

    if let Some(command) = cli.command {
        return run_subcommand(command, cli.config).map(|()| exit::SUCCESS);
    }
    let report = report::ReportOptions::new(cli.format, cli.output.clone())?;

    // Project root: the discovered config's dir (as if launched there), cwd
    // with --config. Enforced here, not via clap `required`: clap forbids
    // required global args.
    let cwd = std::env::current_dir()?;
    let Some(RunConfig {
        path: config_path,
        root: project_root,
    }) = run_config(cli.config.clone(), &cwd)
    else {
        missing_config_error().exit();
    };

    // Simple mode if stdout is not a terminal; a json / junit report implies it
    let simple_mode = cli.simple || report.writes_report() || !stdout_tty;
    // Console modes print notices and warnings on stderr, the TUI in-app
    let console = cli.list || cli.fix || simple_mode;

    // Load configuration (plus `ci-tui.local.yaml` overrides). Its warnings
    // name every group (taken before narrowing); console modes print them
    // now, before anything that can fail (git, `--files`)
    let mut config = config::load_config(&config_path)?;
    let mut warnings = config.host_pre_command_warnings();
    if console {
        print_warnings(&warnings);
        warnings.clear();
    }

    // --only / --group: narrow the config so every mode sees the same subset.
    // Unknown ids are a usage error (exit 2), like other bad flag values.
    let had_fixes = fix::count_fix_checks(&config) > 0;
    if let Err(e) = filter::apply(&mut config, &cli.only, &cli.groups) {
        filter_error(e).exit();
    }
    // --jobs / --notify override the config's (and local overrides') values
    cli.override_config(&mut config);

    // Say checks were excluded: console modes on stderr (keeps --list stdout
    // clean), the TUI in its header.
    let filter_notice = filter::describe(&cli.only, &cli.groups);
    if let Some(notice) = filter_notice.as_ref().filter(|_| console) {
        stderr_line!("{notice}");
    }

    // Local mode runs commands from the repo root so repo-relative {files}
    // resolve from any subdirectory. Docker mode keeps the project root
    // (compose project dir): git lists only files under it, relative to it,
    // so they resolve under the container WORKDIR mapped to it.
    let exec_root = match config.runner {
        ExecTarget::Local(_) => local_exec_root(&project_root),
        ExecTarget::Docker(_) => project_root.clone(),
    };
    let (changed_files, files_warnings) = changed_files(&cli, &config, &cwd, &exec_root)?;
    // Console modes print `--files` warnings now (a failing Docker preflight
    // must not hide them), the TUI shows them in-app, after the config's
    match console {
        true => print_warnings(&files_warnings),
        false => warnings.extend(files_warnings),
    }

    // Result cache: skips checks unchanged since their last pass (keys read
    // the files under `exec_root`, where all their paths resolve; disabled
    // outside a git repo). Fix mode only runs fix commands.
    let cache = match cli.fix {
        true => cache::ResultCache::disabled(),
        false => cache::ResultCache::open(&project_root, !cli.no_cache),
    };

    // Dry run: explain check selection, execute nothing
    if cli.list {
        let explained = list::explain_checks_cached(&config, &changed_files, &exec_root, &cache);
        let base = cli.base.as_deref();
        print_stdout(&list::render(&config, &changed_files, base, &explained))?;
        return Ok(exit::SUCCESS);
    }

    // Determine which checks to run, keyed for the cache (fix mode reuses it
    // only for the probe)
    let selected = checks::select_checks(&config, &changed_files, &exec_root, cache.keys_checks());
    let checks_to_run = selected.checks;

    // Docker preflight, fatal (exit 3) if commands would run in docker mode
    // but no container can start (daemon down, blank `volume_mount` section,
    // compose probe failed, unknown service): on-demand checks only run on
    // request, fix mode runs its own commands, cached checks only in the TUI
    // ('r'). Non-fatal warnings
    // (failed test discovery, then Docker ones): console modes print now,
    // the TUI shows them in-app.
    let runs = |c: &&checks::CheckToRun| !(c.is_on_demand() || simple_mode && cache.is_fresh(c));
    let docker_needed = match cli.fix {
        true => fix::has_fixes(&config, &changed_files),
        false => checks_to_run.iter().any(|c| runs(&c)),
    };
    let files = &changed_files.files;
    let preflight = preflight::run(&config, docker_needed, &exec_root, &checks_to_run, files);
    let later_warnings = [selected.warnings, preflight.await?].concat();
    match console {
        true => print_warnings(&later_warnings),
        false => warnings.extend(later_warnings),
    }

    // Run fix mode if requested; passing fixes are verified against the
    // selected checks (a filter that left out every fix command changes the
    // no-fix message)
    if cli.fix {
        let verify = (!cli.no_verify).then_some(checks_to_run);
        let filtered_out = had_fixes && fix::count_fix_checks(&config) == 0;
        let fix = fix::run(config, changed_files, exec_root, verify, filtered_out);
        return interruptible(fix).await;
    }

    if simple_mode {
        // Run in simple console mode
        interruptible(simple::run(
            config,
            changed_files,
            checks_to_run,
            exec_root,
            cache,
            report,
        ))
        .await
    } else {
        // Run the TUI
        let options = ui::TuiOptions::new(&cli, &config, filter_notice, cache);
        ui::run(
            config,
            changed_files,
            checks_to_run,
            project_root,
            exec_root,
            warnings,
            options,
        )
        .await
    }
}
