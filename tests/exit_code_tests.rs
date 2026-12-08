//! End-to-end exit codes of the binary: 0 pass, 1 checks failed, 2 config
//! error, 3 git / environment error (see `ci_tui::exit`).

use ci_tui::exit;

mod common;
use common::configs::{docker_yaml, grep_only_discovery_yaml, local_yaml, yaml_check, YAML_HEAD};
use common::{
    assert_code, commit, git, run_ci_tui, run_ci_tui_env, run_config, run_config_env, stderr,
    stdout, write,
};
use std::path::Path;
use std::process::Output;

#[test]
fn passing_checks_exit_0() {
    let (_tmp, out) = run_config(&local_yaml("'true'"), &["--simple", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
}

#[test]
fn failing_check_exits_1() {
    let (_tmp, out) = run_config(&local_yaml("'false'"), &["--simple", "--files", "a.rs"]);
    assert_code(&out, exit::CHECKS_FAILED);
}

#[test]
fn unparsable_config_exits_2_with_message() {
    let (_tmp, out) = run_config("checks: [not, a, map", &["--list", "--files", "a.rs"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ci-tui.yaml"), "{stderr}");
}

#[test]
fn missing_config_file_exits_2() {
    let (_tmp, out) = run_config("", &["-c", "nope.yaml", "--list", "--files", "a.rs"]);
    assert_code(&out, exit::CONFIG_ERROR);
}

/// Docker-section errors are config errors (exit 2) naming the problem
#[rstest::rstest]
#[case::compose_without_project_dir(
    "docker:\n  shell: sh\n",
    "",
    "`docker.project_dir` is required"
)]
#[case::volume_mount_without_image(
    "docker:\n  project_dir: .\n  shell: sh\n  volume_mount: .:/app\n",
    "",
    "`docker.volume_mount` needs `docker.image`"
)]
#[case::work_dir_without_image(
    "docker:\n  project_dir: .\n  shell: sh\n  work_dir: /app\n",
    "",
    "`docker.work_dir` needs `docker.image`"
)]
#[case::user_without_image(
    "docker:\n  project_dir: .\n  shell: sh\n  user: host\n",
    "",
    "`docker.user` needs `docker.image`"
)]
#[case::project_dir_with_image(
    "docker:\n  image: img\n  project_dir: .\n  shell: sh\n",
    "",
    "`docker.project_dir` is not allowed with `docker.image`"
)]
#[case::docker_service_with_image(
    "docker:\n  image: img\n  service: app\n  shell: sh\n",
    "",
    "`docker.service` is not allowed with `docker.image`"
)]
#[case::service_with_image(
    "docker:\n  image: img\n  shell: sh\n",
    "        service: worker\n",
    "`g.c` sets `service`"
)]
#[case::removed_container(
    "docker:\n  image: img\n  shell: sh\n  container: c\n",
    "",
    "container"
)]
fn invalid_docker_section_exits_2(#[case] docker: &str, #[case] extra: &str, #[case] msg: &str) {
    let config = format!("{YAML_HEAD}{docker}{}{extra}", yaml_check("'true'"));
    let (_tmp, out) = run_config(&config, &["--list", "--files", "a.rs"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(msg), "{stderr}");
}

/// An unset variable in the plain-image mount exits 3 naming it, before
/// any docker command (no daemon needed)
#[test]
fn unset_volume_mount_variable_exits_3() {
    let docker =
        "docker:\n  image: img\n  shell: sh\n  volume_mount: ${CI_TUI_TEST_E2E_UNSET}:/app\n";
    let config = format!("{YAML_HEAD}{docker}{}", yaml_check("'true'"));
    let (_tmp, out) = run_config(&config, &["--simple", "--files", "a.rs"]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("docker.volume_mount uses `${CI_TUI_TEST_E2E_UNSET}`, which is not set"),
        "{stderr}"
    );
    assert!(!stderr.contains("Docker is not reachable"), "{stderr}");
}

#[test]
fn invalid_files_filter_regex_exits_2() {
    let config = docker_yaml("        triggers:\n          files_filter: '[invalid'\n");
    let (_tmp, out) = run_config(&config, &["--list", "--files", "a.rs"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`files_filter`"), "{stderr}");
}

/// #273: a `grep_search` pattern that is not a valid Rust regex fails the
/// load, naming the check and the pattern
#[rstest::rstest]
#[case::validate(&["validate"])]
#[case::list(&["--list", "--files", "src/a.rs"])]
fn invalid_grep_search_pattern_exits_2(#[case] args: &[&str]) {
    let config = grep_only_discovery_yaml("class (Foo|{basename}Test");
    let (_tmp, out) = run_config(&config, args);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("checks.g.checks.c.triggers.test_discovery.strategies[0]")
            && stderr.contains("invalid regex 'class (Foo|{basename}Test'"),
        "{stderr}"
    );
}

#[test]
fn validate_invalid_config_exits_2() {
    let (_tmp, out) = run_config("checks: [not, a, map", &["validate"]);
    assert_code(&out, exit::CONFIG_ERROR);
}

/// #272 repro: a check id twice in one group, no `ci-tui.local.yaml`
#[rstest::rstest]
#[case::validate(&["validate"])]
#[case::list(&["--list", "--files", "a.rs"])]
fn duplicate_check_id_in_group_exits_2(#[case] args: &[&str]) {
    let check = "        name: C\n        command: 'true'\n";
    let config = format!(
        "{YAML_HEAD}runner: local\nchecks:\n  g:\n    checks:\n      lint:\n{check}      lint:\n{check}"
    );
    let (_tmp, out) = run_config(&config, args);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains("ci-tui.yaml"), "{stderr}");
    assert!(
        stderr.contains("duplicate entry with key \"lint\""),
        "{stderr}"
    );
}

#[test]
fn validate_valid_config_exits_0() {
    let (_tmp, out) = run_config(&local_yaml("'true'"), &["validate"]);
    assert_code(&out, exit::SUCCESS);
}

/// Exit 3 with `error` on stderr, nothing blaming the base ref: not the
/// "could not resolve" message, neither hint
fn assert_git_error(out: &Output, error: &str) {
    assert_code(out, exit::ENV_ERROR);
    let stderr = stderr(out);
    assert!(stderr.contains(error), "{stderr}");
    for blame in ["could not resolve", "No base ref", "exists locally"] {
        assert!(!stderr.contains(blame), "{stderr}");
    }
}

/// Git repo on `branch` with the config (base `main`, fallback `HEAD~1`) and
/// no commits
fn new_repo(branch: &str) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    git(tmp.path(), &["init", "-q", "-b", branch]);
    write(tmp.path(), "ci-tui.yaml", &local_yaml("'true'"));
    tmp
}

/// Commit everything in `dir` plus new `file`
fn commit_file(dir: &Path, file: &str) {
    write(dir, file, "change\n");
    git(dir, &["add", "."]);
    commit(dir, file);
}

/// Repo on `other` with two commits, sharing no history with `main`'s one
fn unrelated_repo() -> tempfile::TempDir {
    let tmp = new_repo("main");
    let dir = tmp.path();
    commit_file(dir, "main.txt");
    git(dir, &["checkout", "-q", "--orphan", "other"]);
    commit_file(dir, "first.txt");
    commit_file(dir, "second.txt");
    tmp
}

#[test]
fn git_detection_outside_repo_exits_3() {
    let (_tmp, out) = run_config(&local_yaml("'true'"), &["--list"]);
    assert_git_error(
        &out,
        "Error: git command failed: fatal: not a git repository",
    );
}

#[test]
fn missing_git_exits_3() {
    let env = [("PATH", "")];
    let (_tmp, out) = run_config_env(&local_yaml("'true'"), &["--list"], &env);
    assert_git_error(&out, "Error: Failed to run git command");
}

#[test]
fn missing_base_refs_fall_back_to_head_parent() {
    let tmp = new_repo("trunk");
    commit_file(tmp.path(), "first.txt");
    commit_file(tmp.path(), "second.txt");

    let out = run_ci_tui(tmp.path(), &["--list"]);

    assert_code(&out, exit::SUCCESS);
    let stdout = stdout(&out);
    assert!(stdout.contains("Base ref: HEAD~1 (fallback:"), "{stdout}");
}

#[test]
fn no_existing_base_ref_exits_3_with_hint() {
    let tmp = new_repo("trunk");
    let out = run_ci_tui(tmp.path(), &["--list"]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains("could not resolve"), "{stderr}");
    assert!(
        stderr.contains("(tried: origin/main, main, HEAD~1)"),
        "{stderr}"
    );
    assert!(stderr.contains("No base ref could be resolved"), "{stderr}");
    assert!(stderr.contains("git.base_branch"), "{stderr}");
    assert!(stderr.contains("--base"), "{stderr}");
}

#[test]
fn no_merge_base_exits_3_without_fallback() {
    let tmp = unrelated_repo();
    let out = run_ci_tui(tmp.path(), &["--list"]);
    assert_git_error(&out, "no merge base");
}

#[test]
fn base_ref_at_missing_object_exits_3_without_fallback() {
    let tmp = new_repo("trunk");
    commit_file(tmp.path(), "first.txt");
    commit_file(tmp.path(), "second.txt");
    write(
        tmp.path(),
        ".git/refs/remotes/origin/main",
        "1234567890123456789012345678901234567890\n",
    );

    let out = run_ci_tui(tmp.path(), &["--list"]);

    assert_git_error(&out, "bad object");
}

#[test]
fn base_text_search_ref_resolves() {
    let tmp = new_repo("trunk");
    commit_file(tmp.path(), "first.txt");
    commit_file(tmp.path(), "second.txt");

    let out = run_ci_tui(tmp.path(), &["--list", "--base", ":/first.txt"]);

    assert_code(&out, exit::SUCCESS);
}

#[test]
fn shallow_clone_without_merge_base_exits_3() {
    let source = new_repo("main");
    let dir = source.path();
    commit_file(dir, "base.txt");
    git(dir, &["checkout", "-q", "-b", "feature"]);
    commit_file(dir, "feature.txt");
    git(dir, &["checkout", "-q", "main"]);
    commit_file(dir, "main.txt");

    let clone = tempfile::TempDir::new().unwrap();
    let url = format!("file://{}", dir.display());
    let args = [
        "clone",
        "-q",
        "--depth",
        "1",
        "--no-single-branch",
        "--branch",
        "feature",
        url.as_str(),
        ".",
    ];
    git(clone.path(), &args);

    let out = run_ci_tui(clone.path(), &["--list"]);
    assert_git_error(&out, "no merge base");
}

#[test]
fn unknown_base_ref_exits_3() {
    let tmp = tempfile::TempDir::new().unwrap();
    git(tmp.path(), &["init", "-q"]);
    std::fs::write(tmp.path().join("ci-tui.yaml"), local_yaml("'true'")).unwrap();
    let out = run_ci_tui(tmp.path(), &["--list", "--base", "no-such-ref"]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains("could not resolve"), "{stderr}");
    assert!(stderr.contains("no-such-ref"), "{stderr}");
    assert!(
        stderr.contains("Check that `no-such-ref` exists locally"),
        "{stderr}"
    );
}

#[test]
fn base_without_merge_base_exits_3_without_hint() {
    let tmp = unrelated_repo();
    let out = run_ci_tui(tmp.path(), &["--list", "--base", "main"]);
    assert_git_error(&out, "no merge base");
}

#[test]
fn list_in_docker_mode_does_not_probe_docker() {
    // No daemon needed: --list executes nothing
    let (_tmp, out) = run_config(&docker_yaml(""), &["--list", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
}

#[test]
fn only_on_demand_checks_do_not_probe_docker() {
    // `rust`-triggered check, no `.rs` changed: selected on-demand only
    let config = docker_yaml("        triggers:\n          file_pattern: rust\n").replace(
        "file_patterns: {}",
        "file_patterns:\n  rust:\n    pattern: '\\.rs$'",
    );
    let (_tmp, out) = run_config(&config, &["--simple", "--files", "README.md"]);
    assert_code(&out, exit::SUCCESS);
}

#[test]
fn simple_never_runs_an_on_demand_check() {
    // #267: `on_demand: true` without triggers would always run; its
    // failing command must not decide the exit code
    let config = format!("{}        on_demand: true\n", local_yaml("'false'"));
    let (_tmp, out) = run_config(&config, &["--simple", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
}

#[test]
fn fix_without_fix_commands_does_not_probe_docker() {
    let (_tmp, out) = run_config(&docker_yaml(""), &["--fix", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
}

/// Local config whose check `c` fails even after its (passing) fix
fn still_failing_after_fix() -> String {
    format!("{}        fix_command: 'true'\n", local_yaml("'false'"))
}

#[test]
fn fix_exits_1_when_verification_fails() {
    let (_tmp, out) = run_config(&still_failing_after_fix(), &["--fix", "--files", "a.rs"]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("still failing"), "{stdout}");
}

#[test]
fn fix_with_no_verify_exits_0() {
    let args = ["--fix", "--no-verify", "--files", "a.rs"];
    let (_tmp, out) = run_config(&still_failing_after_fix(), &args);
    assert_code(&out, exit::SUCCESS);
}

#[test]
fn init_over_existing_config_exits_2() {
    let (_tmp, out) = run_config(&local_yaml("'true'"), &["init"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already exists"), "{stderr}");
}

/// #300: `-V` / `--version` print version, short hash and build date
#[test]
fn version_flags_print_version_hash_and_build_date() {
    let tmp = tempfile::tempdir().unwrap();
    for flag in ["-V", "--version"] {
        let out = run_ci_tui(tmp.path(), &[flag]);
        assert_code(&out, exit::SUCCESS);
        assert_eq!(
            stdout(&out).trim_end(),
            format!("ci-tui {}", ci_tui::cli::VERSION_INFO),
            "{flag}"
        );
    }
}

/// #327's error text, spelled out here (not the production constant) so a
/// changed or generic message fails these tests
const WATCH_ERROR: &str = "--watch needs a terminal: stdout is not a TTY";

// Edge case: raw YAML, markers count how often the pre-command / check ran.
/// Local-mode config: group `g` whose pre-command appends a line to
/// `pre-ran` and check `c` running `command`
fn marker_yaml(command: &str) -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g:
    pre_commands:
      - {{ name: p, command: 'echo x >> pre-ran' }}
    checks:
      c: {{ name: C, command: '{command}' }}
"
    )
}

/// Lines in `marker` under `dir`: how often the command appending to it ran
fn runs(dir: &Path, marker: &str) -> usize {
    std::fs::read_to_string(dir.join(marker)).map_or(0, |text| text.lines().count())
}

/// Where ci-tui's stdout goes when it is not a terminal
#[derive(Clone, Copy)]
enum NoTty {
    Pipe,
    File,
}

/// Run ci-tui in `dir` with `args`, stdout piped or redirected to `out.txt`
fn run_without_tty(dir: &Path, args: &[&str], sink: NoTty) -> Output {
    let mut command = common::ci_tui_command(dir);
    command.args(args);
    if let NoTty::File = sink {
        command.stdout(std::fs::File::create(dir.join("out.txt")).unwrap());
    }
    command.output().unwrap()
}

/// #327: `--watch | cat` / `--watch > file` is a usage error, nothing runs
#[rstest::rstest]
#[case::piped(NoTty::Pipe)]
#[case::redirected(NoTty::File)]
fn watch_without_terminal_exits_2_running_nothing(#[case] sink: NoTty) {
    let tmp = common::project(&marker_yaml("echo x >> ran"), false);
    let out = run_without_tty(tmp.path(), &["--watch", "--files", "a.rs"], sink);
    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains(WATCH_ERROR), "{err}");
    for marker in ["ran", "pre-ran"] {
        assert_eq!(runs(tmp.path(), marker), 0, "{marker}");
    }
    let printed = match sink {
        NoTty::Pipe => stdout(&out),
        NoTty::File => std::fs::read_to_string(tmp.path().join("out.txt")).unwrap(),
    };
    assert_eq!(printed, "");
}

/// #327: the `--watch` error comes before the config is found or loaded,
/// like a flag conflict
#[rstest::rstest]
#[case::unparsable("checks: [not, a, map", &[])]
#[case::missing_config_file("", &["-c", "nope.yaml"])]
fn watch_without_terminal_wins_over_config_error(#[case] config: &str, #[case] extra: &[&str]) {
    let args = [&["--watch", "--files", "a.rs"], extra].concat();
    let (_tmp, out) = run_config(config, &args);
    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains(WATCH_ERROR), "{err}");
    assert!(
        !err.contains("ci-tui.yaml") && !err.contains("nope.yaml"),
        "{err}"
    );
}

/// #327: no config anywhere: the `--watch` error, not the missing-config one
#[test]
fn watch_without_terminal_wins_over_missing_config() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_ci_tui(tmp.path(), &["--watch"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains(WATCH_ERROR), "{err}");
    assert!(!err.contains("is required"), "{err}");
}

/// #327: the `--watch` error follows `--color` like console output does:
/// `always` colors it on a captured stderr, `auto` keeps that plain
#[rstest::rstest]
#[case::always("--color=always", true)]
#[case::auto("--color=auto", false)]
fn watch_without_terminal_error_follows_color_flag(#[case] flag: &str, #[case] ansi: bool) {
    let tmp = common::project(&marker_yaml("echo x >> ran"), false);
    let out = run_without_tty(tmp.path(), &["--watch", flag], NoTty::Pipe);
    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains(WATCH_ERROR), "{err:?}");
    assert_eq!(err.contains('\x1b'), ansi, "{err:?}");
}

/// #327: the `--watch` error comes before Docker preflight: a `docker` stub
/// on `PATH` logging every call stays silent (without `--watch` the same
/// project calls it)
#[test]
fn watch_without_terminal_calls_no_docker() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = common::project(&docker_yaml(""), false);
    let stub = "#!/bin/sh\necho \"$*\" >> \"$CI_TUI_TEST_DOCKER_LOG\"\n";
    write(tmp.path(), "bin/docker", stub);
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(tmp.path().join("bin/docker"), mode).unwrap();
    let path = format!(
        "{}:{}",
        tmp.path().join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let log = tmp.path().join("docker.log");
    let env = [
        ("PATH", path.as_str()),
        ("CI_TUI_TEST_DOCKER_LOG", log.to_str().unwrap()),
    ];
    let out = run_ci_tui_env(tmp.path(), &["--watch", "--files", "a.rs"], &env);
    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains(WATCH_ERROR), "{err}");
    let calls = std::fs::read_to_string(&log);
    assert!(!log.exists(), "docker called: {calls:?}");
    run_ci_tui_env(tmp.path(), &["--simple", "--files", "a.rs"], &env);
    assert!(log.exists(), "control run never called the docker stub");
}

/// `script` running `shell` (sh syntax) on a pseudo-terminal in `dir`, with
/// ci-tui's test environment, `NO_COLOR` unset and `TERM` set like a real
/// terminal (clap's own `auto` colors only with one); `-e`: its exit status
/// is the shell's
fn in_pty(dir: &Path, shell: &str) -> std::process::Command {
    let mut command = common::command_in("script", dir);
    command
        .args(["-qec", shell, "/dev/null"])
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR");
    command
}

/// The ci-tui binary, single-quoted for [`in_pty`]'s shell
fn quoted_bin() -> String {
    format!("'{}'", env!("CARGO_BIN_EXE_ci-tui"))
}

/// #327 wiring: stdout redirected, stderr on a terminal: still the usage
/// error (stdout is the stream checked), colored by the stderr decision:
/// `auto` colors it on the terminal, `--no-color` keeps it plain
#[rstest::rstest]
#[case::auto("--color=auto", true)]
#[case::no_color("--no-color", false)]
fn watch_with_only_stderr_on_terminal_exits_2(#[case] flag: &str, #[case] ansi: bool) {
    let tmp = common::project(&marker_yaml("echo x >> ran"), false);
    let shell = format!("{} --watch {flag} --files a.rs > out.txt", quoted_bin());
    let out = in_pty(tmp.path(), &shell).output().unwrap();
    assert_code(&out, exit::CONFIG_ERROR);
    // ci-tui's stderr, as the terminal showed it
    let shown = stdout(&out);
    assert!(shown.contains(WATCH_ERROR), "{shown:?}");
    assert_eq!(shown.contains('\x1b'), ansi, "{shown:?}");
    assert_eq!(runs(tmp.path(), "ran"), 0);
}

/// #327 wiring: stdout on a terminal, stderr captured: no usage error, the
/// watch TUI starts, runs the check and keeps running (simple mode would
/// exit after it)
#[test]
fn watch_with_stdout_on_terminal_starts_tui() {
    use std::process::Stdio;
    use std::time::Duration;
    let tmp = common::project(&marker_yaml("echo x >> ran"), false);
    // `--foreground`: ci-tui stays in the terminal's foreground group (raw
    // mode); the timeout only backs up the kill below
    let shell = format!(
        "exec timeout --foreground -s KILL 60 {} --watch --files a.rs 2> err.txt",
        quoted_bin()
    );
    // stdin held open: EOF there would reach the TUI's keyboard
    let mut child = in_pty(tmp.path(), &shell)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let ran = common::wait_until(Duration::from_secs(30), || runs(tmp.path(), "ran") == 1);
    std::thread::sleep(Duration::from_millis(500));
    let running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    let err = std::fs::read_to_string(tmp.path().join("err.txt")).unwrap_or_default();
    assert!(ran, "check did not run once; stderr: {err}");
    assert!(running, "ci-tui exited; stderr: {err}");
    assert!(!err.contains(WATCH_ERROR), "{err}");
}

/// `--exit-on-finish` without a terminal still runs once in simple mode
#[rstest::rstest]
#[case::passing("echo x >> ran", exit::SUCCESS)]
#[case::failing("echo x >> ran; false", exit::CHECKS_FAILED)]
fn exit_on_finish_without_terminal_runs_once(#[case] command: &str, #[case] code: i32) {
    let tmp = common::project(&marker_yaml(command), false);
    let args = ["--exit-on-finish", "--files", "a.rs"];
    let out = run_without_tty(tmp.path(), &args, NoTty::Pipe);
    assert_code(&out, code);
    for marker in ["ran", "pre-ran"] {
        assert_eq!(runs(tmp.path(), marker), 1, "{marker}");
    }
}
