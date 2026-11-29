//! #325: `--fix` with no fix command to run says why — the config has none,
//! `--only` / `--group` left out the ones it has, or none of the checks with
//! one has a file for its `{files}` — through the real binary, exit 0 in
//! each case.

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

// Edge case: [`REPRO`] with `lint` in a group of its own, for `--group`
const TWO_GROUPS: &str = r#"version: 2
runner: local
git: {base_branch: main, fallback_branch: main}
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
  other:
    checks:
      lint: {name: Lint, command: "echo lint", triggers: {file_pattern: rust}}
"#;

const NONE_MATCHED: &str = "No fix commands apply to the changed files \
    (1 check with a fix command, no eligible files for {files}).\n";

const SELECTION_HAS_NONE: &str = "\nNo fix commands in the selected checks.\n";

/// Stdout of `--fix` plus `args` in a tempdir holding `config`, asserting exit 0
fn fix_stdout(config: &str, args: &[&str]) -> String {
    let (_tmp, out) = run_config(config, &[&["--fix"], args].concat());
    assert_code(&out, exit::SUCCESS);
    stdout(&out)
}

/// Stdout of `--fix` in a git repo (branch `main`) holding [`REPRO`] and
/// `files`, all committed, after `change` ran on it; asserts exit 0
fn fix_in_repo(files: &[&str], change: impl FnOnce(&std::path::Path)) -> String {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, "ci-tui.yaml", REPRO);
    for file in files {
        write(dir, file, "fn main() {}\n");
    }
    git(dir, &["add", "."]);
    commit(dir, "base");
    change(dir);

    let out = run_ci_tui(dir, &["--fix"]);

    assert_code(&out, exit::SUCCESS);
    stdout(&out)
}

/// With or without a filter: `--group g` selects the only group of a config
/// that has no fix command anywhere
#[rstest::rstest]
#[case::unfiltered(&[])]
#[case::group_filter(&["--group", "g"])]
fn config_without_fix_commands_says_config_has_none(#[case] filter: &[&str]) {
    let args = [&["--files", "a.rs"], filter].concat();
    let stdout = fix_stdout(&local_yaml("'true'"), &args);
    assert!(
        stdout.contains("\nNo fix commands in config.\n"),
        "{stdout}"
    );
}

#[test]
fn unmatched_change_counts_checks_with_a_fix_command() {
    let stdout = fix_stdout(REPRO, &["--files", "notes.txt"]);
    assert!(stdout.contains(NONE_MATCHED), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

#[test]
fn clean_tree_counts_checks_with_a_fix_command() {
    let stdout = fix_in_repo(&[], |_| {});
    assert!(stdout.contains("0 files changed"), "{stdout}");
    assert!(stdout.contains(NONE_MATCHED), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

/// A deleted `.rs` file fires `fmt`'s trigger but never goes into `{files}`
#[test]
fn deletion_only_says_no_eligible_files() {
    let stdout = fix_in_repo(&["a.rs"], |dir| {
        std::fs::remove_file(dir.join("a.rs")).unwrap();
    });
    assert!(stdout.contains("1 deleted"), "{stdout}");
    assert!(stdout.contains(NONE_MATCHED), "{stdout}");
}

#[test]
fn selection_without_fix_commands_says_selection_has_none() {
    let stdout = fix_stdout(REPRO, &["--only", "lint", "--files", "a.rs"]);
    assert!(stdout.contains(SELECTION_HAS_NONE), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

/// `--group` of a group without fix commands, another group has one
#[test]
fn group_without_fix_commands_says_selection_has_none() {
    let stdout = fix_stdout(TWO_GROUPS, &["--group", "other", "--files", "a.rs"]);
    assert!(stdout.contains(SELECTION_HAS_NONE), "{stdout}");
    assert!(!stdout.contains("in config"), "{stdout}");
}

/// guard: a matched fix runs and gets the summary, no no-fix message
#[test]
fn matched_fix_keeps_the_summary() {
    let stdout = fix_stdout(REPRO, &["--files", "src/a.rs"]);
    assert!(stdout.contains("✓ fmt"), "{stdout}");
    assert!(
        stdout.contains("✓ All 1 fixes passed, 1/1 verified"),
        "{stdout}"
    );
    assert!(!stdout.contains("No fix commands"), "{stdout}");
}
