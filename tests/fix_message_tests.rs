//! #325: `--fix` with no fix command to run says why — the config has none,
//! the `--only` / `--group` selection has none, or none of the checks with
//! one matched a change — through the real binary, exit 0 in each case.

use ci_tui::exit;

mod common;
use common::configs::local_yaml;
use common::{assert_code, commit, git, run_ci_tui, run_config, stdout, write};

// Edge case: the issue's repro config, read from disk by the binary (builder
// fixtures produce `CiConfig` only). `fmt` has a `{files}` fix for `.rs`
// files, `lint` none.
const REPRO: &str = r#"version: 2
runner: local
git: {base_branch: main, fallback_branch: HEAD~1}
file_patterns:
  rust: {pattern: '\.rs$'}
checks:
  quality:
    checks:
      fmt:
        name: Fmt
        command: "echo check {files}"
        fix_command: "echo fix {files}"
        triggers: {file_pattern: rust}
      lint: {name: Lint, command: "echo lint", triggers: {file_pattern: rust}}
"#;

const NONE_MATCHED: &str =
    "No fix commands apply to the changed files (1 check with a fix command, none matched).\n";

/// Stdout of `--fix` plus `args` in a tempdir holding [`REPRO`], asserting exit 0
fn fix_repro(args: &[&str]) -> String {
    let (_tmp, out) = run_config(REPRO, &[&["--fix"], args].concat());
    assert_code(&out, exit::SUCCESS);
    stdout(&out)
}

#[test]
fn config_without_fix_commands_says_config_has_none() {
    let (_tmp, out) = run_config(&local_yaml("'true'"), &["--fix", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
    let stdout = stdout(&out);
    assert!(
        stdout.contains("\nNo fix commands in config.\n"),
        "{stdout}"
    );
}

#[test]
fn unmatched_change_counts_checks_with_a_fix_command() {
    let stdout = fix_repro(&["--files", "notes.txt"]);
    assert!(stdout.contains(NONE_MATCHED), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

#[test]
fn clean_tree_counts_checks_with_a_fix_command() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, "ci-tui.yaml", REPRO);
    git(dir, &["add", "."]);
    commit(dir, "base");

    let out = run_ci_tui(dir, &["--fix"]);

    assert_code(&out, exit::SUCCESS);
    let stdout = stdout(&out);
    assert!(stdout.contains("0 files changed"), "{stdout}");
    assert!(stdout.contains(NONE_MATCHED), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

#[test]
fn selection_without_fix_commands_says_selection_has_none() {
    let stdout = fix_repro(&["--only", "lint", "--files", "a.rs"]);
    assert!(
        stdout.contains("\nNo fix commands in the selected checks.\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("in config"), "{stdout}");
}

/// guard: a matched fix runs and gets the summary, no no-fix message
#[test]
fn matched_fix_keeps_the_summary() {
    let stdout = fix_repro(&["--files", "src/a.rs"]);
    assert!(stdout.contains("✓ fmt"), "{stdout}");
    assert!(
        stdout.contains("✓ All 1 fixes passed, 1/1 verified"),
        "{stdout}"
    );
    assert!(!stdout.contains("No fix commands"), "{stdout}");
}
