//! Executor-backed tests for fix.rs: `run_fix_command_with_executor` (the
//! result keeps both streams, image mode) and `run_with_executor` (summary
//! counts, verification, the check's service / env / timeout).

mod common;

use ci_tui::checks::{determine_checks, CheckFiles, CheckToRun};
use ci_tui::fix::{run_fix_command_with_executor, run_with_executor, FixSummary};
use ci_tui::git::ChangedFiles;
use ci_tui::runner::{
    CheckResult, CheckStatus, CommandExecutor, CommandOutput, ExecTarget, MockCommandExecutor,
    OutputSink, RealCommandExecutor,
};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `cargo fmt` fix of a check `fmt` without env or timeout, in plain-image
/// mode via `mock`
async fn image_fix(mock: &MockCommandExecutor) -> CheckResult {
    let cfg = common::test_docker_target("img:latest");
    let check = common::configs::CheckBuilder::new("Format", "cargo fmt --check").build();
    let root = Path::new("/app");
    run_fix_command_with_executor("cargo fmt", "fmt", &check, root, &cfg, mock, 100).await
}

#[tokio::test]
async fn passing_fix_is_passed() {
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().returning(|_, _, _| CommandOutput {
        success: true,
        stdout: String::new(),
        stderr: String::new(),
    });
    let result = image_fix(&mock).await;
    assert_eq!(result.status, CheckStatus::Passed);
    assert_eq!(result.check_id, "fmt");
}

/// #315: a failed fix keeps its stdout and its stderr, whichever is empty
#[rstest::rstest]
#[case::both("stdout-noise", "stderr-too")]
#[case::stdout_only("stdout-only", "")]
#[case::stderr_only("", "stderr-only")]
#[case::neither("", "")]
#[tokio::test]
async fn failed_fix_keeps_stdout_and_stderr(
    #[case] stdout: &'static str,
    #[case] stderr: &'static str,
) {
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute()
        .returning(move |_, _, _| CommandOutput {
            success: false,
            stdout: stdout.into(),
            stderr: stderr.into(),
        });
    let result = image_fix(&mock).await;
    assert_eq!(result.status, CheckStatus::Failed);
    assert_eq!(result.output, stdout);
    assert_eq!(result.error_output, stderr);
}

#[tokio::test]
async fn image_mode_uses_docker_run() {
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container().never();
    mock.expect_execute()
        .withf(|cmd, _, _| cmd.starts_with("docker run"))
        .returning(|_, _, _| CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        });
    assert_eq!(image_fix(&mock).await.status, CheckStatus::Passed);
}

fn rust_fmt_with_fix_config() -> ci_tui::config::CiConfig {
    common::configs::ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", None)
        .with_check(
            "lint",
            "fmt",
            common::configs::CheckBuilder::new("Format", "cargo fmt --check {files}")
                .with_fix_command("cargo fmt {files}")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .build()
}

#[tokio::test]
async fn all_fixes_pass_summary_is_clean() {
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container()
        .returning(|_, _, _| Some(common::RUNNING_ID.into()));
    mock.expect_execute().returning(|_, _, _| CommandOutput {
        success: true,
        stdout: String::new(),
        stderr: String::new(),
    });

    let config = rust_fmt_with_fix_config();
    let changed = ChangedFiles {
        files: vec!["src/main.rs".into()],
        base_ref: "main".into(),
        ..Default::default()
    };

    let summary: FixSummary =
        run_with_executor(config, changed, "/app".into(), None, Arc::new(mock))
            .await
            .unwrap();

    assert_eq!(summary.fix_count, 1);
    assert_eq!(summary.pass_count, 1);
    assert_eq!(summary.fail_count, 0);
    assert!(!summary.has_failures);
}

#[tokio::test]
async fn failing_fix_recorded_in_summary() {
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container()
        .returning(|_, _, _| Some(common::RUNNING_ID.into()));
    mock.expect_execute().returning(|_, _, _| CommandOutput {
        success: false,
        stdout: String::new(),
        stderr: "diff found, rejecting".into(),
    });

    let config = rust_fmt_with_fix_config();
    let changed = ChangedFiles {
        files: vec!["src/main.rs".into()],
        base_ref: "main".into(),
        ..Default::default()
    };

    let summary = run_with_executor(config, changed, "/app".into(), None, Arc::new(mock))
        .await
        .unwrap();

    assert_eq!(summary.fix_count, 1);
    assert_eq!(summary.pass_count, 0);
    assert_eq!(summary.fail_count, 1);
    assert!(summary.has_failures);
}

#[tokio::test]
async fn skips_check_without_fix_command() {
    // Executor should never be invoked — no fix_command means nothing to run
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().times(0);

    let config = common::configs::ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", None)
        .with_check(
            "lint",
            "clippy",
            common::configs::CheckBuilder::new("Clippy", "cargo clippy {files}")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .build();

    let changed = ChangedFiles {
        files: vec!["src/main.rs".into()],
        base_ref: "main".into(),
        ..Default::default()
    };

    let summary = run_with_executor(config, changed, "/app".into(), None, Arc::new(mock))
        .await
        .unwrap();

    assert_eq!(summary.fix_count, 0);
}

#[tokio::test]
async fn skips_fix_when_files_placeholder_has_no_matches() {
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().times(0);

    let config = rust_fmt_with_fix_config();
    let changed = ChangedFiles {
        files: vec!["README.md".into()],
        base_ref: "main".into(),
        ..Default::default()
    };

    let summary = run_with_executor(config, changed, "/app".into(), None, Arc::new(mock))
        .await
        .unwrap();

    assert_eq!(summary.fix_count, 0);
}

/// #325: `{files}` fixes in two groups (`lint.fmt` for `.rs`,
/// `analysis.stan` for `.php`), `lint.clippy` without one
fn two_fix_checks_config() -> ci_tui::config::CiConfig {
    let check = common::configs::CheckBuilder::new;
    let fmt = check("Format", "cargo fmt --check {files}").with_fix_command("cargo fmt {files}");
    let stan = check("Stan", "phpstan {files}").with_fix_command("phpcbf {files}");
    common::configs::ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", None)
        .with_file_pattern("php", r"\.php$", None)
        .with_check("lint", "fmt", fmt.with_file_pattern_trigger("rust").build())
        .with_check("lint", "clippy", check("Clippy", "cargo clippy").build())
        .with_check(
            "analysis",
            "stan",
            stan.with_file_pattern_trigger("php").build(),
        )
        .build()
}

/// Fix summary of [`two_fix_checks_config`] narrowed by `--only` /
/// `--group`, with `files` changed; no command may run
async fn unmatched_fix_summary(files: &[&str], only: &[&str], groups: &[&str]) -> FixSummary {
    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
    let mut config = two_fix_checks_config();
    ci_tui::filter::apply(&mut config, &ids(only), &ids(groups)).unwrap();
    let mut mock = MockCommandExecutor::new();
    mock.expect_execute().times(0);
    let changed = ChangedFiles {
        files: ids(files),
        base_ref: "main".into(),
        ..Default::default()
    };
    run_with_executor(config, changed, "/app".into(), None, Arc::new(mock))
        .await
        .unwrap()
}

/// #325: checks with a `fix_command` count whether their `{files}` fix ran
/// or not: a change none of them matches, a clean tree
#[rstest::rstest]
#[case::unmatched_change(&["README.md"])]
#[case::clean_tree(&[])]
#[tokio::test]
async fn fix_checks_counts_fix_commands_that_did_not_run(#[case] files: &[&str]) {
    let summary = unmatched_fix_summary(files, &[], &[]).await;
    assert_eq!((summary.fix_count, summary.fix_checks), (0, 2));
}

/// #325: only the checks `--only` / `--group` kept count
#[rstest::rstest]
#[case::only_without_fix(&["clippy"], &[], 0)]
#[case::group_with_one(&[], &["analysis"], 1)]
#[case::only_in_group(&["fmt", "stan"], &["lint"], 1)]
#[tokio::test]
async fn fix_checks_counts_only_the_narrowed_config(
    #[case] only: &[&str],
    #[case] groups: &[&str],
    #[case] expected: usize,
) {
    let summary = unmatched_fix_summary(&["README.md"], only, groups).await;
    assert_eq!((summary.fix_count, summary.fix_checks), (0, expected));
}

/// `src/main.rs` changed
fn main_rs_changed() -> ChangedFiles {
    ChangedFiles {
        files: vec!["src/main.rs".into()],
        base_ref: "main".into(),
        ..Default::default()
    }
}

/// Kind of a command run by the fixtures here: group setup (`init-db`),
/// the check (`--check`) or its fix
fn kind(command: &str) -> &'static str {
    if command.contains("init-db") {
        "setup"
    } else if command.contains("--check") {
        "check"
    } else {
        "fix"
    }
}

/// Mock executor logging the [`kind`] of every command; commands of the
/// kinds in `failing` fail with `diff found` on stdout
fn logging_mock(
    failing: &'static [&'static str],
) -> (MockCommandExecutor, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container()
        .returning(|_, _, _| Some(common::RUNNING_ID.into()));
    mock.expect_execute().returning(move |cmd, _, _| {
        seen.lock().unwrap().push(kind(cmd).to_string());
        let success = !failing.contains(&kind(cmd));
        CommandOutput {
            success,
            stdout: if success {
                String::new()
            } else {
                "diff found".into()
            },
            stderr: String::new(),
        }
    });
    (mock, log)
}

/// Fix run of `config` with `src/main.rs` changed, verifying against
/// `checks` (`None`: --no-verify); the summary and the command kinds run
async fn fix_run(
    config: ci_tui::config::CiConfig,
    checks: Option<Vec<CheckToRun>>,
    failing: &'static [&'static str],
) -> (FixSummary, Vec<String>) {
    let (mock, log) = logging_mock(failing);
    let summary = run_with_executor(
        config,
        main_rs_changed(),
        "/app".into(),
        checks,
        Arc::new(mock),
    )
    .await
    .unwrap();
    let log = log.lock().unwrap().clone();
    (summary, log)
}

/// Checks `select_checks` picks for `config` with `src/main.rs` changed
fn selected(config: &ci_tui::config::CiConfig) -> Vec<CheckToRun> {
    determine_checks(config, &main_rs_changed(), std::path::Path::new("/app"))
}

/// A passing fix re-runs its check (a failed re-run fails the run); a
/// failed fix is not verified
#[rstest::rstest]
#[case::verified(&[], &["fix", "check"], (0, 1, 0), false)]
#[case::still_failing(&["check"], &["fix", "check"], (0, 0, 1), true)]
#[case::failed_fix(&["fix"], &["fix"], (1, 0, 0), true)]
#[tokio::test]
async fn verify_after_fix(
    #[case] failing: &'static [&'static str],
    #[case] expected_log: &[&str],
    #[case] counts: (usize, usize, usize),
    #[case] has_failures: bool,
) {
    let config = rust_fmt_with_fix_config();
    let checks = selected(&config);

    let (summary, log) = fix_run(config, Some(checks), failing).await;

    assert_eq!(log, expected_log);
    // (fix failures, verified, still failing)
    let actual = (summary.fail_count, summary.verify_pass_count);
    assert_eq!((actual.0, actual.1, summary.verify_fail_count), counts);
    assert_eq!(summary.unverified_count, 0);
    assert_eq!(summary.has_failures, has_failures);
}

#[tokio::test]
async fn unselected_or_on_demand_check_is_not_verified() {
    let config = rust_fmt_with_fix_config();
    let mut on_demand = selected(&config);
    on_demand[0].files = CheckFiles::OnDemand;

    for checks in [vec![], on_demand] {
        let (summary, log) = fix_run(config.clone(), Some(checks), &["check"]).await;

        assert_eq!(log, ["fix"]);
        assert_eq!((summary.verify_count(), summary.unverified_count), (0, 1));
        assert!(!summary.has_failures);
    }
}

#[tokio::test]
async fn on_demand_check_is_fixed_but_not_verified() {
    // #267: the selected `on_demand: true` check matched `src/main.rs`; --fix
    // still runs its fix, verification leaves it to `t`
    let mut config = rust_fmt_with_fix_config();
    config.checks["lint"].checks["fmt"].on_demand = true;
    let checks = selected(&config);

    let (summary, log) = fix_run(config, Some(checks), &[]).await;

    assert_eq!(log, ["fix"]);
    assert_eq!((summary.verify_count(), summary.unverified_count), (0, 1));
    assert!(!summary.has_failures);
}

#[tokio::test]
async fn no_verify_runs_fixes_only() {
    let (summary, log) = fix_run(rust_fmt_with_fix_config(), None, &["check"]).await;

    assert_eq!(log, ["fix"]);
    assert_eq!((summary.verify_count(), summary.unverified_count), (0, 0));
    assert!(!summary.verify && !summary.has_failures);
}

#[tokio::test]
async fn verifications_follow_all_fixes_with_group_setup_once() {
    let config = common::configs::fixable_group_with_setup_config();
    let checks = selected(&config);

    let (summary, log) = fix_run(config, Some(checks), &[]).await;

    assert_eq!(log, ["fix", "fix", "setup", "check", "check"]);
    assert_eq!((summary.verify_count(), summary.verify_pass_count), (2, 2));
}

#[tokio::test]
async fn failed_group_setup_fails_its_verifications() {
    let config = common::configs::fixable_group_with_setup_config();
    let checks = selected(&config);

    let (summary, log) = fix_run(config, Some(checks), &["setup"]).await;

    assert_eq!(
        log,
        ["fix", "fix", "setup"],
        "setup not retried, checks not run"
    );
    assert_eq!((summary.verify_count(), summary.verify_fail_count), (2, 2));
    assert_eq!(summary.fail_count, 0, "the fixes passed");
    assert!(summary.has_failures);
}

/// A verification that never reports (its task panicked) is a real
/// failure, even for an `allow_failure` check
#[tokio::test]
async fn unreported_verification_of_allowed_check_fails_the_run() {
    let config = common::configs::ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", None)
        .with_parallel_group("lint")
        .with_check(
            "lint",
            "fmt",
            common::configs::CheckBuilder::new("Format", "cargo fmt --check {files}")
                .with_fix_command("cargo fmt {files}")
                .with_file_pattern_trigger("rust")
                .allow_failure()
                .build(),
        )
        .build();
    let checks = selected(&config);
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container()
        .returning(|_, _, _| Some(common::RUNNING_ID.into()));
    mock.expect_execute().returning(|cmd, _, _| {
        assert_ne!(kind(cmd), "check", "verification task panics");
        CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    });

    let summary = run_with_executor(
        config,
        main_rs_changed(),
        "/app".into(),
        Some(checks),
        Arc::new(mock),
    )
    .await
    .unwrap();

    assert_eq!(
        (summary.verify_fail_count, summary.verify_warning_count),
        (1, 0)
    );
    assert!(summary.has_failures);
}

#[tokio::test]
async fn no_setup_without_verification() {
    let config = common::configs::fixable_group_with_setup_config();

    let (_, log) = fix_run(config, None, &[]).await;

    assert_eq!(log, ["fix", "fix"]);
}

/// Fix run of a `worker`-service `fmt` fix (compose mode) whose single
/// command must equal `expected(--name value)`; `worker_id`: the running
/// worker container, `None` = stopped
async fn worker_fix(worker_id: Option<&'static str>, expected: fn(&str) -> String) {
    let config = common::configs::ConfigBuilder::new()
        .with_check(
            "lint",
            "fmt",
            common::configs::CheckBuilder::new("Format", "cargo fmt --check")
                .with_fix_command("cargo fmt")
                .with_service("worker")
                .build(),
        )
        .build();
    let mut mock = MockCommandExecutor::new();
    // Default service `app` runs; only `worker` may be asked for
    mock.expect_running_container()
        .withf(|dir, service, _| dir == "./test" && service == "worker")
        .times(1)
        .returning(move |_, _, _| worker_id.map(String::from));
    mock.expect_execute()
        .times(1)
        .withf(move |cmd: &str, _, _| {
            let name = cmd.split_whitespace().skip_while(|w| *w != "--name").nth(1);
            cmd == expected(name.unwrap_or_default())
        })
        .returning(|_, _, _| CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        });

    let summary = run_with_executor(
        config,
        main_rs_changed(),
        "/app".into(),
        None,
        Arc::new(mock),
    )
    .await
    .unwrap();
    assert_eq!(summary.pass_count, 1);
}

#[tokio::test]
async fn fix_execs_into_running_check_service_container() {
    worker_fix(Some("w0rk3r"), |_| {
        "docker exec w0rk3r bash -c 'cargo fmt'".into()
    })
    .await;
}

#[tokio::test]
async fn fix_of_stopped_check_service_uses_compose_run_of_that_service() {
    worker_fix(None, |name| {
        format!(
            "docker compose --project-directory ./test run --rm -T --name {name} worker \
             bash -c 'cargo fmt'"
        )
    })
    .await;
}

/// #317: `--fix` runs a fix with the check's `env` over the global env
/// (the check's value wins on a key both set), as TUI `x` does
#[tokio::test]
async fn fix_gets_global_and_check_env() {
    let mut config = rust_fmt_with_fix_config();
    let ExecTarget::Docker(docker) = &mut config.runner else {
        panic!("compose config expected");
    };
    docker.env.insert("APP_ENV".into(), "ci".into());
    docker.env.insert("LEVEL".into(), "global".into());
    let env = &mut config.checks["lint"].checks["fmt"].env;
    env.insert("FMT_MODE".into(), "fix".into());
    env.insert("LEVEL".into(), "check".into());
    let commands = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&commands);
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container()
        .returning(|_, _, _| Some(common::RUNNING_ID.into()));
    mock.expect_execute().returning(move |cmd, _, _| {
        seen.lock().unwrap().push(cmd.to_string());
        CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    });

    let summary = run_with_executor(
        config,
        main_rs_changed(),
        "/app".into(),
        None,
        Arc::new(mock),
    )
    .await
    .unwrap();

    assert_eq!(summary.pass_count, 1);
    let commands = commands.lock().unwrap().clone();
    let [fix] = commands.as_slice() else {
        panic!("one fix command expected: {commands:?}");
    };
    for env in ["-e 'APP_ENV=ci'", "-e 'FMT_MODE=fix'", "-e 'LEVEL=check'"] {
        assert!(fix.contains(env), "{env} missing: {fix}");
    }
    assert!(!fix.contains("LEVEL=global"), "check env wins: {fix}");
}

/// #317: `--fix` bounds a fix by its check's `timeout`: a hung fix is
/// killed and counts as a failed fix (exit 1)
#[tokio::test]
async fn hung_fix_times_out_as_a_failed_fix() {
    let mut config = rust_fmt_with_fix_config();
    config.runner = common::local_sh();
    let fmt = &mut config.checks["lint"].checks["fmt"];
    fmt.fix_command = Some("sleep 999".into());
    fmt.timeout = Some(Duration::from_millis(100));

    let executor = Arc::new(RealCommandExecutor);
    let run = run_with_executor(config, main_rs_changed(), "/tmp".into(), None, executor);
    let summary = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("fix bounded by the check's timeout")
        .unwrap();

    assert_eq!((summary.fix_count, summary.fail_count), (1, 1));
    assert_eq!(summary.pass_count, 0);
    assert!(summary.has_failures);
}

/// Fixes `lint.fmt`, `lint.clippy` (timeout 100 ms) and `analysis.stan`
/// running `fixes` in that order; their checks run `true`
fn three_fixes(fixes: [&str; 3]) -> ci_tui::config::CiConfig {
    fn fix(command: &str) -> ci_tui::config::CheckDefinition {
        let check = common::configs::CheckBuilder::new("Fix", "true");
        check.with_fix_command(command).build()
    }
    let mut config = common::configs::ConfigBuilder::new()
        .with_check("lint", "fmt", fix(fixes[0]))
        .with_check("lint", "clippy", fix(fixes[1]))
        .with_check("analysis", "stan", fix(fixes[2]))
        .build();
    config.checks["lint"].checks["clippy"].timeout = Some(Duration::from_millis(100));
    config
}

/// Compose executor: every service has a running container (`docker exec`);
/// a command containing `hang` never finishes, the others pass. Records the
/// commands run.
#[derive(Default)]
struct ExecExecutor {
    executed: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CommandExecutor for ExecExecutor {
    async fn execute(&self, command: &str, _: &Path, _: &OutputSink) -> CommandOutput {
        self.executed.lock().unwrap().push(command.to_string());
        if command.contains("hang") {
            std::future::pending::<()>().await;
        }
        CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn running_container(&self, _: &str, _: &str, _: &Path) -> Option<String> {
        Some(common::RUNNING_ID.into())
    }

    fn kill_container(&self, _: &str) {}
}

/// #379: a fix that times out in a `docker exec` may still be editing
/// files: the fixes after it (later groups too) and the verification are
/// skipped, and the run fails
#[tokio::test]
async fn exec_fix_timeout_stops_later_fixes_and_verification() {
    let config = three_fixes(["cargo fmt", "hang", "phpcbf"]);
    let checks = selected(&config);
    let executor = Arc::new(ExecExecutor::default());

    let summary = run_with_executor(
        config,
        main_rs_changed(),
        "/app".into(),
        Some(checks),
        executor.clone(),
    )
    .await
    .unwrap();

    let executed = executor.executed.lock().unwrap().clone();
    let [fmt, hang] = executed.as_slice() else {
        panic!("only the first two fixes run: {executed:?}");
    };
    assert!(fmt.ends_with("'cargo fmt'"), "{fmt}");
    assert!(hang.ends_with("'hang'"), "{hang}");
    assert_eq!(summary.stopped_by.as_deref(), Some("clippy"));
    let counts = (summary.fix_count, summary.pass_count, summary.fail_count);
    assert_eq!(counts, (2, 1, 1));
    assert_eq!(summary.not_run_count, 1);
    assert!(!summary.verify && summary.has_failures);
}

/// #379 guard: a local fix that times out is killed, so the next fixes run
#[tokio::test]
async fn local_fix_timeout_still_runs_later_fixes() {
    let mut config = three_fixes(["true", "sleep 999", "true"]);
    config.runner = common::local_sh();
    let executor = Arc::new(RealCommandExecutor);

    let summary = run_with_executor(config, main_rs_changed(), "/tmp".into(), None, executor)
        .await
        .unwrap();

    let counts = (summary.fix_count, summary.pass_count, summary.fail_count);
    assert_eq!(counts, (3, 2, 1));
    assert_eq!((summary.stopped_by, summary.not_run_count), (None, 0));
}
