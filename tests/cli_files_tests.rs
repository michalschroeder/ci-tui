//! `--files` paths (#274): normalised (`..`, `.`, symlinked dirs) relative to
//! the execution root; paths outside it dropped with a warning, missing ones
//! kept with a warning; none inside → exit 2 in every mode.

use ci_tui::exit;
use rstest::rstest;

mod common;
use common::configs::{yaml_check, YAML_HEAD};
use common::{
    assert_changed, assert_code, git, list, project, run_ci_tui, run_in, stderr, stdout, write,
};

// Edge case: local-mode config at the repo root matching `src/` sources;
// the check writes its `{files}` to `files.log` (repo root = exec root)
const CONFIG: &str = r#"version: 2
runner: local
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns: { rs: { pattern: '^src/.*\.rs$' } }
checks:
  g:
    checks:
      c: { name: C, command: "echo {files} > files.log", triggers: { file_pattern: rs } }
"#;

/// `<tmp>/repo`: a git repo with `ci-tui.yaml` = [`CONFIG`] plus `extra`,
/// `src/a.rs` and an empty `tools/`
fn repo(extra: &str) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("tools")).unwrap();
    git(&repo, &["init", "-q"]);
    write(&repo, "ci-tui.yaml", &format!("{CONFIG}{extra}"));
    write(&repo, "src/a.rs", "fn a() {}\n");
    tmp
}

/// `--list --files paths` from `<tmp>/repo/<dir>`
fn list_files(tmp: &tempfile::TempDir, dir: &str, paths: &[&str]) -> std::process::Output {
    let args = [&["--list", "--files"][..], paths].concat();
    run_in(tmp, dir, &args, &[])
}

/// [`list`] stdout of `--files paths` from `<tmp>/repo/<dir>` (exit 0)
fn listed(tmp: &tempfile::TempDir, dir: &str, paths: &[&str]) -> String {
    list(tmp, dir, &[&["--files"][..], paths].concat(), &[])
}

#[rstest]
#[case::parent("../src/a.rs")]
#[case::inner_dot("../src/./a.rs")]
#[case::down_and_up("../tools/../src/a.rs")]
fn parent_paths_resolve_into_the_repo(#[case] path: &str) {
    let tmp = repo("");
    assert_changed(&listed(&tmp, "tools", &[path]), &["src/a.rs"]);
}

#[test]
fn absolute_parent_path_runs_the_check_on_the_normalized_file() {
    // As a shell's `$PWD/../src/a.rs` gives it
    let tmp = repo("");
    let path = tmp.path().join("repo/tools/../src/a.rs");
    let out = run_in(
        &tmp,
        "tools",
        &["--simple", "--files", path.to_str().unwrap()],
        &[],
    );
    assert_code(&out, exit::SUCCESS);
    let log = std::fs::read_to_string(tmp.path().join("repo/files.log")).unwrap_or_default();
    assert_eq!(log, "src/a.rs\n", "{}", stdout(&out));
}

#[test]
fn leading_and_inner_dots_are_removed() {
    let tmp = repo("");
    assert_changed(&listed(&tmp, "", &["./src/./a.rs"]), &["src/a.rs"]);
}

#[test]
fn absolute_path_through_a_symlinked_repo_resolves() {
    let tmp = repo("");
    std::os::unix::fs::symlink(tmp.path().join("repo"), tmp.path().join("link")).unwrap();
    let linked = tmp.path().join("link/src/a.rs");
    let out = listed(&tmp, "tools", &[linked.to_str().unwrap()]);
    assert_changed(&out, &["src/a.rs"]);
}

#[rstest]
#[case::absolute("/etc/passwd")]
#[case::escaping_parents("../../outside.rs")]
fn outside_paths_are_dropped_with_a_warning(#[case] outside: &str) {
    let tmp = repo("");
    let out = list_files(&tmp, "tools", &[outside, "../src/a.rs"]);
    assert_code(&out, exit::SUCCESS);
    assert_changed(&stdout(&out), &["src/a.rs"]);
    let warning = format!("Warning: ignoring --files path outside the project: {outside}\n");
    assert!(stderr(&out).contains(&warning), "{}", stderr(&out));
}

#[test]
fn simple_mode_warns_on_stderr_only() {
    let tmp = repo("");
    let args = ["--simple", "--files", "/etc/passwd", "src/a.rs"];
    let out = run_in(&tmp, "", &args, &[]);
    assert_code(&out, exit::SUCCESS);
    let warning = "Warning: ignoring --files path outside the project: /etc/passwd";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
    assert!(!stdout(&out).contains("passwd"), "{}", stdout(&out));
}

#[test]
fn warnings_print_before_a_failing_docker_preflight() {
    // Edge case: plain image with an unset mount variable: preflight exits 3
    // before any docker command (no daemon needed)
    let docker =
        "docker:\n  image: img\n  shell: sh\n  volume_mount: ${CI_TUI_TEST_E2E_UNSET}:/app\n";
    let tmp = project(
        &format!("{YAML_HEAD}{docker}{}", yaml_check("'true'")),
        false,
    );
    let out = run_ci_tui(tmp.path(), &["--simple", "--files", "/etc/passwd", "a.rs"]);
    assert_code(&out, exit::ENV_ERROR);
    let warning = "Warning: ignoring --files path outside the project: /etc/passwd";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

#[test]
fn missing_paths_are_kept_with_a_warning() {
    let tmp = repo("");
    let out = list_files(&tmp, "tools", &["../src/new.rs", "/etc/passwd"]);
    assert_code(&out, exit::SUCCESS);
    assert_changed(&stdout(&out), &["src/new.rs"]);
    let warning = "Warning: --files path does not exist: ../src/new.rs\n";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

#[rstest]
#[case::list(&["--list"])]
#[case::simple(&["--simple"])]
#[case::fix(&["--fix"])]
#[case::json(&["--format", "json"])]
#[case::piped_default(&[])]
fn all_paths_outside_exit_2(#[case] mode: &[&str]) {
    let tmp = repo("");
    let args = [mode, &["--files", "/etc/passwd", "../../x.rs"]].concat();
    let out = run_in(&tmp, "tools", &args, &[]);
    assert_code(&out, exit::CONFIG_ERROR);
    let root = tmp.path().join("repo");
    let error = format!("no --files path is inside the project ({})", root.display());
    let stderr = stderr(&out);
    assert!(stderr.contains(&error), "{stderr}");
    assert!(
        stderr.contains("outside the project: /etc/passwd"),
        "{stderr}"
    );
    assert!(!root.join("files.log").exists(), "nothing ran: {stderr}");
}

#[test]
fn root_only_exits_2() {
    let tmp = repo("");
    let out = list_files(&tmp, "", &["."]);
    assert_code(&out, exit::CONFIG_ERROR);
}

#[test]
fn paths_dropped_by_ignore_patterns_do_not_exit_2() {
    // Filtering, not a mistyped path; the pattern sees the normalised path
    let tmp = repo("ignore_patterns: ['^src/']\n");
    let out = listed(&tmp, "tools", &["../src/a.rs"]);
    assert!(out.contains("Changed files (0)"), "{out}");
}

#[test]
fn duplicates_after_normalization_appear_once() {
    let tmp = repo("");
    write(&tmp.path().join("repo"), "src/b.rs", "");
    let paths = ["src/b.rs", "src/a.rs", "./src/b.rs", "src/../src/a.rs"];
    assert_changed(&listed(&tmp, "", &paths), &["src/b.rs", "src/a.rs"]);
}

#[test]
fn the_root_itself_is_dropped_with_a_warning() {
    let tmp = repo("");
    let out = list_files(&tmp, "", &[".", "src/a.rs"]);
    assert_code(&out, exit::SUCCESS);
    assert_changed(&stdout(&out), &["src/a.rs"]);
    let warning = "Warning: ignoring --files path naming the project root, not a file: .\n";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}
