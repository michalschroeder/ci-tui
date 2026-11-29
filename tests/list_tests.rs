//! Tests for `--list` / `--dry-run`: per-check decision + reason, rendered
//! report, and an end-to-end binary run proving nothing executes.

use ci_tui::config::{CheckTriggers, CiConfig};
use ci_tui::git::{ChangedFiles, CLI_FILES_BASE_REF, STAGED_BASE_REF};
use ci_tui::list::{explain_checks, mark_cached, render, CheckExplanation, Decision};
use std::path::Path;

mod common;
use common::configs::{
    checks_test_config, grep_only_discovery_config, grep_only_discovery_yaml,
    php_files_filter_config, rust_discovery, rust_discovery_config, rust_grep_discovery_config,
    rust_project_config, CheckBuilder, ConfigBuilder, FOO_FIXTURES, FOO_TEST,
};
use common::{git, run_ci_tui, run_ci_tui_env, write, write_unreadable};

fn changed(files: &[&str], base_ref: &str) -> ChangedFiles {
    ChangedFiles {
        files: files.iter().map(|s| s.to_string()).collect(),
        base_ref: base_ref.to_string(),
        ..Default::default()
    }
}

/// `--list` reason of a check marked `on_demand: true`
const ON_DEMAND_REASON: &str = "on_demand: manual trigger only ('t' in TUI)";

fn find<'a>(explained: &'a [CheckExplanation], id: &str) -> &'a CheckExplanation {
    explained
        .iter()
        .find(|e| e.id == id)
        .unwrap_or_else(|| panic!("check `{id}` missing"))
}

// ---------------------------------------------------------------------------
// explain_checks: decisions (criterion 4) and reasons (criterion 5)
// ---------------------------------------------------------------------------

#[test]
fn every_check_listed_once_in_config_group_order() {
    let config = checks_test_config();
    let explained = explain_checks(&config, &changed(&["src/A.php"], "main"), Path::new("."));
    let ids: Vec<(&str, &str)> = explained
        .iter()
        .map(|e| (e.group.as_str(), e.id.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("warmup", "cache-warmup"),
            ("fast", "php-lint"),
            ("fast", "yaml-lint"),
            ("analysis", "phpstan"),
            ("tests", "phpunit"),
        ]
    );
}

#[test]
fn always_run_check_reason() {
    let config = checks_test_config();
    let explained = explain_checks(&config, &changed(&[], "main"), Path::new("."));
    let e = find(&explained, "cache-warmup");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(e.reasons, vec!["no triggers: always runs"]);
}

#[test]
fn file_pattern_match_reason_lists_pattern_and_files() {
    let config = checks_test_config();
    let cf = changed(&["src/A.php", "README.txt", "src/B.php"], "main");
    let explained = explain_checks(&config, &cf, Path::new("."));
    let e = find(&explained, "php-lint");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(
        e.reasons,
        vec!["file_pattern `php` matched: src/A.php, src/B.php"]
    );
}

#[test]
fn file_pattern_no_match_with_files_placeholder_is_skipped() {
    let config = checks_test_config();
    let explained = explain_checks(&config, &changed(&["src/A.php"], "main"), Path::new("."));
    let e = find(&explained, "yaml-lint");
    assert_eq!(e.decision, Some(Decision::Skipped));
    assert_eq!(
        e.reasons,
        vec!["file_pattern `yaml`: no changed file matched"]
    );
}

#[test]
fn file_pattern_no_match_without_placeholder_is_on_demand() {
    // `cargo clippy` has no `{files}` — UI offers a manual 't' trigger
    let config = rust_project_config();
    let explained = explain_checks(&config, &changed(&[], "main"), Path::new("."));
    let e = find(&explained, "clippy");
    assert_eq!(e.decision, Some(Decision::OnDemand));
    assert_eq!(
        e.reasons,
        vec![
            "file_pattern `rust`: no changed file matched",
            "manual trigger only ('t' in TUI)",
        ]
    );
}

#[test]
fn empty_triggers_block_is_listed_as_excluded() {
    // Edge case: `triggers: {}` — determine_checks drops it; --list shows it
    // as excluded, outside the run / on-demand / skipped counts
    let mut check = CheckBuilder::new("Never", "never").build();
    check.triggers = Some(CheckTriggers::default());
    let config = ConfigBuilder::new().with_check("g", "never", check).build();
    let cf = changed(&["a.rs"], "main");
    let explained = explain_checks(&config, &cf, Path::new("."));
    let e = find(&explained, "never");
    assert_eq!(e.decision, None);
    assert_eq!(
        e.reasons,
        vec!["empty triggers block (no file_pattern / test_discovery): never runs"]
    );
    let out = render(&config, &cf, None, &explained);
    assert!(out.contains("excluded   never  Never\n"), "{out}");
    assert!(
        out.contains("0 run, 0 cached, 0 on-demand, 0 skipped (nothing executed)"),
        "{out}"
    );
}

#[test]
fn test_discovery_found_tests_reason() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(tmp.path().join("tests/foo_test.rs"), "").unwrap();
    let explained = explain_checks(
        &rust_discovery_config(),
        &changed(&["src/foo.rs"], "main"),
        tmp.path(),
    );
    let e = find(&explained, "unit");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(
        e.reasons,
        vec!["test_discovery `rust_src` (src/foo.rs): discovered tests: tests/foo_test.rs"]
    );
}

/// A deleted source discovers its tests; the reason marks it deleted
#[test]
fn test_discovery_from_a_deleted_source_reason() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(tmp.path().join("tests/foo_test.rs"), "").unwrap();
    let cf = ChangedFiles {
        deleted: vec!["src/foo.rs".to_string()],
        ..changed(&["src/bar.rs"], "main")
    };
    let explained = explain_checks(&rust_discovery_config(), &cf, tmp.path());
    let e = find(&explained, "unit");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(
        e.reasons,
        vec!["test_discovery `rust_src` (src/bar.rs, deleted: src/foo.rs): discovered tests: tests/foo_test.rs"]
    );
}

/// D1 reasons: deleted matches named, with the no-files fallback when no
/// existing file is left for `{files}`
#[test]
fn file_pattern_deleted_match_reasons() {
    let config = checks_test_config();
    let cf = ChangedFiles {
        deleted: vec!["src/Gone.php".to_string()],
        ..changed(&["config/a.yaml"], "main")
    };
    let explained = explain_checks(&config, &cf, Path::new("."));
    let e = find(&explained, "php-lint");
    assert_eq!(e.decision, Some(Decision::Skipped));
    assert_eq!(
        e.reasons,
        vec!["file_pattern `php` matched deleted: src/Gone.php; command needs {files}"]
    );

    let cf = ChangedFiles {
        deleted: vec!["src/Gone.php".to_string()],
        ..changed(&["src/A.php"], "main")
    };
    let explained = explain_checks(&config, &cf, Path::new("."));
    assert_eq!(
        find(&explained, "php-lint").reasons,
        vec!["file_pattern `php` matched: src/A.php; deleted: src/Gone.php"]
    );
}

/// Matches `files_filter` dropped next to deleted ones: the dropped are
/// the changed matches, not every match
#[test]
fn file_pattern_dropped_and_deleted_reason() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cf = ChangedFiles {
        deleted: vec![FOO_TEST.to_string()],
        ..changed(&FOO_FIXTURES, "main")
    };
    let explained = explain_checks(&php_files_filter_config(), &cf, tmp.path());
    let unit = find(&explained, "unit");
    assert_eq!(unit.decision, Some(Decision::Skipped));
    assert_eq!(
        unit.reasons[0],
        format!(
            "file_pattern `linter_tests`: every changed match dropped by files_filter; \
             deleted: {FOO_TEST}; command needs {{files}}"
        )
    );
}

#[test]
fn render_lists_deleted_files_after_changed_files() {
    let cf = ChangedFiles {
        deleted: vec!["src/Gone.php".to_string()],
        ..changed(&["src/A.php"], "main")
    };
    let out = render_for(&cf, None);
    assert!(
        out.contains("Changed files (1):\n  src/A.php\nDeleted files (1):\n  src/Gone.php\n"),
        "{out}"
    );
    let out = render_for(&changed(&["src/A.php"], "main"), None);
    assert!(!out.contains("Deleted files"), "{out}");
}

#[test]
fn test_discovery_grep_failure_reason_is_warning() {
    let tmp = tempfile::TempDir::new().unwrap();
    if !write_unreadable(tmp.path(), "tests/locked.rs") {
        return; // root reads it anyway
    }
    let config = rust_grep_discovery_config("{basename}");

    let explained = explain_checks(&config, &changed(&["src/foo.rs"], "main"), tmp.path());
    let reasons = &find(&explained, "a").reasons;
    assert!(
        reasons.iter().any(|r| r.starts_with(
            "warning: test discovery: search in `tests` failed: locked.rs: Permission denied"
        )),
        "{reasons:?}"
    );
}

/// #273 repro: `[id]` in the changed file name is literal, not a class
#[test]
fn test_discovery_grep_placeholder_is_literal() {
    let tmp = tempfile::TempDir::new().unwrap();
    write(
        tmp.path(),
        "tests/a.test.ts",
        "import P from '../pages/[id]'\n",
    );
    write(tmp.path(), "tests/b.test.ts", "import d from '../lib/d'\n");
    let config = grep_only_discovery_config("^pages/", "from '.*/{basename}'");

    let explained = explain_checks(&config, &changed(&["pages/[id].tsx"], "main"), tmp.path());
    assert_eq!(
        find(&explained, "c").reasons,
        vec!["test_discovery `src` (pages/[id].tsx): discovered tests: tests/a.test.ts"]
    );
}

/// `--list --files src/UserService.php` with `tests/UserServiceTest.php`
/// declaring `class UserServiceTest`, run with `env`; stdout
fn list_user_service(pattern: &str, env: &[(&str, &str)]) -> String {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("ci-tui.yaml"),
        grep_only_discovery_yaml(pattern),
    )
    .unwrap();
    write(
        tmp.path(),
        "tests/UserServiceTest.php",
        "<?php\nclass UserServiceTest extends TestCase {}\n",
    );
    let out = run_ci_tui_env(
        tmp.path(),
        &["--list", "--files", "src/UserService.php"],
        env,
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

const USER_SERVICE_FOUND: &str =
    "test_discovery `src` (src/UserService.php): discovered tests: tests/UserServiceTest.php";

/// #273: the documented example pattern (Rust regex `\s+`) discovers the test
#[test]
fn binary_list_docs_grep_example_discovers_test() {
    let stdout = list_user_service(r"class\s+\w*{basename}Test", &[]);
    assert!(stdout.contains(USER_SERVICE_FOUND), "{stdout}");
}

/// #273: discovery matches in-process; no `grep` on `PATH` is needed
#[test]
fn binary_list_grep_search_needs_no_grep_binary() {
    let empty = tempfile::TempDir::new().unwrap();
    let stdout = list_user_service(
        "{basename}Test",
        &[("PATH", empty.path().to_str().unwrap())],
    );
    assert!(stdout.contains(USER_SERVICE_FOUND), "{stdout}");
}

#[test]
fn test_discovery_no_tests_reasons() {
    let tmp = tempfile::TempDir::new().unwrap();
    let explained = explain_checks(
        &rust_discovery_config(),
        &changed(&["src/foo.rs"], "main"),
        tmp.path(),
    );

    let unit = find(&explained, "unit");
    assert_eq!(unit.decision, Some(Decision::Skipped));
    assert_eq!(
        unit.reasons,
        vec!["test_discovery `rust_src` (src/foo.rs): no tests found; command needs {files}"]
    );

    let slow = find(&explained, "slow");
    assert_eq!(slow.decision, Some(Decision::OnDemand));
    assert_eq!(
        slow.reasons,
        vec![
            "test_discovery `rust_src` (src/foo.rs): no tests found",
            ON_DEMAND_REASON,
        ]
    );

    let suite = find(&explained, "suite");
    assert_eq!(suite.decision, Some(Decision::Run));
    assert_eq!(
        suite.reasons,
        vec!["test_discovery `rust_src` (src/foo.rs): no tests found; runs full command (no {files})"]
    );
}

#[test]
fn test_discovery_no_tests_with_file_pattern_match_runs() {
    // file_pattern match decides the run; no-tests fallback doesn't apply
    let tmp = tempfile::TempDir::new().unwrap();
    let explained = explain_checks(
        &rust_discovery_config(),
        &changed(&["src/foo.rs"], "main"),
        tmp.path(),
    );
    let e = find(&explained, "mixed");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(
        e.reasons,
        vec![
            "file_pattern `rust_src` matched: src/foo.rs",
            "test_discovery `rust_src` (src/foo.rs): no tests found",
        ]
    );
}

#[test]
fn test_discovery_no_sources_reason() {
    let tmp = tempfile::TempDir::new().unwrap();
    let explained = explain_checks(
        &rust_discovery_config(),
        &changed(&["README.txt"], "main"),
        tmp.path(),
    );
    let e = find(&explained, "unit");
    assert_eq!(e.decision, Some(Decision::Skipped));
    assert_eq!(
        e.reasons,
        vec!["test_discovery `rust_src`: no changed file matched"]
    );
}

#[test]
fn files_filter_dropping_every_match_is_explained() {
    // Only fixtures changed: `file_pattern` matched them, files_filter drops all
    let fixtures = FOO_FIXTURES;
    let tmp = tempfile::TempDir::new().unwrap();
    let explained = explain_checks(
        &php_files_filter_config(),
        &changed(&fixtures, "main"),
        tmp.path(),
    );
    let dropped = format!(
        "files_filter `Test\\.php$` dropped: {}",
        fixtures.join(", ")
    );
    let reasons = |fallback: &str| {
        vec![
            format!("file_pattern `linter_tests`: every changed match dropped by files_filter; {fallback}"),
            "test_discovery `linter_src`: no changed file matched".to_string(),
            dropped.clone(),
        ]
    };
    let unit = find(&explained, "unit");
    assert_eq!(unit.decision, Some(Decision::Skipped));
    assert_eq!(unit.reasons, reasons("command needs {files}"));
    let suite = find(&explained, "suite");
    assert_eq!(suite.decision, Some(Decision::Run));
    assert_eq!(suite.reasons, reasons("runs full command (no {files})"));
    let slow = find(&explained, "slow");
    assert_eq!(slow.decision, Some(Decision::OnDemand));
    assert_eq!(
        slow.reasons,
        vec![
            "file_pattern `linter_tests`: every changed match dropped by files_filter".to_string(),
            "test_discovery `linter_src`: no changed file matched".to_string(),
            dropped,
            ON_DEMAND_REASON.to_string(),
        ]
    );
}

/// `on_demand: true` check `od` (`slow {files}`, group `tests`) with the
/// triggers `with` adds; file pattern `rust_src`, discovery [`rust_discovery`]
fn on_demand_config(with: fn(CheckBuilder) -> CheckBuilder) -> CiConfig {
    let check = with(CheckBuilder::new("Od", "slow {files}")).on_demand();
    ConfigBuilder::new()
        .with_file_pattern("rust_src", r"^src/.*\.rs$", None)
        .with_check("tests", "od", check.build())
        .build()
}

/// #267: `on_demand: true` is on-demand whatever its triggers matched; the
/// reasons keep the match facts, no fallback, plus why it waits.
/// `tests/foo_test.rs` exists, `src/bar.rs` has no test.
#[rstest::rstest]
#[case::no_triggers(|c: CheckBuilder| c, &["src/foo.rs"], &["no triggers"])]
#[case::file_pattern_matched(
    |c: CheckBuilder| c.with_file_pattern_trigger("rust_src"),
    &["src/foo.rs"],
    &["file_pattern `rust_src` matched: src/foo.rs"]
)]
#[case::file_pattern_unmatched(
    |c: CheckBuilder| c.with_file_pattern_trigger("rust_src"),
    &["README.md"],
    &["file_pattern `rust_src`: no changed file matched"]
)]
#[case::files_filter_drops_every_match(
    |c: CheckBuilder| c.with_file_pattern_trigger("rust_src").with_files_filter(r"_test\.rs$"),
    &["src/foo.rs"],
    &[
        "file_pattern `rust_src`: every changed match dropped by files_filter",
        "files_filter `_test\\.rs$` dropped: src/foo.rs",
    ]
)]
#[case::tests_found(
    |c: CheckBuilder| c.with_test_discovery(rust_discovery()),
    &["src/foo.rs"],
    &["test_discovery `rust_src` (src/foo.rs): discovered tests: tests/foo_test.rs"]
)]
#[case::no_tests(
    |c: CheckBuilder| c.with_test_discovery(rust_discovery()),
    &["src/bar.rs"],
    &["test_discovery `rust_src` (src/bar.rs): no tests found"]
)]
#[case::matched_and_no_tests(
    |c: CheckBuilder| c.with_file_pattern_trigger("rust_src").with_test_discovery(rust_discovery()),
    &["src/bar.rs"],
    &[
        "file_pattern `rust_src` matched: src/bar.rs",
        "test_discovery `rust_src` (src/bar.rs): no tests found",
    ]
)]
fn on_demand_check_is_listed_on_demand_for_its_flag(
    #[case] with: fn(CheckBuilder) -> CheckBuilder,
    #[case] files: &[&str],
    #[case] facts: &[&str],
) {
    let tmp = tempfile::TempDir::new().unwrap();
    write(tmp.path(), "tests/foo_test.rs", "");
    let config = on_demand_config(with);
    let cf = changed(files, "main");

    let explained = explain_checks(&config, &cf, tmp.path());

    let e = find(&explained, "od");
    assert_eq!(e.decision, Some(Decision::OnDemand));
    let mut expected: Vec<&str> = facts.to_vec();
    expected.push(ON_DEMAND_REASON);
    assert_eq!(e.reasons, expected);
    let out = render(&config, &cf, None, &explained);
    assert!(
        out.contains("0 run, 0 cached, 1 on-demand, 0 skipped (nothing executed)"),
        "{out}"
    );
}

#[test]
fn files_filter_reason_lists_only_kept_matches() {
    // Test and fixtures changed: `matched` shows only the kept test
    let mut changed_paths = vec![FOO_TEST];
    changed_paths.extend(FOO_FIXTURES);
    let tmp = tempfile::TempDir::new().unwrap();
    let explained = explain_checks(
        &php_files_filter_config(),
        &changed(&changed_paths, "main"),
        tmp.path(),
    );
    let e = find(&explained, "unit");
    assert_eq!(e.decision, Some(Decision::Run));
    assert_eq!(
        e.reasons[0],
        format!("file_pattern `linter_tests` matched: {FOO_TEST}")
    );
}

// ---------------------------------------------------------------------------
// render: base ref + changed files header (criteria 2, 3)
// ---------------------------------------------------------------------------

fn render_for(cf: &ChangedFiles, base_override: Option<&str>) -> String {
    let config = checks_test_config(); // git.base_branch: development
    let explained = explain_checks(&config, cf, Path::new("."));
    render(&config, cf, base_override, &explained)
}

#[test]
fn render_lists_changed_files_and_checks_by_group() {
    let out = render_for(
        &changed(&["src/A.php", "x.yaml"], "origin/development"),
        None,
    );
    assert!(
        out.contains("Changed files (2):\n  src/A.php\n  x.yaml\n"),
        "{out}"
    );
    assert!(out.contains("Cache Warmup\n"), "{out}");
    assert!(out.contains("Fast Checks\n"), "{out}");
    assert!(
        out.contains("run        php-lint  PHP syntax check\n"),
        "{out}"
    );
    assert!(
        out.contains("  - file_pattern `php` matched: src/A.php\n"),
        "{out}"
    );
    assert!(out.contains("skipped    phpunit  PHPUnit\n"), "{out}");
    assert!(
        out.contains("4 run, 0 cached, 0 on-demand, 1 skipped (nothing executed)"),
        "{out}"
    );
}

#[test]
fn render_marks_fresh_run_checks_cached() {
    let config = checks_test_config();
    let cf = changed(&["src/A.php", "x.yaml"], "origin/development");
    let mut explained = explain_checks(&config, &cf, Path::new("."));
    // phpunit is skipped: only `Run` checks can be cached
    mark_cached(&mut explained, &["php-lint", "phpunit"]);
    let out = render(&config, &cf, None, &explained);
    assert!(
        out.contains("cached     php-lint  PHP syntax check\n"),
        "{out}"
    );
    assert!(out.contains("skipped    phpunit  PHPUnit\n"), "{out}");
    assert!(
        out.contains("3 run, 1 cached, 0 on-demand, 1 skipped (nothing executed)"),
        "{out}"
    );
}

#[test]
fn render_no_changed_files() {
    let out = render_for(&changed(&[], "origin/development"), None);
    assert!(out.contains("Changed files (0): none\n"), "{out}");
}

#[rstest::rstest]
#[case::config(
    "origin/development",
    None,
    "origin/development (git.base_branch `development`)"
)]
#[case::fallback(
    "HEAD~1",
    None,
    "HEAD~1 (fallback: git.base_branch `development` not found)"
)]
#[case::override_("v1.0", Some("v1.0"), "v1.0 (--base)")]
#[case::files_bypass(CLI_FILES_BASE_REF, None, "none (git bypassed: --files)")]
#[case::staged(STAGED_BASE_REF, None, "none (git index: --staged)")]
fn render_base_ref_line(
    #[case] base_ref: &str,
    #[case] base_override: Option<&str>,
    #[case] expected: &str,
) {
    let out = render_for(&changed(&[], base_ref), base_override);
    assert!(out.starts_with(&format!("Base ref: {expected}\n")), "{out}");
}

// ---------------------------------------------------------------------------
// Binary: nothing executes, exit 0 (criteria 1, 6, 7)
// ---------------------------------------------------------------------------

// Edge case: the binary reads a YAML file from disk, so this config stays raw
// YAML (builder fixtures produce `CiConfig` only).
/// Local-mode config whose pre_command and check would each create a marker file
const MARKER_CONFIG: &str = r#"version: 2
runner: local
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rust:
    pattern: '\.rs$'
ignore_patterns:
  - '\.md$'
checks:
  build:
    pre_commands:
      - name: Pre
        command: touch pre_ran
    checks:
      marker:
        name: Marker
        command: touch check_ran {files}
        triggers:
          file_pattern: rust
"#;

#[rstest::rstest]
#[case::list("--list")]
#[case::dry_run("--dry-run")]
fn binary_list_executes_nothing(#[case] flag: &str) {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("ci-tui.yaml"), MARKER_CONFIG).unwrap();
    let out = run_ci_tui(tmp.path(), &[flag, "--files", "src/a.rs", "notes.md"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("Base ref: none (git bypassed: --files)"),
        "{stdout}"
    );
    // notes.md removed by ignore_patterns
    assert!(
        stdout.contains("Changed files (1):\n  src/a.rs\n"),
        "{stdout}"
    );
    assert!(stdout.contains("run        marker  Marker"), "{stdout}");
    assert!(!tmp.path().join("pre_ran").exists(), "pre_command executed");
    assert!(!tmp.path().join("check_ran").exists(), "check executed");
}

#[test]
fn binary_staged_lists_only_index_files_minus_ignored() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    std::fs::write(root.join("ci-tui.yaml"), MARKER_CONFIG).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for file in ["src/a.rs", "src/unstaged.rs", "src/gone.rs", "notes.md"] {
        std::fs::write(root.join(file), "").unwrap();
    }
    git(root, &["add", "src/a.rs", "src/gone.rs", "notes.md"]);
    std::fs::remove_file(root.join("src/gone.rs")).unwrap();

    let out = run_ci_tui(root, &["--staged", "--list"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("Base ref: none (git index: --staged)"),
        "{stdout}"
    );
    // Untracked src/unstaged.rs and ci-tui.yaml excluded; src/gone.rs deleted
    // on disk after staging; notes.md ignored
    assert!(
        stdout.contains("Changed files (1):\n  src/a.rs\n"),
        "{stdout}"
    );
}

#[test]
fn binary_staged_outside_git_repo_exits_with_error() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("ci-tui.yaml"), MARKER_CONFIG).unwrap();
    let out = run_ci_tui(tmp.path(), &["--staged", "--list"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(ci_tui::exit::ENV_ERROR), "{stderr}");
    assert!(stderr.contains("could not read staged files"), "{stderr}");
    assert!(!stderr.contains("--staged reads the git index"), "{stderr}");
    assert!(out.stdout.is_empty(), "nothing listed on git failure");
}
