//! Deleted files (#270): paths deleted on the branch, in the working tree or
//! in the index fire the triggers they match and count for the result cache,
//! but never reach `{files}`. Real git repos, the binary end to end.

// Test code: nesting limit targets production code (see src/lib.rs)
#![allow(clippy::excessive_nesting)]

mod common;

use ci_tui::exit;
use common::{assert_changed, assert_code, commit, git, run_ci_tui, run_ci_tui_env, stdout, write};
use std::path::Path;

// Edge case: the binary reads a YAML file from disk, so configs stay raw
// YAML. The issue's repro: `build` needs both files and takes no `{files}`,
// `lint` logs each file it gets (in the git dir: no changed file).
const CONFIG: &str = r#"version: 2
runner: local
local:
  shell: sh
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rs:
    pattern: '^src/.*\.rs$'
checks:
  g:
    checks:
      build:
        name: Build
        command: "test -f src/a.rs && test -f src/b.rs"
        triggers:
          file_pattern: rs
      lint:
        name: Lint
        command: "printf '[%s]\n' {files} >> .git/lint.log"
        triggers:
          file_pattern: rs
"#;

/// Repo on `main` committing the config, `src/a.rs` and `src/b.rs`
fn base_repo() -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, "ci-tui.yaml", CONFIG);
    write(dir, "src/a.rs", "fn a() {}\n");
    write(dir, "src/b.rs", "fn b() {}\n");
    git(dir, &["add", "."]);
    commit(dir, "base");
    tmp
}

/// Commit everything in `dir` on a new `feature` branch after `change`
fn commit_feature(dir: &Path, change: impl FnOnce(&Path)) {
    git(dir, &["checkout", "-q", "-b", "feature"]);
    change(dir);
    git(dir, &["add", "-A"]);
    commit(dir, "feature");
}

fn remove(dir: &Path, path: &str) {
    std::fs::remove_file(dir.join(path)).unwrap();
}

/// [`base_repo`] whose `feature` branch deletes `src/b.rs`
fn deleted_on_branch() -> tempfile::TempDir {
    let tmp = base_repo();
    commit_feature(tmp.path(), |dir| remove(dir, "src/b.rs"));
    tmp
}

/// What `lint` was given, one `[path]` per line
fn lint_log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(".git/lint.log")).unwrap_or_default()
}

fn simple(dir: &Path, extra: &[&str]) -> std::process::Output {
    run_ci_tui(dir, &[&["--simple", "--no-color"], extra].concat())
}

/// `--list` stdout (exit 0)
fn list(dir: &Path, extra: &[&str]) -> String {
    let out = run_ci_tui(dir, &[&["--list", "--no-color"], extra].concat());
    assert_code(&out, exit::SUCCESS);
    stdout(&out)
}

/// The `--list` reason lines of check `id`
fn reasons(list: &str, id: &str) -> Vec<String> {
    let mut lines = list
        .lines()
        .skip_while(|l| !l.contains(&format!(" {id}  ")));
    lines
        .next()
        .unwrap_or_else(|| panic!("{id} missing: {list}"));
    lines
        .take_while(|l| l.starts_with("      - "))
        .map(|l| l.trim_start_matches("      - ").to_string())
        .collect()
}

/// Assert `--list` stdout names no changed file and only `src/b.rs` deleted
fn assert_only_b_deleted(list: &str) {
    assert!(list.contains("Changed files (0): none\n"), "{list}");
    assert!(list.contains("Deleted files (1):\n  src/b.rs\n"), "{list}");
}

/// Assert `--list` stdout names exactly `files` changed and no deletion
fn assert_changed_only(list: &str, files: &[&str]) {
    assert_changed(list, files);
    assert!(!list.contains("Deleted files"), "{list}");
}

/// `--list` decision label of check `id`
fn decision(list: &str, id: &str) -> String {
    let line = list.lines().find(|l| l.contains(&format!(" {id}  ")));
    let line = line.unwrap_or_else(|| panic!("{id} missing: {list}"));
    line.split_whitespace().next().unwrap().to_string()
}

#[test]
fn deletion_only_branch_runs_the_matching_check() {
    let tmp = deleted_on_branch();
    let out = simple(tmp.path(), &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stdout = stdout(&out);
    assert!(stdout.contains("✗ build"), "{stdout}");
    assert!(!stdout.contains("All 0 checks passed"), "{stdout}");
    assert!(
        stdout.contains("0 files changed, 1 deleted vs main"),
        "{stdout}"
    );
}

#[test]
fn deletion_only_match_lists_deleted_files_and_d1_fallbacks() {
    let tmp = deleted_on_branch();
    let list = list(tmp.path(), &[]);
    assert_only_b_deleted(&list);
    assert_eq!(decision(&list, "build"), "run");
    assert_eq!(
        reasons(&list, "build"),
        ["file_pattern `rs` matched deleted: src/b.rs; runs full command (no {files})"]
    );
    assert_eq!(decision(&list, "lint"), "skipped");
    assert_eq!(
        reasons(&list, "lint"),
        ["file_pattern `rs` matched deleted: src/b.rs; command needs {files}"]
    );
}

#[test]
fn existing_and_deleted_matches_run_with_the_existing_files_only() {
    let tmp = base_repo();
    commit_feature(tmp.path(), |dir| {
        write(dir, "src/a.rs", "fn a() { changed() }\n");
        remove(dir, "src/b.rs");
    });
    let out = simple(tmp.path(), &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    assert_eq!(lint_log(tmp.path()), "[src/a.rs]\n");
    let stdout = stdout(&out);
    assert!(
        stdout.contains("1 files changed, 1 deleted vs main"),
        "{stdout}"
    );
    let list = list(tmp.path(), &["--no-cache"]);
    assert_eq!(
        reasons(&list, "lint"),
        ["file_pattern `rs` matched: src/a.rs; deleted: src/b.rs"]
    );
}

/// A path changed on the branch, then deleted in the working tree (`rm`)
/// or in the index (`git rm`)
#[rstest::rstest]
#[case::unstaged(&["rm"])]
#[case::staged(&["git", "rm", "-q"])]
fn branch_change_deleted_in_the_worktree_is_a_deletion(#[case] how: &[&str]) {
    let tmp = base_repo();
    let dir = tmp.path();
    commit_feature(dir, |dir| write(dir, "src/b.rs", "fn b() { changed() }\n"));
    match how {
        ["rm"] => remove(dir, "src/b.rs"),
        git_rm => git(dir, &[&git_rm[1..], &["src/b.rs"]].concat()),
    }

    let out = simple(dir, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    assert!(!lint_log(dir).contains("[src/b.rs]"), "{}", lint_log(dir));
    let text = stdout(&out);
    assert!(
        text.contains("0 files changed, 1 deleted vs main"),
        "{text}"
    );
    assert_only_b_deleted(&list(dir, &[]));

    let json = run_ci_tui(dir, &["--format", "json"]);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(doc["changed_files"], 0);
    assert_eq!(doc["deleted_files"], 1);
}

#[test]
fn staged_deletion_alone_selects_its_checks() {
    let tmp = base_repo();
    git(tmp.path(), &["rm", "-q", "src/b.rs"]);
    let out = simple(tmp.path(), &["--staged"]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stdout = stdout(&out);
    assert!(stdout.contains("✗ build"), "{stdout}");
    assert!(stdout.contains("0 files changed, 1 deleted vs"), "{stdout}");
}

#[test]
fn staged_change_deleted_on_disk_is_a_deletion() {
    let tmp = base_repo();
    write(tmp.path(), "src/b.rs", "fn b() { changed() }\n");
    git(tmp.path(), &["add", "src/b.rs"]);
    remove(tmp.path(), "src/b.rs");
    let list = list(tmp.path(), &["--staged"]);
    assert_only_b_deleted(&list);
}

#[test]
fn staged_untracking_of_a_file_still_on_disk_is_a_change() {
    let tmp = base_repo();
    git(tmp.path(), &["rm", "-q", "--cached", "src/b.rs"]);
    let list = list(tmp.path(), &["--staged"]);
    assert_changed_only(&list, &["src/b.rs"]);
}

/// git's rename detection on, whatever the user's config
const DIFF_RENAMES: [(&str, &str); 3] = [
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "diff.renames"),
    ("GIT_CONFIG_VALUE_0", "true"),
];

/// The old path of a committed or staged rename is a deletion
#[rstest::rstest]
#[case::committed(&[])]
#[case::staged(&["--staged"])]
fn renamed_files_old_path_is_a_deletion(#[case] extra: &[&str]) {
    let tmp = base_repo();
    let dir = tmp.path();
    let rename = |dir: &Path| git(dir, &["mv", "src/b.rs", "src/c.rs"]);
    match extra {
        [] => commit_feature(dir, rename),
        _ => rename(dir),
    }

    let args = [&["--list", "--no-color"], extra].concat();
    let out = run_ci_tui_env(dir, &args, &DIFF_RENAMES);
    assert_code(&out, exit::SUCCESS);
    let list = stdout(&out);
    assert_changed(&list, &["src/c.rs"]);
    assert!(list.contains("Deleted files (1):\n  src/b.rs\n"), "{list}");
}

/// guard: a path deleted on the branch but on disk again is a changed file
#[test]
fn branch_deletion_recreated_on_disk_is_a_change() {
    let tmp = deleted_on_branch();
    write(tmp.path(), "src/b.rs", "fn b() { again() }\n");
    let list = list(tmp.path(), &[]);
    assert_changed_only(&list, &["src/b.rs"]);
}

/// guard: a tracked symlink whose target is missing exists (as a link)
#[cfg(unix)]
#[test]
fn dangling_symlink_is_a_change() {
    let tmp = base_repo();
    commit_feature(tmp.path(), |dir| {
        std::os::unix::fs::symlink("gone.rs", dir.join("src/link.rs")).unwrap();
    });
    let list = list(tmp.path(), &[]);
    assert_changed_only(&list, &["src/link.rs"]);
}

#[test]
fn ignored_deletions_are_dropped() {
    let tmp = deleted_on_branch();
    let config = format!("{CONFIG}ignore_patterns: ['^src/b\\.rs$']\n");
    write(tmp.path(), "ci-tui.yaml", &config);
    let list = list(tmp.path(), &[]);
    assert!(!list.contains("Deleted files"), "{list}");
    assert_eq!(decision(&list, "build"), "on-demand");
}

/// Repro (b): a pass cached for an edit is not served once a file the check
/// matches is deleted
#[test]
fn deleting_a_matched_file_invalidates_a_cached_pass() {
    let tmp = base_repo();
    let dir = tmp.path();
    write(dir, "src/a.rs", "fn a() {}\n// x\n");
    assert_code(&simple(dir, &[]), exit::SUCCESS);
    assert!(stdout(&simple(dir, &[])).contains("✓ build cached"));

    remove(dir, "src/b.rs");
    let out = simple(dir, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stdout = stdout(&out);
    assert!(!stdout.contains("build cached"), "{stdout}");
    assert!(stdout.contains("✗ build"), "{stdout}");
}

/// A pass recorded while a file was deleted is not served once it is back
#[test]
fn restoring_a_deleted_file_does_not_serve_its_pass() {
    let tmp = base_repo();
    let dir = tmp.path();
    // Edge case: `absent` passes only while `src/b.rs` is gone
    let config = CONFIG.replace("test -f src/a.rs && test -f src/b.rs", "test ! -e src/b.rs");
    write(dir, "ci-tui.yaml", &config);
    git(dir, &["add", "."]);
    commit(dir, "absent");
    write(dir, "src/a.rs", "fn a() {}\n// x\n");
    remove(dir, "src/b.rs");
    assert_code(&simple(dir, &[]), exit::SUCCESS);

    git(dir, &["checkout", "-q", "--", "src/b.rs"]);
    let out = simple(dir, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    assert!(!stdout(&out).contains("build cached"), "{}", stdout(&out));
}

/// Replace tracked file `src/b.rs` with a directory holding a README (no
/// `.rs` file: nothing under it matches the old file's trigger)
fn b_replaced_by_dir(dir: &Path) {
    git(dir, &["rm", "-q", "src/b.rs"]);
    write(dir, "src/b.rs/README.md", "now a dir\n");
    git(dir, &["add", "-A"]);
}

/// A file replaced by a directory on the branch is a deletion: git lists
/// its path (`D`), which is a directory on disk but no gitlink
#[test]
fn committed_file_replaced_by_a_directory_is_a_deletion() {
    let tmp = base_repo();
    let dir = tmp.path();
    commit_feature(dir, b_replaced_by_dir);

    let list = list(dir, &[]);
    assert_changed(&list, &["src/b.rs/README.md"]);
    assert!(list.contains("Deleted files (1):\n  src/b.rs\n"), "{list}");
    assert_eq!(decision(&list, "build"), "run");

    let out = simple(dir, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    assert!(stdout(&out).contains("✗ build"), "{}", stdout(&out));
}

/// Same for a staged replacement, in the default and the `--staged` listing
#[rstest::rstest]
#[case::uncommitted(&[])]
#[case::staged(&["--staged"])]
fn staged_file_replaced_by_a_directory_is_a_deletion(#[case] extra: &[&str]) {
    let tmp = base_repo();
    let dir = tmp.path();
    b_replaced_by_dir(dir);

    let list = list(dir, extra);
    assert!(list.contains("Deleted files (1):\n  src/b.rs\n"), "{list}");
    assert_eq!(decision(&list, "build"), "run");
}

/// A changed path a sparse checkout leaves off disk (skip-worktree) is a
/// change, as before #270, not a deletion
#[test]
fn sparse_checkout_omitted_change_is_no_deletion() {
    let tmp = base_repo();
    let dir = tmp.path();
    commit_feature(dir, |dir| write(dir, "src/a.rs", "fn a() { changed() }\n"));
    git(dir, &["sparse-checkout", "set", "lib"]);
    assert!(!dir.join("src/a.rs").exists(), "sparse checkout drops src/");

    let list = list(dir, &[]);
    assert_changed_only(&list, &["src/a.rs"]);
}
