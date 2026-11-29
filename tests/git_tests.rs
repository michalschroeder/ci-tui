//! Tests for git operations
//!
//! Most use MockGitExecutor to verify git command parsing logic without a
//! Git repository; `real_repo` runs the binary against one.

// Test code: nesting limit targets production code (see src/lib.rs)
#![allow(clippy::excessive_nesting)]

mod common;

use ci_tui::config::GitConfig;
use ci_tui::git::{
    current_branch_with_executor, detect_changes_with_executor, get_changed_files_with_executor,
    short_commit_with_executor, BaseRefNotFound, MockGitExecutor,
};
use common::{
    assert_code, commit, git, git_failed, mock_git_with_output, mock_resolving, run_ci_tui_env,
    stderr, stdout, write,
};
use rstest::rstest;
use std::path::Path;

/// Exec root holding `files` (as git would list them: present on disk)
fn root_with(files: &[&str]) -> tempfile::TempDir {
    let root = tempfile::TempDir::new().unwrap();
    for file in files {
        write(root.path(), file, "");
    }
    root
}

// Module organization: group tests by function
mod get_changed_files {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn success_with_multiple_files() {
        let mock = mock_git_with_output("src/foo.rs\0src/bar.rs\0tests/test.rs\0");
        let root = root_with(&["src/foo.rs", "src/bar.rs", "tests/test.rs"]);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();

        assert_eq!(result.files.len(), 3);
        assert!(result.files.contains(&"src/foo.rs".to_string()));
        assert!(result.files.contains(&"src/bar.rs".to_string()));
        assert!(result.files.contains(&"tests/test.rs".to_string()));
        assert_eq!(result.base_ref, "main");
    }

    #[test]
    fn success_with_empty_result() {
        let mock = mock_git_with_output("");
        let result = get_changed_files_with_executor(Path::new("/tmp"), "main", &mock).unwrap();

        assert!(result.files.is_empty());
        assert_eq!(result.base_ref, "main");
    }

    #[test]
    fn skips_empty_entries() {
        let mock = mock_git_with_output("file1.rs\0\0file2.rs\0\0\0");
        let root = root_with(&["file1.rs", "file2.rs"]);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();

        // Empty entries should be filtered out
        assert_eq!(result.files.len(), 2);
        assert!(result.files.contains(&"file1.rs".to_string()));
        assert!(result.files.contains(&"file2.rs".to_string()));
    }

    #[test]
    fn missing_ref_is_base_ref_not_found() {
        let mock = mock_resolving(&[("nosuch", false)]);

        let err = get_changed_files_with_executor(Path::new("/tmp"), "nosuch", &mock).unwrap_err();

        assert!(err.is::<BaseRefNotFound>(), "got: {err:#}");
        assert_eq!(
            err.to_string(),
            "could not resolve git base ref (tried: nosuch)"
        );
    }

    #[test]
    fn committed_diff_guards_ref_against_options_and_paths() {
        // The resolve step guards it too: `--cached` after `--end-of-options`
        let mut mock = mock_resolving(&[("--cached", true)]);
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "--merge-base")
                    && args.ends_with(&[
                        "--end-of-options".to_string(),
                        "--cached".to_string(),
                        "HEAD".to_string(),
                        "--".to_string(),
                    ])
            })
            .times(1)
            .returning(|_, _| Ok(String::new()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        get_changed_files_with_executor(Path::new("/tmp"), "--cached", &mock).unwrap();
    }

    #[rstest]
    #[case("origin/main", vec!["src/foo.rs"])]
    #[case("main", vec!["src/bar.rs", "tests/test.rs"])]
    #[case("HEAD~1", vec![])]
    fn various_base_refs(#[case] base_ref: &str, #[case] expected_files: Vec<&str>) {
        let output = expected_files.join("\0");
        let mock = mock_git_with_output(&output);
        let root = root_with(&expected_files);

        let result = get_changed_files_with_executor(root.path(), base_ref, &mock).unwrap();

        assert_eq!(result.files.len(), expected_files.len());
        assert_eq!(result.base_ref, base_ref);
        for file in expected_files {
            assert!(result.files.contains(&file.to_string()));
        }
    }
}

mod detect_changes {
    use super::*;
    use pretty_assertions::assert_eq;

    fn master_config() -> GitConfig {
        GitConfig {
            base_branch: "master".to_string(),
            fallback_branch: "HEAD~1".to_string(),
        }
    }

    #[test]
    fn fallback_from_origin_to_base() {
        // origin/master does not exist; master does, so HEAD~1 is not tried.
        let mut mock = mock_resolving(&[("origin/master", false), ("master", true)]);

        // Committed diff against master — succeeds.
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "master") && args.iter().any(|a| a == "--merge-base")
            })
            .times(1)
            .returning(|_, _| Ok("file1.rs\0".to_string()));

        // Then: uncommitted diff + untracked ls-files (no --merge-base) — succeed.
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        let root = root_with(&["file1.rs"]);
        let result = detect_changes_with_executor(root.path(), &master_config(), &mock).unwrap();

        assert_eq!(result.files, vec!["file1.rs"]);
        assert_eq!(result.base_ref, "master");
    }

    #[test]
    fn fallback_to_fallback_branch() {
        // origin/master and master do not exist, tried in that order.
        let mut mock = mock_resolving(&[
            ("origin/master", false),
            ("master", false),
            ("HEAD~1", true),
        ]);

        // Committed against HEAD~1 — succeeds.
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "--merge-base") && args.iter().any(|a| a == "HEAD~1")
            })
            .times(1)
            .returning(|_, _| Ok("file2.rs\0".to_string()));

        // Uncommitted + untracked — succeed with no output.
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        let root = root_with(&["file2.rs"]);
        let result = detect_changes_with_executor(root.path(), &master_config(), &mock).unwrap();

        assert_eq!(result.files, vec!["file2.rs"]);
        assert_eq!(result.base_ref, "HEAD~1");
    }

    #[test]
    fn errors_when_all_refs_fail_listing_refs_tried() {
        let mock = mock_resolving(&[
            ("origin/master", false),
            ("master", false),
            ("HEAD~1", false),
        ]);

        let err =
            detect_changes_with_executor(Path::new("/tmp"), &master_config(), &mock).unwrap_err();

        assert!(err.is::<BaseRefNotFound>(), "got: {err:#}");
        assert_eq!(
            err.to_string(),
            "could not resolve git base ref (tried: origin/master, master, HEAD~1)"
        );
    }

    /// `rev-parse` of the first candidate fails other than with exit 1: no
    /// other command runs and the error comes back unchanged
    #[rstest]
    #[case::git_missing(anyhow::anyhow!("Failed to run git command"))]
    #[case::not_a_repo(git_failed(Some(128), "fatal: not a git repository"))]
    #[case::killed_by_signal(git_failed(None, ""))]
    fn other_failures_stop_resolving(#[case] error: anyhow::Error) {
        let message = format!("{error:#}");
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .times(1)
            .return_once(move |_, _| Err(error));

        let err =
            detect_changes_with_executor(Path::new("/tmp"), &master_config(), &mock).unwrap_err();

        assert_eq!(format!("{err:#}"), message);
    }

    #[test]
    fn no_merge_base_does_not_try_the_next_candidate() {
        let mut mock = mock_resolving(&[("origin/master", true)]);
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Err(git_failed(Some(128), "fatal: no merge base found")));

        let err =
            detect_changes_with_executor(Path::new("/tmp"), &master_config(), &mock).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "git command failed: fatal: no merge base found"
        );
    }

    #[test]
    fn uses_origin_base_first() {
        // One rev-parse: the later candidates are not resolved.
        let mut mock = mock_resolving(&[("origin/development", true)]);

        // Committed against origin/development succeeds on first try.
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "--merge-base")
                    && args.iter().any(|a| a == "origin/development")
            })
            .times(1)
            .returning(|_, _| Ok("src/main.rs\0".to_string()));

        // Uncommitted + untracked follow.
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        let config = GitConfig {
            base_branch: "development".to_string(),
            fallback_branch: "HEAD~1".to_string(),
        };

        let root = root_with(&["src/main.rs"]);
        let result = detect_changes_with_executor(root.path(), &config, &mock).unwrap();

        assert_eq!(result.base_ref, "origin/development");
        assert_eq!(result.files, vec!["src/main.rs"]);
    }
}

mod current_branch {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn returns_trimmed_branch_name() {
        let mock = mock_git_with_output("feature/test-branch\n");
        let result = current_branch_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, "feature/test-branch");
    }

    #[test]
    fn handles_detached_head() {
        let mock = mock_git_with_output("HEAD\n");
        let result = current_branch_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, "HEAD");
    }

    #[test]
    fn trims_whitespace() {
        let mock = mock_git_with_output("  main  \n\n");
        let result = current_branch_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, "main");
    }

    #[rstest]
    #[case("master\n", "master")]
    #[case("feature/foo-bar\n", "feature/foo-bar")]
    #[case("release/v1.0.0\n", "release/v1.0.0")]
    fn various_branch_names(#[case] output: &str, #[case] expected: &str) {
        let mock = mock_git_with_output(output);
        let result = current_branch_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, expected);
    }
}

mod short_commit {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn returns_trimmed_commit_hash() {
        let mock = mock_git_with_output("abc1234\n");
        let result = short_commit_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, "abc1234");
    }

    #[test]
    fn trims_whitespace() {
        let mock = mock_git_with_output("  def5678  \n");
        let result = short_commit_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, "def5678");
    }

    #[rstest]
    #[case("a1b2c3d\n", "a1b2c3d")]
    #[case("0000000\n", "0000000")]
    #[case("f9e8d7c\n", "f9e8d7c")]
    fn various_commit_hashes(#[case] output: &str, #[case] expected: &str) {
        let mock = mock_git_with_output(output);
        let result = short_commit_with_executor(Path::new("/tmp"), &mock).unwrap();

        assert_eq!(result, expected);
    }
}

mod real_repo {
    use super::*;
    use ci_tui::exit;

    // Edge case: `py` fails on every run and prints each file it gets
    const CONFIG: &str = r#"version: 2
runner: local
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  py:
    pattern: '^src/.*\.py$'
checks:
  g:
    checks:
      py:
        name: Py
        command: "printf '[%s]\n' {files}; false"
        triggers:
          file_pattern: py
"#;

    /// git's default, which C-quotes non-ASCII names, set even if the user's
    /// global config turns it off
    const QUOTE_PATH: [(&str, &str); 3] = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "core.quotePath"),
        ("GIT_CONFIG_VALUE_0", "true"),
    ];

    /// Repo on branch `feature` off `main` (which has the config), committing
    /// `src/café.py` and leaving `src/a"b.py` untracked
    fn feature_repo() -> tempfile::TempDir {
        let tmp = base_repo(|_| {});
        commit_feature(tmp.path(), |dir| write(dir, "src/café.py", "bad\n"));
        write(tmp.path(), "src/a\"b.py", "bad\n");
        tmp
    }

    #[test]
    fn quoted_names_reach_their_check() {
        let tmp = feature_repo();
        let out = run_ci_tui_env(tmp.path(), &["--simple", "--no-color"], &QUOTE_PATH);
        assert_code(&out, exit::CHECKS_FAILED);
        let stdout = stdout(&out);
        assert!(stdout.contains("[src/café.py]"), "{stdout}");
        assert!(stdout.contains("[src/a\"b.py]"), "{stdout}");
    }

    /// Linux file systems accept non-UTF-8 names (macOS ones don't)
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_name_fails_detection() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = feature_repo();
        let name = std::ffi::OsStr::from_bytes(b"caf\xff.py");
        std::fs::write(tmp.path().join("src").join(name), "bad\n").unwrap();

        let out = run_ci_tui_env(tmp.path(), &["--simple", "--no-color"], &QUOTE_PATH);
        assert_code(&out, exit::ENV_ERROR);
        let stderr = stderr(&out);
        assert!(
            stderr.contains("non-UTF-8 path `src/caf\u{fffd}.py`"),
            "{stderr}"
        );
        assert!(!stderr.contains("No base ref"), "{stderr}");
    }

    /// Repo on `main` whose one commit has the config plus what `setup` writes
    fn base_repo(setup: impl FnOnce(&Path)) -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q", "-b", "main"]);
        write(dir, "ci-tui.yaml", CONFIG);
        setup(dir);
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

    /// Replace `path` in `dir` with a symlink to `target` (relative to it)
    #[cfg(unix)]
    fn symlink(dir: &Path, path: &str, target: &str) {
        let link = dir.join(path);
        if link.symlink_metadata().is_ok() {
            std::fs::remove_file(&link).unwrap();
        }
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Base with regular `src/app.py` and `docs/notes.txt`
    #[cfg(unix)]
    fn app_repo() -> tempfile::TempDir {
        base_repo(|dir| {
            write(dir, "src/app.py", "ok\n");
            write(dir, "docs/notes.txt", "bad\n");
        })
    }

    fn assert_py_ran_on(out: &std::process::Output, file: &str) {
        assert_code(out, exit::CHECKS_FAILED);
        let stdout = stdout(out);
        assert!(stdout.contains(&format!("[{file}]")), "{stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn committed_file_to_symlink_reaches_its_check() {
        let tmp = base_repo(|dir| write(dir, "src/app.py", "ok\n"));
        commit_feature(tmp.path(), |dir| {
            write(dir, "docs/notes.txt", "bad\n");
            symlink(dir, "src/app.py", "../docs/notes.txt");
        });

        let out = run_ci_tui_env(tmp.path(), &["--simple", "--no-color"], &[]);
        assert_py_ran_on(&out, "src/app.py");
    }

    #[cfg(unix)]
    #[test]
    fn committed_symlink_to_file_reaches_its_check() {
        let tmp = base_repo(|dir| {
            write(dir, "docs/notes.txt", "ok\n");
            symlink(dir, "src/link.py", "../docs/notes.txt");
        });
        commit_feature(tmp.path(), |dir| {
            std::fs::remove_file(dir.join("src/link.py")).unwrap();
            write(dir, "src/link.py", "bad\n");
        });

        let out = run_ci_tui_env(tmp.path(), &["--simple", "--no-color"], &[]);
        assert_py_ran_on(&out, "src/link.py");
    }

    #[cfg(unix)]
    #[test]
    fn uncommitted_type_change_reaches_its_check() {
        let tmp = app_repo();
        symlink(tmp.path(), "src/app.py", "../docs/notes.txt");

        let out = run_ci_tui_env(tmp.path(), &["--simple", "--no-color"], &[]);
        assert_py_ran_on(&out, "src/app.py");
    }

    #[cfg(unix)]
    #[test]
    fn staged_type_change_reaches_its_check() {
        let tmp = app_repo();
        symlink(tmp.path(), "src/app.py", "../docs/notes.txt");
        git(tmp.path(), &["add", "src/app.py"]);

        let out = run_ci_tui_env(tmp.path(), &["--staged", "--simple", "--no-color"], &[]);
        assert_py_ran_on(&out, "src/app.py");
    }

    #[test]
    fn deleted_files_never_reach_files() {
        let tmp = base_repo(|dir| {
            for file in [
                "src/gone.py",
                "src/keep.py",
                "src/unstaged.py",
                "src/staged.py",
            ] {
                write(dir, file, "ok\n");
            }
        });
        commit_feature(tmp.path(), |dir| {
            std::fs::remove_file(dir.join("src/gone.py")).unwrap();
            write(dir, "src/keep.py", "bad\n");
        });
        std::fs::remove_file(tmp.path().join("src/unstaged.py")).unwrap();
        git(tmp.path(), &["rm", "-q", "src/staged.py"]);
        // Staged edit: `--staged` has a file to run on besides the deletion
        write(tmp.path(), "src/keep.py", "worse\n");
        git(tmp.path(), &["add", "src/keep.py"]);

        for args in [
            &["--simple", "--no-color"][..],
            &["--staged", "--simple", "--no-color"][..],
        ] {
            let out = run_ci_tui_env(tmp.path(), args, &[]);
            assert_py_ran_on(&out, "src/keep.py");
            let stdout = stdout(&out);
            for gone in ["gone", "unstaged", "staged"] {
                assert!(!stdout.contains(&format!("[src/{gone}.py]")), "{stdout}");
            }
        }
    }

    /// [`commit`] of everything in submodule checkout `sub` after `change`
    fn commit_in_sub(dir: &Path, change: &str) {
        write(&dir.join("sub"), "lib.txt", change);
        git(&dir.join("sub"), &["add", "-A"]);
        commit(&dir.join("sub"), change);
    }

    /// [`base_repo`] with submodule `sub` (a clone of a fresh repo in `lib`)
    /// committed on `main`; `lib` must outlive the returned repo
    fn submodule_repo(lib: &tempfile::TempDir) -> tempfile::TempDir {
        git(lib.path(), &["init", "-q", "-b", "main"]);
        write(lib.path(), "lib.txt", "v1\n");
        git(lib.path(), &["add", "."]);
        commit(lib.path(), "lib");
        let url = lib.path().to_str().unwrap();
        base_repo(|dir| {
            // Local clones are refused by default since git 2.38.1
            let allow = ["-c", "protocol.file.allow=always"];
            let add = ["submodule", "add", "-q", url, "sub"];
            git(dir, &[&allow[..], &add[..]].concat());
        })
    }

    /// `Changed files` section of `--list` output
    fn listed_changed_files(out: &std::process::Output) -> String {
        assert_code(out, exit::SUCCESS);
        let stdout = stdout(out);
        let start = stdout.find("Changed files").expect(&stdout);
        let section = &stdout[start..];
        section[..section.find("\n\n").unwrap_or(section.len())].to_string()
    }

    #[test]
    fn submodule_dirs_are_not_changed_files() {
        let lib = tempfile::TempDir::new().unwrap();
        let tmp = submodule_repo(&lib);
        let list = |dir: &Path| run_ci_tui_env(dir, &["--list", "--no-color"], &[]);
        // Dirty submodule (uncommitted diff) next to an untracked file
        write(&tmp.path().join("sub"), "lib.txt", "dirty\n");
        write(tmp.path(), "x.rs", "\n");
        let out = list(tmp.path());
        assert_eq!(listed_changed_files(&out), "Changed files (1):\n  x.rs");

        // Committed pointer bump and file, submodule dirty again
        commit_feature(tmp.path(), |dir| commit_in_sub(dir, "v2\n"));
        write(&tmp.path().join("sub"), "lib.txt", "dirty\n");
        let out = list(tmp.path());
        assert_eq!(listed_changed_files(&out), "Changed files (1):\n  x.rs");
    }

    #[test]
    fn staged_submodule_and_nested_repo_dirs_are_not_changed_files() {
        let lib = tempfile::TempDir::new().unwrap();
        let tmp = submodule_repo(&lib);
        let dir = tmp.path();
        // Staged pointer bump, a `git add`ed nested repo, an ordinary file
        commit_in_sub(dir, "v2\n");
        git(dir, &["init", "-q", "inner"]);
        write(&dir.join("inner"), "i.txt", "\n");
        git(&dir.join("inner"), &["add", "."]);
        commit(&dir.join("inner"), "inner");
        write(dir, "y.rs", "\n");
        let quiet = ["-c", "advice.addEmbeddedRepo=false"];
        git(
            dir,
            &[&quiet[..], &["add", "sub", "inner", "y.rs"]].concat(),
        );

        let out = run_ci_tui_env(dir, &["--staged", "--list", "--no-color"], &[]);
        assert_eq!(listed_changed_files(&out), "Changed files (1):\n  y.rs");
    }

    #[test]
    fn staged_merge_conflict_reaches_its_check_once() {
        let tmp = base_repo(|dir| write(dir, "src/x.py", "base\n"));
        let dir = tmp.path();
        commit_feature(dir, |dir| write(dir, "src/x.py", "feature\n"));
        git(dir, &["checkout", "-q", "main"]);
        write(dir, "src/x.py", "main\n");
        git(dir, &["add", "src/x.py"]);
        commit(dir, "main");
        git(dir, &["checkout", "-q", "feature"]);
        let merge = common::isolated_git_command("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "merge",
                "-q",
                "main",
            ])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(!merge.status.success(), "merge must conflict");

        let out = run_ci_tui_env(dir, &["--staged", "--simple", "--no-color"], &[]);
        assert_py_ran_on(&out, "src/x.py");
        let stdout = stdout(&out);
        assert!(stdout.contains("1 files changed"), "{stdout}");
        assert_eq!(stdout.matches("[src/x.py]").count(), 1, "{stdout}");
    }
}
