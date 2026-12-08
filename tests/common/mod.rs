//! Shared test utilities and mock helpers

// Test code: nesting limit targets production code (see src/lib.rs)
#![allow(clippy::excessive_nesting)]

pub mod configs;

use ci_tui::checks::{CheckFiles, CheckToRun};
use ci_tui::config::{CheckDefinition, CiConfig, DockerConfig, DockerMode, ImageConfig};
use ci_tui::git::ChangedFiles;
use ci_tui::runner::CheckStatus;
use ci_tui::ui::app::App;

// Re-export types used by runner tests
#[allow(unused_imports)]
pub use ci_tui::runner::{CommandOutput, MockCommandExecutor};

/// Git env vars set by hooks (e.g. pre-commit) that would redirect a nested
/// git to the outer repo's index / dir instead of the test's tempdir repo.
#[allow(dead_code)]
pub const OUTER_GIT_ENV: [&str; 4] = ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE", "GIT_PREFIX"];

/// Running inside a git hook ([`OUTER_GIT_ENV`] set): in-process git would
/// see the outer repo instead of the test's tempdir repo, so such tests skip
#[allow(dead_code)]
pub fn in_git_hook() -> bool {
    let set = OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some());
    if set {
        eprintln!("skipped: outer git env set (running inside a git hook)");
    }
    set
}

/// `Command` for `program` with [`OUTER_GIT_ENV`] cleared.
#[allow(dead_code)]
pub fn isolated_git_command(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    for var in OUTER_GIT_ENV {
        cmd.env_remove(var);
    }
    cmd
}

/// Loads `yaml` from a config file through the real loader
#[allow(dead_code)]
pub fn load(yaml: &str) -> anyhow::Result<CiConfig> {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("ci-tui.yaml");
    std::fs::write(&path, yaml).unwrap();
    ci_tui::config::load_config(&path)
}

/// Every event sent on `rx` until all senders are dropped
#[allow(dead_code)]
pub async fn collect_events(
    mut rx: tokio::sync::mpsc::Receiver<ci_tui::runner::RunnerEvent>,
) -> Vec<ci_tui::runner::RunnerEvent> {
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    events
}

/// Await `run` (a `CheckRunner::run_checks` sending into `rx`'s channel)
/// while taking its events, as a real receiver does: the runner starts
/// each group after the first only once the events so far were taken.
/// Every event, in order.
#[allow(dead_code)]
pub async fn run_collecting(
    run: impl std::future::Future<Output = anyhow::Result<()>>,
    rx: tokio::sync::mpsc::Receiver<ci_tui::runner::RunnerEvent>,
) -> Vec<ci_tui::runner::RunnerEvent> {
    let (result, events) = tokio::join!(run, collect_events(rx));
    result.unwrap();
    events
}

/// Reason of the `PreCommandSkipped` event for pre-command `pre`, if any
#[allow(dead_code)]
pub fn skipped_reason(events: &[ci_tui::runner::RunnerEvent], pre: &str) -> Option<String> {
    use ci_tui::runner::RunnerEvent;
    events.iter().find_map(|e| match e {
        RunnerEvent::PreCommandSkipped { name, reason, .. } if name == pre => Some(reason.clone()),
        _ => None,
    })
}

/// `(status, not_run, output)` of `result`; output only when not run (the
/// reason)
#[allow(dead_code)]
pub fn outcome(result: &ci_tui::runner::CheckResult) -> (CheckStatus, bool, String) {
    let output = if result.not_run {
        &result.output[..]
    } else {
        ""
    };
    (result.status.clone(), result.not_run, output.to_string())
}

/// [`outcome`] of each `CheckFinished` event for `id`
#[allow(dead_code)]
pub fn finished(
    events: &[ci_tui::runner::RunnerEvent],
    id: &str,
) -> Vec<(CheckStatus, bool, String)> {
    use ci_tui::runner::RunnerEvent;
    let results = events.iter().filter_map(|e| match e {
        RunnerEvent::CheckFinished { result } if result.check_id == id => Some(result),
        _ => None,
    });
    results.map(outcome).collect()
}

/// `(id, status, not_run, output)` of each result (see [`outcome`])
#[allow(dead_code)]
pub fn outcomes(
    results: &[ci_tui::runner::CheckResult],
) -> Vec<(String, CheckStatus, bool, String)> {
    let with_id = |r: &ci_tui::runner::CheckResult| {
        let (status, not_run, output) = outcome(r);
        (r.check_id.clone(), status, not_run, output)
    };
    results.iter().map(with_id).collect()
}

/// Every check `config` selects for changed file `a.txt` in `dir`
#[allow(dead_code)]
pub fn select_for_a_txt(config: &CiConfig, dir: &std::path::Path) -> Vec<CheckToRun> {
    let changed = ChangedFiles {
        files: vec!["a.txt".into()],
        base_ref: "main".into(),
        ..Default::default()
    };
    ci_tui::checks::determine_checks(config, &changed, dir)
}

/// Text commands appended to `log` in `dir` (see [`configs::logged`])
#[allow(dead_code)]
pub fn log(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join("log")).unwrap_or_default()
}

/// Lines of [`log`]
#[allow(dead_code)]
pub fn log_lines(dir: &std::path::Path) -> Vec<String> {
    log(dir).lines().map(str::to_owned).collect()
}

/// `simple::run_with_executor` (real commands) of [`select_for_a_txt`] in a
/// fresh dir; the results and the dir's [`log_lines`]
#[allow(dead_code)]
pub async fn run_simple(config: CiConfig) -> (Vec<ci_tui::runner::CheckResult>, Vec<String>) {
    let tmp = tempfile::TempDir::new().unwrap();
    let checks = select_for_a_txt(&config, tmp.path());
    let executor = std::sync::Arc::new(ci_tui::runner::RealCommandExecutor);
    let root = tmp.path().to_path_buf();
    let results = ci_tui::simple::run_with_executor(config, checks, root, executor)
        .await
        .unwrap();
    (results, log_lines(tmp.path()))
}

/// Assert the process exit code, showing stdout / stderr on mismatch.
#[allow(dead_code)]
pub fn assert_code(out: &std::process::Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Process stdout as text
#[allow(dead_code)]
pub fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Stderr of a finished process as text
#[allow(dead_code)]
pub fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// NUL-terminated strings of `bytes` (an `env -0` dump, a printed argv)
#[allow(dead_code)]
pub fn split_nul(bytes: Vec<u8>) -> Vec<String> {
    let text = String::from_utf8(bytes).unwrap();
    text.split_terminator('\0').map(str::to_owned).collect()
}

/// Arguments `docker` gets when `sh` runs `command` in `dir`: `docker` is a
/// shell function printing them NUL-terminated (no real docker)
#[allow(dead_code)]
pub fn docker_argv(command: &str, dir: &std::path::Path) -> Vec<String> {
    let script = format!("docker() {{ printf '%s\\0' \"$@\"; }}\n{command}");
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{command}: {}", stderr(&out));
    split_nul(out.stdout)
}

/// Assert no injected `touch` created a `pwned-*` file in `dir`
#[allow(dead_code)]
pub fn assert_nothing_ran(dir: &std::path::Path) {
    let pwned: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("pwned"))
        .collect();
    assert!(pwned.is_empty(), "injected commands ran: {pwned:?}");
}

/// Run the ci-tui binary in `dir` with [`OUTER_GIT_ENV`] cleared and git
/// discovery capped at `dir`, so a run never resolves to an enclosing repo
/// (e.g. local mode's repo root when the tempdir sits in a work tree).
#[allow(dead_code)]
pub fn run_ci_tui(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    run_ci_tui_env(dir, args, &[])
}

/// [`run_ci_tui`] with `env` set; `GITHUB_ACTIONS` is cleared unless given,
/// so output does not depend on running under GitHub Actions.
#[allow(dead_code)]
pub fn run_ci_tui_env(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    ci_tui_command(dir)
        .envs(env.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

/// `Command` for the ci-tui binary in `dir`, as [`run_ci_tui`] runs it
/// ([`OUTER_GIT_ENV`] and `GITHUB_ACTIONS` cleared, git discovery capped at
/// `dir`), for callers that set up stdio themselves
#[allow(dead_code)]
pub fn ci_tui_command(dir: &std::path::Path) -> std::process::Command {
    command_in(env!("CARGO_BIN_EXE_ci-tui"), dir)
}

/// `Command` for `program` in `dir` with the environment [`ci_tui_command`]
/// gives ci-tui (e.g. `script` wrapping it in a pseudo-terminal)
#[allow(dead_code)]
pub fn command_in(program: &str, dir: &std::path::Path) -> std::process::Command {
    let mut cmd = isolated_git_command(program);
    cmd.current_dir(dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env_remove("GITHUB_ACTIONS");
    cmd
}

/// Poll `done` every 20 ms until it holds (true) or `timeout` passes
/// (false). Blocks the thread: not for a test whose runtime must keep
/// running meanwhile.
#[allow(dead_code)]
pub fn wait_until(timeout: std::time::Duration, done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() {
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    true
}

/// Process `pid` is gone, or a zombie / dead (killed, not yet reaped: in a
/// container without an init nobody may reap it). Linux (`/proc`).
#[allow(dead_code)]
pub fn is_dead(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
    }
}

/// [`run_ci_tui_env`] in `<tmp>/repo/<dir>` with git discovery capped at
/// `<tmp>` (so a repo at `<tmp>/repo` is found from its subdirs)
#[allow(dead_code)]
pub fn run_in(
    tmp: &tempfile::TempDir,
    dir: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    let ceiling = [("GIT_CEILING_DIRECTORIES", tmp.path().to_str().unwrap())];
    let cwd = tmp.path().join("repo").join(dir);
    run_ci_tui_env(&cwd, args, &[&ceiling[..], env].concat())
}

/// `--list` stdout of a run in `<tmp>/repo/<cwd>` (see [`run_in`]),
/// asserting exit 0
#[allow(dead_code)]
pub fn list(tmp: &tempfile::TempDir, cwd: &str, extra: &[&str], env: &[(&str, &str)]) -> String {
    let out = run_in(tmp, cwd, &[&["--list"], extra].concat(), env);
    assert_code(&out, ci_tui::exit::SUCCESS);
    stdout(&out)
}

/// The `--list` block naming `files` as the changed files
#[allow(dead_code)]
pub fn changed_block(files: &[&str]) -> String {
    let lines: String = files.iter().map(|f| format!("  {f}\n")).collect();
    format!("Changed files ({}):\n{lines}", files.len())
}

/// Assert `--list` stdout names exactly `files` as the changed files
#[allow(dead_code)]
pub fn assert_changed(stdout: &str, files: &[&str]) {
    assert!(stdout.contains(&changed_block(files)), "{stdout}");
}

/// Tempdir with `ci-tui.yaml` = `config` and `a.rs`; a git repo if `git_init`
#[allow(dead_code)]
pub fn project(config: &str, git_init: bool) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    if git_init {
        git(tmp.path(), &["init", "-q"]);
    }
    write(tmp.path(), "ci-tui.yaml", config);
    write(tmp.path(), "a.rs", "fn a() {}\n");
    tmp
}

/// Write `content` to `path` under `dir`, creating parent dirs
#[allow(dead_code)]
pub fn write(dir: &std::path::Path, path: &str, content: &str) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// Write a file at `path` under `dir` that cannot be read (mode 000); false
/// when it still can (running as root), so the caller skips its test
#[allow(dead_code)]
pub fn write_unreadable(dir: &std::path::Path, path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    write(dir, path, "locked");
    let path = dir.join(path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::read(path).is_err()
}

/// `--simple` run in `dir` on `--files` (default `a.rs`) plus `extra` args
#[allow(dead_code)]
pub fn simple_run(dir: &std::path::Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["--simple"];
    if !extra.contains(&"--files") {
        args.extend(["--files", "a.rs"]);
    }
    args.extend(extra);
    run_ci_tui(dir, &args)
}

/// Tempdir holding `ci-tui.yaml` = `config`; runs the binary in it with
/// `args` (see [`run_ci_tui`])
#[allow(dead_code)]
pub fn run_config(config: &str, args: &[&str]) -> (tempfile::TempDir, std::process::Output) {
    run_config_env(config, args, &[])
}

/// [`run_config`] with `env` set (see [`run_ci_tui_env`])
#[allow(dead_code)]
pub fn run_config_env(
    config: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> (tempfile::TempDir, std::process::Output) {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("ci-tui.yaml"), config).unwrap();
    let out = run_ci_tui_env(tmp.path(), args, env);
    (tmp, out)
}

/// Run `git args` in `dir` against the real git binary, panicking on failure.
#[allow(dead_code)]
pub fn git(dir: &std::path::Path, args: &[&str]) {
    let status = isolated_git_command("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git must be installed");
    assert!(status.success(), "git {args:?} failed");
}

/// `git commit` of what is staged in `dir`, with a throwaway identity
#[allow(dead_code)]
pub fn commit(dir: &std::path::Path, message: &str) {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
    git(
        dir,
        &[&identity[..], &["commit", "-q", "-m", message]].concat(),
    );
}

/// Create a mock that returns the given output for any command
#[allow(dead_code)]
pub fn mock_git_with_output(output: &str) -> ci_tui::git::MockGitExecutor {
    use ci_tui::git::MockGitExecutor;
    let output = output.to_string();
    let mut mock = MockGitExecutor::new();
    mock.expect_run_command()
        .returning(move |_, _| Ok(output.clone()));
    mock
}

/// [`ci_tui::git::GitFailed`] as the real executor reports it; `code` `None`
/// when a signal killed git
#[allow(dead_code)]
pub fn git_failed(code: Option<i32>, stderr: &str) -> anyhow::Error {
    ci_tui::git::GitFailed {
        code,
        stderr: stderr.to_string(),
    }
    .into()
}

/// Mock expecting exactly one `git rev-parse` per `(ref, exists)` of `refs`,
/// in that order: a sha if it exists, else git's exit 1. Add the listings
/// after it: mocks match in FIFO order.
#[allow(dead_code)]
pub fn mock_resolving(refs: &[(&str, bool)]) -> ci_tui::git::MockGitExecutor {
    let mut mock = ci_tui::git::MockGitExecutor::new();
    let mut seq = mockall::Sequence::new();
    for &(reference, exists) in refs {
        let reference = reference.to_string();
        mock.expect_run_command()
            .withf(move |_, args: &[String]| {
                args == [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    reference.as_str(),
                ]
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(move |_, _| {
                if exists {
                    Ok("0123456789abcdef0123456789abcdef01234567\n".to_string())
                } else {
                    Err(git_failed(Some(1), ""))
                }
            });
    }
    mock
}

/// Create a mock executor that returns success
#[allow(dead_code)]
pub fn mock_executor_success(stdout: &str) -> ci_tui::runner::MockCommandExecutor {
    use ci_tui::runner::{CommandOutput, MockCommandExecutor};
    let stdout = stdout.to_string();
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().returning(move |_, _, _| {
        let out = stdout.clone();
        CommandOutput {
            success: true,
            stdout: out,
            stderr: String::new(),
        }
    });
    mock.expect_running_container()
        .returning(|_, _, _| Some(RUNNING_ID.into()));
    mock
}

/// Create a mock executor that returns failure
#[allow(dead_code)]
pub fn mock_executor_failure(stderr: &str) -> ci_tui::runner::MockCommandExecutor {
    use ci_tui::runner::{CommandOutput, MockCommandExecutor};
    let stderr = stderr.to_string();
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().returning(move |_, _, _| {
        let err = stderr.clone();
        CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: err,
        }
    });
    mock.expect_running_container()
        .returning(|_, _, _| Some(RUNNING_ID.into()));
    mock
}

/// Parse the widget test config (uses shared fixture from configs module)
#[allow(dead_code)]
pub fn parse_widget_config() -> CiConfig {
    configs::widget_test_config()
}

/// Create a CheckToRun for testing
#[allow(dead_code)]
pub fn make_widget_check(id: &str, group: &str, name: &str, has_fix: bool) -> CheckToRun {
    make_check_with_options(id, group, name, has_fix, false)
}

/// Create a CheckToRun with on_demand option for testing
#[allow(dead_code)]
pub fn make_on_demand_check(id: &str, group: &str, name: &str) -> CheckToRun {
    make_check_with_options(id, group, name, false, true)
}

/// Create a CheckToRun with all options for testing
#[allow(dead_code)]
pub fn make_check_with_options(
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
            command: format!("{} --check", id),
            service: None,
            fix_command: if has_fix {
                Some(format!("{} --fix", id))
            } else {
                None
            },
            triggers: None,
            on_demand,
            allow_failure: false,
            env: std::collections::HashMap::new(),
            timeout: None,
            error_pattern: None,
        },
        files: if on_demand {
            CheckFiles::OnDemand
        } else {
            CheckFiles::Files(vec!["src/main.rs".to_string(), "src/lib.rs".to_string()])
        },
        resolved_command: format!("{} --check src/main.rs src/lib.rs", id),
        resolved_fix_command: if has_fix {
            Some(format!("{} --fix src/main.rs src/lib.rs", id))
        } else {
            None
        },
        cache_key: None,
        trigger_inputs: Vec::new(),
        selected_from: Default::default(),
    }
}

/// Container id mocks report for a running compose service
#[allow(dead_code)]
pub const RUNNING_ID: &str = "c0ffee";

/// Plain-image settings (`docker.image`) without mount / work_dir / user
#[allow(dead_code)]
pub fn test_image_config(image: &str) -> ImageConfig {
    ImageConfig {
        image: image.to_string(),
        volume_mount: None,
        work_dir: None,
        user: None,
    }
}

/// Minimal plain-image DockerConfig (`docker.image`) for mocked-executor
/// tests: every command is a `docker run` of `image`.
#[allow(dead_code)]
pub fn test_docker_config(image: &str) -> DockerConfig {
    DockerConfig {
        mode: DockerMode::Image(test_image_config(image)),
        shell: "bash".to_string(),
        env: std::collections::HashMap::new(),
    }
}

/// `ExecTarget::Docker` around [`test_docker_config`], for fns taking a target.
#[allow(dead_code)]
pub fn test_docker_target(image: &str) -> ci_tui::runner::ExecTarget {
    ci_tui::runner::ExecTarget::Docker(test_docker_config(image))
}

/// `ExecTarget::Local` running commands via host `sh`
#[allow(dead_code)]
pub fn local_sh() -> ci_tui::runner::ExecTarget {
    ci_tui::runner::ExecTarget::Local(ci_tui::config::LocalConfig {
        shell: "sh".to_string(),
        ..Default::default()
    })
}

/// CheckToRun whose resolved_command equals `command`, for executor tests.
/// `service` sets the check's compose service (`None` = `docker.service`).
#[allow(dead_code)]
pub fn make_exec_check(id: &str, command: &str, service: Option<&str>) -> CheckToRun {
    CheckToRun {
        id: id.to_string(),
        group: "g".to_string(),
        definition: CheckDefinition {
            name: id.to_string(),
            command: command.to_string(),
            service: service.map(String::from),
            fix_command: None,
            triggers: None,
            on_demand: false,
            allow_failure: false,
            env: std::collections::HashMap::new(),
            timeout: None,
            error_pattern: None,
        },
        files: CheckFiles::Files(vec![]),
        resolved_command: command.to_string(),
        resolved_fix_command: None,
        cache_key: None,
        trigger_inputs: Vec::new(),
        selected_from: Default::default(),
    }
}

/// Create an App with known state for widget tests
///
/// Returns App with:
/// - 3 checks: clippy (pending), fmt (passed), unit (failed)
/// - 2 changed files
/// - Branch: "feature/test"
/// - Some CPU/memory history
#[allow(dead_code)]
pub fn make_test_app() -> App {
    make_test_app_on_branch("feature/test")
}

/// [`make_test_app`] on another branch name
#[allow(dead_code)]
pub fn make_test_app_on_branch(branch: &str) -> App {
    let config = parse_widget_config();
    let changed_files = ChangedFiles {
        files: vec!["src/main.rs".to_string(), "src/lib.rs".to_string()],
        base_ref: "main".to_string(),
        ..Default::default()
    };
    let checks = vec![
        make_widget_check("clippy", "lint", "Clippy", false),
        make_widget_check("fmt", "lint", "Format Check", true),
        make_widget_check("unit", "test", "Unit Tests", false),
    ];

    let mut app = App::new(config, changed_files, checks, branch.to_string());

    // Set known states for tests
    app.results.get_mut("clippy").unwrap().status = CheckStatus::Pending;
    app.results.get_mut("fmt").unwrap().status = CheckStatus::Passed;
    app.results.get_mut("fmt").unwrap().duration_ms = 1500;
    app.results.get_mut("fmt").unwrap().output = "All files formatted correctly\n".to_string();

    app.results.get_mut("unit").unwrap().status = CheckStatus::Failed;
    app.results.get_mut("unit").unwrap().duration_ms = 5200;
    app.results.get_mut("unit").unwrap().output =
        "running 10 tests\ntest foo::bar ... ok\n".to_string();
    app.results.get_mut("unit").unwrap().error_output =
        "test baz::qux ... FAILED\n\nfailures:\n    baz::qux\n".to_string();

    // Add some CPU/memory history for sparkline tests
    for i in 0..30 {
        app.update_stats(
            (20.0 + i as f32 * 2.0).min(80.0),
            8_000_000_000,
            16_000_000_000,
        );
    }

    app
}

/// Create App with all checks passed (for success state tests)
#[allow(dead_code)]
pub fn make_test_app_all_passed() -> App {
    let mut app = make_test_app();
    app.run.all_finished = true;
    for result in app.results.values_mut() {
        result.status = CheckStatus::Passed;
        result.duration_ms = 1000;
    }
    app
}

/// Create App with running checks (for progress state tests)
#[allow(dead_code)]
pub fn make_test_app_running() -> App {
    let mut app = make_test_app();
    app.run.current_group = Some("lint".to_string());
    app.results.get_mut("clippy").unwrap().status = CheckStatus::Running;
    app
}

/// Executor recording peak concurrent `execute` calls; each call holds its
/// slot for a short sleep so overlapping checks are observable.
#[allow(dead_code)]
#[derive(Default)]
pub struct ConcurrencyExecutor {
    running: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    executed: std::sync::Mutex<Vec<String>>,
}

#[allow(dead_code)]
impl ConcurrencyExecutor {
    /// Highest number of commands observed running at once
    pub fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Commands passed to `execute`, in call order
    pub fn executed(&self) -> Vec<String> {
        self.executed.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ci_tui::runner::CommandExecutor for ConcurrencyExecutor {
    async fn execute(
        &self,
        command: &str,
        _: &std::path::Path,
        _: &ci_tui::runner::OutputSink,
    ) -> CommandOutput {
        use std::sync::atomic::Ordering::SeqCst;
        self.executed.lock().unwrap().push(command.to_string());
        let now = self.running.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        self.running.fetch_sub(1, SeqCst);
        CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn running_container(&self, _: &str, _: &str, _: &std::path::Path) -> Option<String> {
        Some(RUNNING_ID.into())
    }

    fn kill_container(&self, _: &str) {}
}

/// Finished-run App whose checks carry the given `(status, allow_failure)`
/// pairs (ids `c0`, `c1`, ..; a failed `allow_failure` check is a warning)
#[allow(dead_code)]
pub fn make_test_app_with_statuses(statuses: &[(CheckStatus, bool)]) -> App {
    let config = parse_widget_config();
    let changed_files = ChangedFiles {
        files: vec!["src/main.rs".to_string(), "src/lib.rs".to_string()],
        base_ref: "main".to_string(),
        ..Default::default()
    };
    let checks = statuses
        .iter()
        .enumerate()
        .map(|(i, (_, allow))| {
            let mut check =
                make_widget_check(&format!("c{i}"), "lint", &format!("Check {i}"), false);
            check.definition.allow_failure = *allow;
            check
        })
        .collect();
    let mut app = App::new(config, changed_files, checks, "feature/test".to_string());
    for (i, (status, _)) in statuses.iter().enumerate() {
        app.results.get_mut(&format!("c{i}")).unwrap().status = status.clone();
    }
    app.run.all_finished = true;
    app
}
