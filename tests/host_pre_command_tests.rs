//! Host pre-commands end to end: a `host: true` pre-command gets the global
//! env with its own `env` on top; under `runner: local` `host` has no effect
//! and the load warns about it (stderr in console modes and `validate`, exit
//! unchanged).

use ci_tui::exit;

mod common;
use common::configs::YAML_HEAD;
use common::{assert_code, project, run_config, simple_run, stderr, stdout};

// Edge case: a host pre-command with env at both levels (global, own), which
// the shared fixtures do not set
/// Group `g`: host pre-command writing the env it sees from both sides of an
/// `&&`, then always-run check `c`; group `h`: always-run check `d`
const GROUPS: &str = r#"checks:
  g:
    pre_commands:
      - name: warmup
        host: true
        command: printf %s "$CI_TUI_G|$CI_TUI_K|$CI_TUI_P" > a.txt && printf %s "$CI_TUI_P" > b.txt
        env:
          CI_TUI_P: own
          CI_TUI_K: own
    checks:
      c:
        name: C
        command: 'true'
  h:
    checks:
      d:
        name: D
        command: 'true'
"#;

/// Local mode with global `CI_TUI_G` and `CI_TUI_K`
const LOCAL: &str = "runner: local\nlocal:\n  env:\n    CI_TUI_G: global\n    CI_TUI_K: global\n";

/// Compose mode with global `CI_TUI_G` (only loaded: no docker needed)
const DOCKER: &str = "docker:\n  project_dir: .\n  shell: sh\n  env:\n    CI_TUI_G: global\n";

/// Load warning for the host pre-command of group `g` under `runner: local`
const WARNING: &str =
    "Warning: `g.pre_commands[0]` sets `host: true`, which has no effect with `runner: local`\n";

/// Full config: `YAML_HEAD`, the `runner` section, [`GROUPS`]
fn config(runner: &str) -> String {
    format!("{YAML_HEAD}{runner}{GROUPS}")
}

/// Under `runner: local` the host pre-command runs like any other: it sees
/// `local.env` with its own `env` on top, in every command of its `&&`
#[test]
fn local_host_pre_command_gets_global_and_own_env() {
    let tmp = project(&config(LOCAL), false);

    let out = simple_run(tmp.path(), &[]);

    assert_code(&out, exit::SUCCESS);
    let read = |file: &str| std::fs::read_to_string(tmp.path().join(file)).unwrap();
    assert_eq!(read("a.txt"), "global|own|own");
    assert_eq!(read("b.txt"), "own");
    let stderr = stderr(&out);
    assert!(stderr.contains(WARNING), "{stderr}");
}

/// `validate` prints the warning on stderr, still exits 0 with `OK`
#[test]
fn validate_warns_host_pre_command_under_local() {
    let (_tmp, out) = run_config(&config(LOCAL), &["validate"]);

    assert_code(&out, exit::SUCCESS);
    let (stdout, stderr) = (stdout(&out), stderr(&out));
    assert!(stdout.starts_with("OK: "), "{stdout}");
    assert!(stderr.contains(WARNING), "{stderr}");
}

/// Console modes warn on stderr (stdout stays clean), taken before
/// `--group` narrowing: group `g` is left out, its pre-command still named
#[test]
fn list_warns_host_pre_command_of_narrowed_out_group() {
    let args = ["--list", "--files", "a.rs", "--group", "h"];
    let (_tmp, out) = run_config(&config(LOCAL), &args);

    assert_code(&out, exit::SUCCESS);
    let (stdout, stderr) = (stdout(&out), stderr(&out));
    assert!(stderr.contains(WARNING), "{stderr}");
    assert!(!stdout.contains("host: true"), "{stdout}");
}

/// Console modes print the warning before changed-file detection: a git
/// failure after the load (outside a repo) still shows it
#[test]
fn list_warns_host_pre_command_before_git_failure() {
    let (_tmp, out) = run_config(&config(LOCAL), &["--list"]);

    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains(WARNING), "{stderr}");
}

/// Guard: in docker mode `host: true` means something, no warning
#[test]
fn validate_docker_mode_host_pre_command_no_warning() {
    let (_tmp, out) = run_config(&config(DOCKER), &["validate"]);

    assert_code(&out, exit::SUCCESS);
    let stderr = stderr(&out);
    assert!(!stderr.contains("host: true"), "{stderr}");
}
