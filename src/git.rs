//! Git operations for detecting changed files.
//!
//! This module provides functionality to detect which files have changed compared
//! to a base branch or commit reference, falling back only when a ref does not
//! exist.
//!
//! Every path listing runs in the directory it is given (the execution root)
//! and lists only its subtree, relative to it: `git diff --relative`, plain
//! `git ls-files`. Local mode passes the repo root (whole repo, repo-relative
//! paths); docker mode the project dir, so a config in a repo subdirectory
//! gets paths that resolve under the container WORKDIR mapped to it.
//!
//! Every change type is listed (no `--diff-filter`): type changes, unmerged
//! paths and deletions too, and `--no-renames` lists a rename as its old and
//! new path (explicit, so a user's `diff.renames` changes nothing). The
//! listed paths are then split by what is on disk (`split_listed`; the
//! index, `git ls-files -s -t`, read only when one is no file there):
//! absent ones are [`ChangedFiles::deleted`], which fire triggers and count
//! for the result cache but never reach `{files}`, unless a sparse checkout
//! left them off disk (skip-worktree: changed files); directories are
//! dropped when the index holds them as gitlinks, else deletions (a file
//! replaced by a directory).
//!
//! # Key Types
//!
//! - [`ChangedFiles`]: Collection of changed file paths with filtering methods
//! - [`GitExecutor`]: Trait abstraction for git command execution
//! - [`GitFailed`]: Non-zero git exit, keeping the exit code
//! - [`BaseRefNotFound`]: No candidate base ref exists
//!
//! # Key Functions
//!
//! - [`detect_changes`]: Main entry point for change detection with fallback logic
//! - [`current_branch`]: Get the current git branch name

use crate::config::GitConfig;
use anyhow::{Context, Result};
use indexmap::IndexSet;
use regex::Regex;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Trait for executing git commands.
///
/// This abstraction allows mocking git operations in tests without requiring
/// a real Git repository. The production implementation uses `std::process::Command`.
#[cfg_attr(any(test, feature = "test"), mockall::automock)]
pub trait GitExecutor {
    /// Execute a git command with the given arguments.
    ///
    /// # Arguments
    ///
    /// * `project_root` - Working directory for the git command
    /// * `args` - Command line arguments to pass to git
    ///
    /// # Returns
    ///
    /// Returns the stdout output as a string if successful.
    ///
    /// # Errors
    ///
    /// Returns an error if the command fails to start, or [`GitFailed`] if git
    /// exits with non-zero status.
    fn run_command(&self, project_root: &Path, args: &[String]) -> Result<String>;
}

/// Real implementation of GitExecutor that invokes the git binary.
pub struct RealGitExecutor;

impl GitExecutor for RealGitExecutor {
    fn run_command(&self, project_root: &Path, args: &[String]) -> Result<String> {
        let output = crate::utils::own_process_group(&mut Command::new("git"))
            .args(args)
            .current_dir(project_root)
            .output()
            .context("Failed to run git command")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GitFailed {
                code: output.status.code(),
                stderr: stderr.trim_end().to_string(),
            }
            .into());
        }

        String::from_utf8(output.stdout).map_err(|e| NonUtf8Output::new(e.as_bytes()).into())
    }
}

/// Git ran and exited non-zero. Typed so callers can tell exit codes apart
/// through the `anyhow::Error` of [`GitExecutor::run_command`].
#[derive(Debug, thiserror::Error)]
#[error("git command failed: {stderr}")]
pub struct GitFailed {
    /// Exit code; `None` when a signal killed git
    pub code: Option<i32>,
    pub stderr: String,
}

/// No candidate base ref exists (the only error that means "bad base ref":
/// the hint in `main` keys on it).
#[derive(Debug, thiserror::Error)]
#[error("could not resolve git base ref (tried: {})", .0.join(", "))]
pub struct BaseRefNotFound(Vec<String>);

/// Git printed bytes that are not UTF-8, e.g. a non-UTF-8 file name. Change
/// detection fails on it (exit 3) instead of dropping or mangling the path,
/// which would let the file skip its checks.
#[derive(Debug, thiserror::Error)]
#[error(
    "git printed a non-UTF-8 path `{0}`: ci-tui needs UTF-8 file names, \
     rename it (or bypass git with --files)"
)]
pub struct NonUtf8Output(String);

impl NonUtf8Output {
    /// From git's raw stdout: names the first NUL-separated entry that is
    /// not UTF-8 (lossy, for the message). Not split on newlines: `-z`
    /// names may contain them; a trailing one (non-`-z` output) is dropped.
    pub fn new(stdout: &[u8]) -> Self {
        let entry = stdout
            .split(|b| *b == 0)
            .find(|entry| std::str::from_utf8(entry).is_err())
            .unwrap_or(stdout);
        let entry = entry.strip_suffix(b"\n").unwrap_or(entry);
        Self(String::from_utf8_lossy(entry).into_owned())
    }
}

/// Sentinel `base_ref` used when files come from the `--files` CLI flag
/// instead of git change detection. Rendered in headers as "vs --files (manual)".
pub const CLI_FILES_BASE_REF: &str = "--files (manual)";

/// Sentinel `base_ref` used with the `--staged` CLI flag: files come from the
/// git index only. Rendered in headers as "vs --staged (git index)".
pub const STAGED_BASE_REF: &str = "--staged (git index)";

/// Every `git diff` lists only the run dir's subtree, relative to it (see the
/// module doc). Explicit, so a user's `diff.relative` changes nothing.
const RELATIVE: &str = "--relative";

/// Every `git diff` lists a rename's old path too (a deletion, see the
/// module doc). Explicit, so a user's `diff.renames` changes nothing.
const NO_RENAMES: &str = "--no-renames";

/// Files that have changed compared to a base git reference
#[derive(Debug, Clone, Default)]
pub struct ChangedFiles {
    /// Changed file paths, relative to the execution root (see the module doc)
    pub files: Vec<String>,
    /// Changed paths absent from the execution root (deleted), relative to
    /// it like `files`: they fire the triggers they match and count for the
    /// result cache, but never reach `{files}` (see the module doc)
    pub deleted: Vec<String>,
    /// The git reference used as the comparison base (e.g., "origin/development")
    pub base_ref: String,
}

impl ChangedFiles {
    /// True when files came from `--files` (no git base to refresh against)
    pub fn is_cli_files(&self) -> bool {
        self.base_ref == CLI_FILES_BASE_REF
    }

    /// True when files came from `--staged` (refresh re-reads the git index)
    pub fn is_staged(&self) -> bool {
        self.base_ref == STAGED_BASE_REF
    }

    /// `paths` changed under `root` (relative to it) against `base_ref`,
    /// split into existing files and deletions (`split_listed`) without
    /// index info: a directory is a deletion too (`--watch` saves, which
    /// keep only directories that were tracked files)
    pub fn listed(paths: Vec<String>, base_ref: String, root: &Path) -> Self {
        Self::split(stat_listed(root, paths), base_ref, &IndexInfo::default())
    }

    /// `listed` paths split by what they are on disk and in `index`
    fn split(listed: Vec<(String, OnDisk)>, base_ref: String, index: &IndexInfo) -> Self {
        let (files, deleted) = split_listed(listed, index);
        Self {
            files,
            deleted,
            base_ref,
        }
    }

    /// True when nothing changed: no changed file and no deletion
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.deleted.is_empty()
    }

    /// Changed files and deletions matching a pre-compiled regex, apart
    pub fn matching(&self, re: &Regex) -> Matches<'_> {
        Matches {
            present: matching(&self.files, re),
            deleted: matching(&self.deleted, re),
        }
    }

    /// Remove files and deletions matching any of the given compiled
    /// ignore patterns
    pub fn apply_ignore_patterns(&mut self, ignore_patterns: &[Regex]) {
        if ignore_patterns.is_empty() {
            return;
        }
        let kept = |path: &String| !ignore_patterns.iter().any(|re| re.is_match(path));
        self.files.retain(kept);
        self.deleted.retain(kept);
    }

    /// Remove `paths` (exact, root-relative) from files and deletions
    pub fn exclude(&mut self, paths: &[String]) {
        let kept = |path: &String| !paths.contains(path);
        self.files.retain(kept);
        self.deleted.retain(kept);
    }
}

/// Paths of a [`ChangedFiles`] matching a pattern, in order
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Matches<'a> {
    /// Changed files that exist
    pub present: Vec<&'a str>,
    /// Deleted paths
    pub deleted: Vec<&'a str>,
}

/// `paths` matching `re`, in order
fn matching<'a>(paths: &'a [String], re: &Regex) -> Vec<&'a str> {
    paths
        .iter()
        .filter(|path| re.is_match(path))
        .map(String::as_str)
        .collect()
}

/// What a listed path is on disk (one `symlink_metadata`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnDisk {
    /// A file, a dangling symlink, or a path that cannot be checked
    /// (permissions: no proof of a deletion)
    File,
    /// A directory
    Dir,
    /// A symlink to a directory: a file to git (mode `120000`), with no
    /// file content to check or hash; dropped like `watch::keep_paths` does
    DirLink,
    /// Nothing there ([`absent`])
    Absent,
}

impl OnDisk {
    /// A directory or nothing: a listed path git may know better about
    /// (gitlink, skip-worktree, tracked removal)
    pub(crate) fn not_a_file(self) -> bool {
        matches!(self, Self::Dir | Self::Absent)
    }
}

/// `paths` (relative to `root`) with what each is on disk there
pub(crate) fn stat_listed(root: &Path, paths: Vec<String>) -> Vec<(String, OnDisk)> {
    let on_disk = |path: &str| {
        let full = root.join(path);
        match std::fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => OnDisk::Dir,
            Ok(meta) if meta.is_symlink() && full.is_dir() => OnDisk::DirLink,
            Err(e) if absent(&e) => OnDisk::Absent,
            _ => OnDisk::File,
        }
    };
    let with_kind = |path: String| {
        let kind = on_disk(&path);
        (path, kind)
    };
    paths.into_iter().map(with_kind).collect()
}

/// Index entries that tell apart a listed path that is no file on disk
/// (`git ls-files -s -t`); `Default`: nothing known
#[derive(Debug, Default)]
struct IndexInfo {
    /// Gitlinks (mode `160000`): submodules, `git add`ed nested repos
    gitlinks: HashSet<String>,
    /// Skip-worktree entries (tag `S`): left off disk by a sparse checkout
    skip_worktree: HashSet<String>,
}

impl IndexInfo {
    /// The index entries under `project_root`, relative to it like the
    /// other listings
    fn read(project_root: &Path, executor: &impl GitExecutor) -> Result<Self> {
        let args = ["ls-files", "-z", "-s", "-t"].map(String::from);
        Ok(Self::parse(&executor.run_command(project_root, &args)?))
    }

    /// From `ls-files -z -s -t` output: `<tag> <mode> <sha> <stage>\t<path>`
    /// entries, NUL-terminated
    fn parse(out: &str) -> Self {
        let entries: Vec<IndexEntry> = out.split('\0').filter_map(IndexEntry::parse).collect();
        let paths = |keep: fn(&IndexEntry) -> bool| {
            let kept = entries.iter().filter(|entry| keep(entry));
            kept.map(|entry| entry.path.to_string()).collect()
        };
        Self {
            gitlinks: paths(|entry| entry.mode == "160000"),
            skip_worktree: paths(|entry| entry.tag == "S"),
        }
    }
}

/// One `ls-files -s -t` entry, the fields [`IndexInfo`] reads
struct IndexEntry<'a> {
    tag: &'a str,
    mode: &'a str,
    path: &'a str,
}

impl<'a> IndexEntry<'a> {
    /// From `<tag> <mode> <sha> <stage>\t<path>`; `None` when malformed
    fn parse(entry: &'a str) -> Option<Self> {
        let (meta, path) = entry.split_once('\t')?;
        let mut fields = meta.split(' ');
        let (tag, mode) = (fields.next()?, fields.next()?);
        Some(Self { tag, mode, path })
    }
}

/// `listed` paths split into (files, deleted). Presence, not git's change
/// letter: one rule for every source (a change committed then deleted in
/// the working tree is deleted, a committed deletion re-created on disk is
/// a change, an index-only `git rm --cached` of a file on disk is a
/// change).
///
/// - a file: a file
/// - a symlink to a directory: dropped (no file to check or hash)
/// - a directory: dropped when `index` holds the path as a gitlink. Diffs
///   list a gitlink (submodule, `git add`ed nested repo) as one bare
///   entry, which has no file to check or hash; its files belong to the
///   other repo's CI. Else deleted: a tracked file replaced by a
///   directory, a removed gitlink whose checkout remains
/// - absent (a dangling symlink exists): a file when `index` marks it
///   skip-worktree (a sparse checkout left it off disk), else deleted,
///   e.g. a removed submodule / nested-repo gitlink too
fn split_listed(listed: Vec<(String, OnDisk)>, index: &IndexInfo) -> (Vec<String>, Vec<String>) {
    let (mut files, mut deleted) = (Vec::new(), Vec::new());
    for (path, on_disk) in listed {
        match on_disk {
            OnDisk::DirLink => {}
            OnDisk::Dir if index.gitlinks.contains(&path) => {}
            OnDisk::Absent if index.skip_worktree.contains(&path) => files.push(path),
            OnDisk::Dir | OnDisk::Absent => deleted.push(path),
            OnDisk::File => files.push(path),
        }
    }
    (files, deleted)
}

/// [`ChangedFiles`] of `paths` listed under `project_root`. The index is
/// read only when a path is no file there (rare: most changes are edits).
fn listed_in_repo(
    project_root: &Path,
    paths: Vec<String>,
    base_ref: String,
    executor: &impl GitExecutor,
) -> Result<ChangedFiles> {
    let listed = stat_listed(project_root, paths);
    let index = match listed.iter().any(|(_, kind)| kind.not_a_file()) {
        true => IndexInfo::read(project_root, executor)?,
        false => IndexInfo::default(),
    };
    Ok(ChangedFiles::split(listed, base_ref, &index))
}

/// True when nothing exists at `path`, not even a dangling symlink
/// (`symlink_metadata`, not [`Path::exists`], which follows the link; see
/// [`absent`])
pub(crate) fn is_absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| absent(&e))
}

/// A stat error that proves nothing is there: not found, or a parent that
/// is no longer a directory. Any other (permissions) is no proof.
fn absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Base refs tried by [`detect_changes`], in order: `origin/{base_branch}`,
/// `{base_branch}`, `{fallback_branch}`.
pub fn base_ref_candidates(git_config: &GitConfig) -> [String; 3] {
    [
        format!("origin/{}", git_config.base_branch),
        git_config.base_branch.clone(),
        git_config.fallback_branch.clone(),
    ]
}

/// Detect changed files by trying multiple base references in order of preference.
///
/// Tries: `origin/{base_branch}`, `{base_branch}`, `{fallback_branch}`, and
/// diffs against the first that exists. Lists committed, uncommitted and
/// untracked paths under `project_root` (the execution root), relative to it.
/// Gitlink entries that are directories there (submodules, nested repos)
/// are dropped; other directories and paths absent there are deletions
/// (see the module doc).
///
/// # Errors
///
/// Returns [`BaseRefNotFound`] if none of the base references exist. Any other
/// git failure is returned as is, without trying the next reference: failing
/// to resolve a candidate (e.g. not a git repository), or a diff or
/// untracked-files command failing once one resolved (e.g. no merge base with
/// HEAD in a shallow clone).
pub fn detect_changes(project_root: &Path, git_config: &GitConfig) -> Result<ChangedFiles> {
    detect_changes_with_executor(project_root, git_config, &RealGitExecutor)
}

/// Detect changed files using a custom executor (testable version).
///
/// See [`detect_changes`] for details.
pub fn detect_changes_with_executor(
    project_root: &Path,
    git_config: &GitConfig,
    executor: &impl GitExecutor,
) -> Result<ChangedFiles> {
    changed_files_against_first(project_root, &base_ref_candidates(git_config), executor)
}

/// Get list of files changed compared to a specific git reference.
///
/// # Errors
///
/// Returns [`BaseRefNotFound`] if the reference doesn't exist, else the error
/// of the git command that failed.
pub fn get_changed_files(project_root: &Path, base_ref: &str) -> Result<ChangedFiles> {
    get_changed_files_with_executor(project_root, base_ref, &RealGitExecutor)
}

/// Get changed files using a custom executor (testable version).
///
/// See [`get_changed_files`] for details.
pub fn get_changed_files_with_executor(
    project_root: &Path,
    base_ref: &str,
    executor: &impl GitExecutor,
) -> Result<ChangedFiles> {
    changed_files_against_first(project_root, &[base_ref.to_string()], executor)
}

/// Files changed against the first of `candidates` that exists. The diff gets
/// the ref's name, not its sha: `ChangedFiles::base_ref` is shown and refreshed.
fn changed_files_against_first(
    project_root: &Path,
    candidates: &[String],
    executor: &impl GitExecutor,
) -> Result<ChangedFiles> {
    let base_ref = resolve_base_ref(project_root, executor, candidates)?;
    let committed = run_committed_diff(project_root, base_ref, executor)?;
    let uncommitted = run_uncommitted_diff(project_root, executor)?;
    let untracked = run_untracked_list(project_root, executor)?;
    let paths = union_paths([committed, uncommitted, untracked]);
    listed_in_repo(project_root, paths, base_ref.to_string(), executor)
}

/// First of `candidates` that exists. `git rev-parse --verify` exits 1 for a
/// ref that does not exist, the only failure that moves on: any other (not a
/// repo, git missing) would fail the same on the next candidate or hide a real
/// problem behind the wrong base.
///
/// No `^{commit}` peel: it would report a ref to a missing object as absent,
/// and `:/text` would swallow the suffix.
fn resolve_base_ref<'a>(
    project_root: &Path,
    executor: &impl GitExecutor,
    candidates: &'a [String],
) -> Result<&'a str> {
    for candidate in candidates {
        // As in `run_committed_diff`, a leading `-` must not parse as an option
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            candidate.as_str(),
        ]
        .map(String::from);
        match executor.run_command(project_root, &args) {
            Ok(_) => return Ok(candidate.as_str()),
            Err(e) if is_missing_ref(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Err(BaseRefNotFound(candidates.to_vec()).into())
}

/// True for `git rev-parse --verify --quiet`'s exit 1: no such ref
fn is_missing_ref(err: &anyhow::Error) -> bool {
    err.downcast_ref::<GitFailed>()
        .is_some_and(|failed| failed.code == Some(1))
}

/// Get files staged in the git index (`git diff --cached`), for `--staged`.
///
/// Only the index is read: no base ref, unstaged changes or untracked files.
/// Paths as for [`detect_changes`]: under `project_root`, relative to it,
/// gitlink directories dropped, absent ones deletions (a staged `git rm`,
/// or a staged change since deleted on disk; a `git rm --cached` file still
/// on disk is a change).
///
/// # Errors
///
/// Returns an error if the git command fails (e.g. not a git repository).
pub fn get_staged_files(project_root: &Path) -> Result<ChangedFiles> {
    get_staged_files_with_executor(project_root, &RealGitExecutor)
}

/// Get staged files using a custom executor (testable version).
///
/// See [`get_staged_files`] for details.
pub fn get_staged_files_with_executor(
    project_root: &Path,
    executor: &impl GitExecutor,
) -> Result<ChangedFiles> {
    let args = ["--cached", "--name-only", RELATIVE, NO_RENAMES];
    let paths = list_paths(project_root, executor, "diff", &args)
        .context("could not read staged files from the git index")?;
    // Checks read the working tree: a staged path missing on disk (staged
    // `git rm`, or staged then deleted) is a deletion
    listed_in_repo(project_root, paths, STAGED_BASE_REF.to_string(), executor)
}

/// Paths changed between the merge base of `base_ref`, which resolved, and
/// HEAD. Git's errors stay as they are, e.g. no merge base in a shallow clone.
fn run_committed_diff(
    project_root: &Path,
    base_ref: &str,
    executor: &impl GitExecutor,
) -> Result<Vec<String>> {
    let args = [
        "--name-only",
        RELATIVE,
        NO_RENAMES,
        "--merge-base",
        // Refs come from config / `--base`: a leading `-` must not parse as an
        // option, and `--` keeps a ref that is also a path unambiguous.
        "--end-of-options",
        base_ref,
        "HEAD",
        "--",
    ];
    list_paths(project_root, executor, "diff", &args)
}

fn run_uncommitted_diff(project_root: &Path, executor: &impl GitExecutor) -> Result<Vec<String>> {
    let args = ["--name-only", RELATIVE, NO_RENAMES, "HEAD"];
    list_paths(project_root, executor, "diff", &args)
}

fn run_untracked_list(project_root: &Path, executor: &impl GitExecutor) -> Result<Vec<String>> {
    // Plain `ls-files`: the run dir's subtree, relative to it, like the
    // tracked paths from `diff --relative`
    let args = ["--others", "--exclude-standard"];
    let mut paths = list_paths(project_root, executor, "ls-files", &args)?;
    // An untracked nested repo is listed as one `dir/` entry, not its files:
    // no file to check or hash for the cache key.
    paths.retain(|path| !path.ends_with('/'));
    Ok(paths)
}

/// Paths `git <subcommand> -z <args>` lists. `-z` prints names verbatim,
/// NUL-terminated: without it git C-quotes names with non-ASCII bytes, `"`,
/// `\` or control chars, so they match no pattern and skip their checks.
fn list_paths(
    project_root: &Path,
    executor: &impl GitExecutor,
    subcommand: &str,
    args: &[&str],
) -> Result<Vec<String>> {
    let args: Vec<String> = [subcommand, "-z"]
        .iter()
        .chain(args)
        .map(|a| a.to_string())
        .collect();
    let out = executor.run_command(project_root, &args)?;
    let paths = out.split('\0').filter(|path| !path.is_empty());
    Ok(paths.map(str::to_string).collect())
}

/// `lists` concatenated, deduped in first-seen order
fn union_paths<const N: usize>(lists: [Vec<String>; N]) -> Vec<String> {
    let paths: IndexSet<String> = lists.into_iter().flatten().collect();
    paths.into_iter().collect()
}

/// Get the current branch name.
///
/// # Errors
///
/// Returns an error if the git command fails.
pub fn current_branch(project_root: &Path) -> Result<String> {
    current_branch_with_executor(project_root, &RealGitExecutor)
}

/// Get current branch using a custom executor (testable version).
///
/// See [`current_branch`] for details.
pub fn current_branch_with_executor(
    project_root: &Path,
    executor: &impl GitExecutor,
) -> Result<String> {
    let args = vec![
        "rev-parse".to_string(),
        "--abbrev-ref".to_string(),
        "HEAD".to_string(),
    ];
    let output = executor.run_command(project_root, &args)?;
    Ok(output.trim().to_string())
}

/// Get short commit hash.
///
/// # Errors
///
/// Returns an error if the git command fails.
pub fn short_commit(project_root: &Path) -> Result<String> {
    short_commit_with_executor(project_root, &RealGitExecutor)
}

/// Get short commit using a custom executor (testable version).
///
/// See [`short_commit`] for details.
pub fn short_commit_with_executor(
    project_root: &Path,
    executor: &impl GitExecutor,
) -> Result<String> {
    let args = vec![
        "rev-parse".to_string(),
        "--short".to_string(),
        "HEAD".to_string(),
    ];
    let output = executor.run_command(project_root, &args)?;
    Ok(output.trim().to_string())
}

/// Top-level directory of the git repo containing `cwd`. Errors outside a repo.
pub fn repo_root(cwd: &Path) -> Result<PathBuf> {
    repo_root_with_executor(cwd, &RealGitExecutor)
}

/// Repo root using a custom executor (testable version). See [`repo_root`].
pub(crate) fn repo_root_with_executor(cwd: &Path, executor: &impl GitExecutor) -> Result<PathBuf> {
    rev_parse_path(cwd, executor, "--show-toplevel", "git repository root")
}

/// Absolute git dir of the repo containing `cwd` (`.git`, or
/// `.git/worktrees/<name>` in a linked worktree). Errors outside a repo.
pub fn git_dir(cwd: &Path) -> Result<PathBuf> {
    git_dir_with_executor(cwd, &RealGitExecutor)
}

/// Git dir using a custom executor (testable version). See [`git_dir`].
pub(crate) fn git_dir_with_executor(cwd: &Path, executor: &impl GitExecutor) -> Result<PathBuf> {
    rev_parse_path(cwd, executor, "--absolute-git-dir", "git dir")
}

/// Path printed by `git rev-parse <flag>` (trimmed, non-empty); `what` names
/// it in errors
fn rev_parse_path(
    cwd: &Path,
    executor: &impl GitExecutor,
    flag: &str,
    what: &str,
) -> Result<PathBuf> {
    let args = vec!["rev-parse".to_string(), flag.to_string()];
    let output = executor
        .run_command(cwd, &args)
        .with_context(|| format!("failed to resolve {what}"))?;
    let path = output.trim();
    anyhow::ensure!(
        !path.is_empty(),
        "failed to resolve {what}: empty `git rev-parse {flag}` output"
    );
    Ok(PathBuf::from(path))
}

/// Where a cwd-relative path lands relative to the execution root
#[derive(Debug, Clone, PartialEq, Eq)]
enum RelativePath {
    /// Below the root: the root-relative path
    Inside(String),
    /// The root itself (not a file)
    Root,
    /// Not under the root
    Outside,
}

/// Rewrite a cwd-relative (or absolute) path relative to `root` (physical,
/// see [`resolve_cli_files`]): `cwd.join(path)` with `..` resolved as the
/// OS does (see [`resolve_dots`]), stripped of `root`. If that fails,
/// retried with the path's symlinks resolved (a path through a symlinked
/// root; cwd is physical, a shell's `$PWD` may not be; see [`physical`]).
fn to_relative(cwd: &Path, root: &Path, path: &Path) -> RelativePath {
    let joined = resolve_dots(&cwd.join(path));
    let physical_rel = || {
        physical(&joined)
            .strip_prefix(root)
            .ok()
            .map(Path::to_path_buf)
    };
    let rel = joined.strip_prefix(root).ok().map(Path::to_path_buf);
    match rel.or_else(physical_rel) {
        None => RelativePath::Outside,
        Some(rel) if rel.as_os_str().is_empty() => RelativePath::Root,
        Some(rel) => RelativePath::Inside(rel.to_string_lossy().into_owned()),
    }
}

/// Absolute `path` without `.` / `..`. `..` follows symlinks as the OS
/// does (`gen/..` with `gen` a symlinked dir is the target's parent): the
/// part up to the last `..` is resolved by [`canonical_prefix`], the rest
/// lexically ([`normalize`]; also every `..` in a missing tail).
fn resolve_dots(path: &Path) -> PathBuf {
    let components: Vec<Component> = path.components().collect();
    let Some(last) = components.iter().rposition(|c| *c == Component::ParentDir) else {
        return normalize(path);
    };
    let prefix: PathBuf = components[..=last].iter().collect();
    let suffix: PathBuf = components[last + 1..].iter().collect();
    normalize(&canonical_prefix(&prefix).join(suffix))
}

/// `path` with `.` dropped and `..` popping the previous component
/// (lexically; `..` at the filesystem root stays there, like the OS does)
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Absolute `path` with the deepest existing ancestor canonicalised and
/// the missing rest re-appended as given (unchanged if none resolves)
fn canonical_prefix(path: &Path) -> PathBuf {
    let components: Vec<Component> = path.components().collect();
    let split = |n: usize| {
        let base = components[..n]
            .iter()
            .collect::<PathBuf>()
            .canonicalize()
            .ok()?;
        Some(base.join(components[n..].iter().collect::<PathBuf>()))
    };
    let resolved = (1..=components.len()).rev().find_map(split);
    resolved.unwrap_or_else(|| path.to_path_buf())
}

/// Absolute `path` (no `.` / `..`) with symlinks resolved: a dir (the
/// root through a symlink) fully, else only its parent dirs (see
/// [`canonical_prefix`]), so a missing file still resolves and a symlinked
/// file keeps its own name.
fn physical(path: &Path) -> PathBuf {
    match path.parent().zip(path.file_name()) {
        Some((parent, name)) if !path.is_dir() => canonical_prefix(parent).join(name),
        _ => canonical_prefix(path),
    }
}

/// `--files` paths resolved by [`resolve_cli_files`]
#[derive(Debug, PartialEq, Eq)]
pub struct CliFiles {
    /// Root-relative paths under the root, first occurrence order, no duplicates
    pub files: Vec<String>,
    /// One per path dropped or not found, naming it as given
    pub warnings: Vec<String>,
}

/// `--files` paths (cwd-relative or absolute) rewritten relative to `root`
/// (the execution root) by [`to_relative`]. Outside it, or `root` itself:
/// dropped with a warning. Inside but missing / not accessible: kept (a
/// container-only path; the cache gives such a check no key) with a
/// warning. Duplicates after rewriting are listed once. Every path outside
/// leaves `files` empty: the caller's error.
pub fn resolve_cli_files(cwd: &Path, root: &Path, paths: &[PathBuf]) -> CliFiles {
    // Physical, like the paths resolved against it (cwd, canonicalised parts)
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut files = IndexSet::new();
    let mut warnings = Vec::new();
    for path in paths {
        let given = path.display();
        let warning = match to_relative(cwd, &root, path) {
            RelativePath::Inside(rel) => {
                let file = root.join(&rel);
                // A duplicate was checked (and warned about) when first seen
                files
                    .insert(rel)
                    .then(|| access_warning(&file, path))
                    .flatten()
            }
            RelativePath::Root => Some(format!(
                "ignoring --files path naming the project root, not a file: {given}"
            )),
            RelativePath::Outside => Some(format!(
                "ignoring --files path outside the project: {given}"
            )),
        };
        warnings.extend(warning);
    }
    let files = files.into_iter().collect();
    CliFiles { files, warnings }
}

/// Warning about `--files` path `given` (resolved: `file`) when it does not
/// exist or cannot be checked
fn access_warning(file: &Path, given: &Path) -> Option<String> {
    let given = given.display();
    match file.try_exists() {
        Ok(true) => None,
        Ok(false) => Some(format!("--files path does not exist: {given}")),
        Err(e) => Some(format!("cannot access --files path {given}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`to_relative`] of `path` from cwd `/repo/tools`, root `/repo`
    fn from_tools(path: &str) -> RelativePath {
        to_relative(
            Path::new("/repo/tools"),
            Path::new("/repo"),
            Path::new(path),
        )
    }

    fn inside(rel: &str) -> RelativePath {
        RelativePath::Inside(rel.to_string())
    }

    #[rstest::rstest]
    #[case::cwd_relative("a.rs", "tools/a.rs")]
    #[case::absolute_inside("/repo/b.rs", "b.rs")]
    #[case::parent("../src/a.rs", "src/a.rs")]
    #[case::absolute_parent("/repo/tools/../src/a.rs", "src/a.rs")]
    #[case::inner_dot("../src/./a.rs", "src/a.rs")]
    #[case::leading_dot("./a.rs", "tools/a.rs")]
    #[case::down_and_up("x/../../src/a.rs", "src/a.rs")]
    #[case::above_filesystem_root("/../repo/a.rs", "a.rs")]
    fn to_relative_normalizes_into_the_root(#[case] path: &str, #[case] rel: &str) {
        assert_eq!(from_tools(path), inside(rel));
    }

    #[rstest::rstest]
    #[case::absolute("/etc/passwd")]
    #[case::escaping_parents("../../outside.rs")]
    #[case::sibling_with_root_prefix("/repository/a.rs")]
    fn to_relative_outside_the_root(#[case] path: &str) {
        assert_eq!(from_tools(path), RelativePath::Outside);
    }

    #[rstest::rstest]
    #[case::parent("..")]
    #[case::absolute("/repo")]
    #[case::down_and_up("../src/..")]
    fn to_relative_root_itself_is_no_file(#[case] path: &str) {
        assert_eq!(from_tools(path), RelativePath::Root);
    }

    /// `<tmp>/real/repo` holding `src/a.rs` and `src/l.rs -> a.rs`, plus
    /// `<tmp>/link -> real/repo`; the tempdir and the repo's physical path
    fn symlinked_repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("real/repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.rs"), "").unwrap();
        std::os::unix::fs::symlink("a.rs", repo.join("src/l.rs")).unwrap();
        std::os::unix::fs::symlink(&repo, tmp.path().join("link")).unwrap();
        let repo = repo.canonicalize().unwrap();
        (tmp, repo)
    }

    #[rstest::rstest]
    #[case::existing("src/a.rs", "src/a.rs")]
    #[case::missing_file("src/new.rs", "src/new.rs")]
    #[case::missing_dir("new/dir/x.rs", "new/dir/x.rs")]
    #[case::file_symlink_kept("src/l.rs", "src/l.rs")]
    fn to_relative_resolves_a_symlinked_root(#[case] path: &str, #[case] rel: &str) {
        let (tmp, repo) = symlinked_repo();
        let linked = tmp.path().join("link").join(path);
        assert_eq!(to_relative(&repo, &repo, &linked), inside(rel));
    }

    #[test]
    fn resolve_cli_files_canonicalizes_a_symlinked_root() {
        // cwd physical, root through the link
        let (tmp, repo) = symlinked_repo();
        let root = tmp.path().join("link");
        let resolved = resolve_cli_files(&repo.join("src"), &root, &["a.rs".into()]);
        assert_eq!(resolved.files, ["src/a.rs"]);
    }

    #[test]
    fn to_relative_root_through_a_symlink_is_the_root() {
        let (tmp, repo) = symlinked_repo();
        let link = tmp.path().join("link");
        assert_eq!(to_relative(&repo, &repo, &link), RelativePath::Root);
    }

    /// `<tmp>/repo` holding `src/`, `tools/config.rs`, `tools/gen ->
    /// <tmp>/outside/bin` (a dir outside the repo) and `tools/inner ->
    /// ../src` (inside it); the tempdir and the repo's physical path
    fn repo_with_dir_symlinks() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("tools")).unwrap();
        std::fs::create_dir_all(tmp.path().join("outside/bin")).unwrap();
        std::fs::write(repo.join("tools/config.rs"), "").unwrap();
        let outside = tmp.path().join("outside/bin");
        std::os::unix::fs::symlink(outside, repo.join("tools/gen")).unwrap();
        std::os::unix::fs::symlink("../src", repo.join("tools/inner")).unwrap();
        let repo = repo.canonicalize().unwrap();
        (tmp, repo)
    }

    #[rstest::rstest]
    #[case::symlink_out_of_the_repo("tools/gen/../config.rs", RelativePath::Outside)]
    #[case::symlink_in_the_repo("tools/inner/../config.rs", inside("config.rs"))]
    #[case::missing_dir("tools/new/../config.rs", inside("tools/config.rs"))]
    fn to_relative_parent_follows_a_symlinked_dir(
        #[case] path: &str,
        #[case] expected: RelativePath,
    ) {
        let (_tmp, repo) = repo_with_dir_symlinks();
        assert_eq!(to_relative(&repo, &repo, Path::new(path)), expected);
    }

    #[test]
    fn to_relative_symlinked_path_outside_the_root() {
        let (tmp, repo) = symlinked_repo();
        let outside = tmp.path().join("link/../elsewhere.rs");
        assert_eq!(to_relative(&repo, &repo, &outside), RelativePath::Outside);
    }

    /// [`resolve_cli_files`] of `paths` in a tempdir root holding `a.rs`,
    /// `b.rs` (cwd = root)
    fn resolve(paths: &[&str]) -> CliFiles {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.rs"), "").unwrap();
        std::fs::write(root.join("b.rs"), "").unwrap();
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        resolve_cli_files(&root, &root, &paths)
    }

    fn cli_files(files: &[&str], warnings: &[&str]) -> CliFiles {
        CliFiles {
            files: files.iter().map(|f| f.to_string()).collect(),
            warnings: warnings.iter().map(|w| w.to_string()).collect(),
        }
    }

    #[test]
    fn resolve_cli_files_drops_outside_paths_with_a_warning() {
        let warning = "ignoring --files path outside the project: /etc/passwd";
        let resolved = resolve(&["/etc/passwd", "a.rs"]);
        assert_eq!(resolved, cli_files(&["a.rs"], &[warning]));
    }

    #[test]
    fn resolve_cli_files_keeps_missing_paths_with_a_warning() {
        let resolved = resolve(&["./new.rs"]);
        let warning = "--files path does not exist: ./new.rs";
        assert_eq!(resolved, cli_files(&["new.rs"], &[warning]));
    }

    #[test]
    fn resolve_cli_files_keeps_unreadable_paths_with_the_error() {
        // `a.rs` is a file, so `a.rs/x` fails with ENOTDIR, not "not found"
        let resolved = resolve(&["a.rs/x"]);
        assert_eq!(resolved.files, ["a.rs/x"]);
        let [warning] = &resolved.warnings[..] else {
            panic!("one warning: {:?}", resolved.warnings);
        };
        assert!(
            warning.starts_with("cannot access --files path a.rs/x: "),
            "{warning}"
        );
    }

    #[test]
    fn resolve_cli_files_dedups_in_first_occurrence_order() {
        let resolved = resolve(&["b.rs", "a.rs", "./b.rs", "x/../a.rs"]);
        assert_eq!(resolved, cli_files(&["b.rs", "a.rs"], &[]));
    }

    #[test]
    fn resolve_cli_files_drops_the_root_with_a_warning() {
        let warning = "ignoring --files path naming the project root, not a file: .";
        let resolved = resolve(&[".", "a.rs"]);
        assert_eq!(resolved, cli_files(&["a.rs"], &[warning]));
    }

    #[test]
    fn resolve_cli_files_all_outside_leaves_none() {
        let resolved = resolve(&["/etc/passwd", "../x.rs"]);
        assert!(resolved.files.is_empty(), "{resolved:?}");
        assert_eq!(resolved.warnings.len(), 2, "{resolved:?}");
    }

    #[test]
    fn repo_root_trims_show_toplevel_output() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args == ["rev-parse", "--show-toplevel"])
            .times(1)
            .returning(|_, _| Ok("/home/u/repo\n".to_string()));
        let root = repo_root_with_executor(Path::new("/home/u/repo/src"), &mock).unwrap();
        assert_eq!(root, PathBuf::from("/home/u/repo"));
    }

    #[test]
    fn git_dir_uses_absolute_git_dir() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args == ["rev-parse", "--absolute-git-dir"])
            .times(1)
            .returning(|_, _| Ok("/home/u/repo/.git/worktrees/wt\n".to_string()));
        let dir = git_dir_with_executor(Path::new("/home/u/wt"), &mock).unwrap();
        assert_eq!(dir, PathBuf::from("/home/u/repo/.git/worktrees/wt"));
    }

    #[test]
    fn git_dir_err_on_empty_output() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .returning(|_, _| Ok("\n".to_string()));
        assert!(git_dir_with_executor(Path::new("/tmp"), &mock).is_err());
    }

    #[test]
    fn repo_root_err_on_git_error() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .returning(|_, _| Err(anyhow::anyhow!("not a git repository")));
        let err = repo_root_with_executor(Path::new("/tmp"), &mock).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a git repository"),
            "got: {err:#}"
        );
    }

    fn make_changed_files(files: Vec<&str>) -> ChangedFiles {
        ChangedFiles {
            files: files.into_iter().map(String::from).collect(),
            base_ref: "origin/development".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_is_empty() {
        let empty = make_changed_files(vec![]);
        assert!(empty.is_empty());

        let non_empty = make_changed_files(vec!["src/Foo.php"]);
        assert!(!non_empty.is_empty());
    }

    #[test]
    fn deletion_only_change_is_not_empty() {
        let mut deleted = make_changed_files(vec![]);
        deleted.deleted = vec!["src/Gone.php".to_string()];
        assert!(!deleted.is_empty());
    }

    fn re(pattern: &str) -> Regex {
        Regex::new(pattern).unwrap()
    }

    fn res(patterns: &[&str]) -> Vec<Regex> {
        patterns.iter().map(|p| re(p)).collect()
    }

    #[test]
    fn test_filter_by_pattern_php_files() {
        let files = make_changed_files(vec![
            "src/Service/Foo.php",
            "tests/Unit/FooTest.php",
            "config/services.yaml",
            "README.md",
        ]);

        let php_files = files.matching(&re(r"\.php$")).present;
        assert_eq!(php_files.len(), 2);
        assert!(php_files.contains(&"src/Service/Foo.php"));
        assert!(php_files.contains(&"tests/Unit/FooTest.php"));
    }

    #[test]
    fn test_filter_by_pattern_tests_only() {
        let files = make_changed_files(vec![
            "src/Service/Foo.php",
            "tests/Unit/FooTest.php",
            "tests/Integration/BarTest.php",
        ]);

        let test_files = files.matching(&re(r"^tests/.*\.php$")).present;
        assert_eq!(test_files.len(), 2);
        assert!(!test_files.contains(&"src/Service/Foo.php"));
    }

    #[test]
    fn test_filter_by_pattern_preserves_order() {
        let files = make_changed_files(vec!["c.rs", "a.rs", "b.rs", "README.md"]);
        let matched = files.matching(&re(r"\.rs$")).present;
        // Preserves insertion order from ChangedFiles.files
        assert_eq!(matched, vec!["c.rs", "a.rs", "b.rs"]);
    }

    #[test]
    fn test_apply_ignore_patterns() {
        let mut files = make_changed_files(vec![
            "src/Service/Foo.php",
            "README.md",
            "docs/CONTRIBUTING.md",
            ".github/workflows/ci.yml",
            "tests/Unit/FooTest.php",
        ]);

        files.apply_ignore_patterns(&res(&[r"\.md$", r"\.github/"]));

        assert_eq!(files.files.len(), 2);
        assert!(files.files.contains(&"src/Service/Foo.php".to_string()));
        assert!(files.files.contains(&"tests/Unit/FooTest.php".to_string()));
    }

    #[test]
    fn test_apply_ignore_patterns_empty_patterns() {
        let mut files = make_changed_files(vec!["src/Foo.php", "README.md"]);

        files.apply_ignore_patterns(&[]);

        // Should retain all files when no patterns
        assert_eq!(files.files.len(), 2);
    }

    #[test]
    fn apply_ignore_patterns_drops_deletions_too() {
        let mut files = make_changed_files(vec!["src/Foo.php"]);
        files.deleted = vec!["docs/old.md".to_string(), "src/Gone.php".to_string()];

        files.apply_ignore_patterns(&res(&[r"\.md$"]));

        assert_eq!(files.files, ["src/Foo.php"]);
        assert_eq!(files.deleted, ["src/Gone.php"]);
    }

    #[test]
    fn matching_keeps_deletions_apart() {
        let mut files = make_changed_files(vec!["src/Foo.php", "a.md"]);
        files.deleted = vec!["src/Gone.php".to_string(), "README.md".to_string()];
        let matches = files.matching(&re(r"\.php$"));
        assert_eq!(matches.present, ["src/Foo.php"]);
        assert_eq!(matches.deleted, ["src/Gone.php"]);
    }

    /// Exec root holding `a.rs`, dangling symlink `l.rs` and `locked/x.rs`
    /// in a dir whose permissions are removed (restored on drop)
    struct SplitRoot(tempfile::TempDir);

    impl Drop for SplitRoot {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let locked = self.0.path().join("locked");
            let _ = std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755));
        }
    }

    fn split_root() -> SplitRoot {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.rs"), "").unwrap();
        std::os::unix::fs::symlink("gone.rs", root.path().join("l.rs")).unwrap();
        std::fs::create_dir(root.path().join("locked")).unwrap();
        std::fs::write(root.path().join("locked/x.rs"), "").unwrap();
        let locked = root.path().join("locked");
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        SplitRoot(root)
    }

    /// Present: a file, a dangling symlink, a path that cannot be checked
    /// (permission denied: no proof of a deletion). Deleted: not found, or
    /// under a parent that is now a file
    #[test]
    fn split_listed_by_presence_on_disk() {
        let root = split_root();
        let paths = [
            "a.rs",
            "gone.rs",
            "l.rs",
            "locked/x.rs",
            "a.rs/x",
            "d/new.rs",
        ];
        let paths = paths.map(String::from).to_vec();

        let listed = stat_listed(root.0.path(), paths);
        let (files, deleted) = split_listed(listed, &IndexInfo::default());

        assert_eq!(files, ["a.rs", "l.rs", "locked/x.rs"]);
        assert_eq!(deleted, ["gone.rs", "a.rs/x", "d/new.rs"]);
    }

    /// A symlink to a directory is a file to git (mode 120000), neither a
    /// gitlink nor a file replaced by a directory: dropped, never deleted
    #[test]
    fn split_listed_drops_symlink_to_dir() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("d")).unwrap();
        std::os::unix::fs::symlink("d", root.path().join("link")).unwrap();

        let listed = stat_listed(root.path(), vec!["link".to_string()]);
        let (files, deleted) = split_listed(listed, &IndexInfo::default());

        assert!(files.is_empty(), "{files:?}");
        assert!(deleted.is_empty(), "{deleted:?}");
    }

    /// `ls-files -z -s -t` entries: gitlinks by mode, skip-worktree by tag
    #[test]
    fn index_info_parses_gitlinks_and_skip_worktree() {
        let out = "H 100644 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\ta.rs\0\
                   H 160000 1111111111111111111111111111111111111111 0\tsub\0\
                   S 100644 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\tsrc/a b.rs\0";

        let index = IndexInfo::parse(out);

        assert_eq!(index.gitlinks, HashSet::from(["sub".to_string()]));
        assert_eq!(
            index.skip_worktree,
            HashSet::from(["src/a b.rs".to_string()])
        );
    }

    /// A directory is dropped only as a gitlink (else a file replaced by a
    /// directory: deleted); an absent path is a change when skip-worktree
    #[test]
    fn split_listed_by_index() {
        let index = IndexInfo {
            gitlinks: HashSet::from(["sub".to_string()]),
            skip_worktree: HashSet::from(["sparse.rs".to_string()]),
        };
        let listed = [
            ("sub", OnDisk::Dir),
            ("b.rs", OnDisk::Dir),
            ("sparse.rs", OnDisk::Absent),
            ("gone.rs", OnDisk::Absent),
            ("a.rs", OnDisk::File),
        ];
        let listed = listed.map(|(path, kind)| (path.to_string(), kind)).to_vec();

        let (files, deleted) = split_listed(listed, &index);

        assert_eq!(files, ["sparse.rs", "a.rs"]);
        assert_eq!(deleted, ["b.rs", "gone.rs"]);
    }

    #[test]
    fn test_base_ref_preserved() {
        let files = ChangedFiles {
            files: vec!["test.php".to_string()],
            base_ref: "custom-branch".to_string(),
            ..Default::default()
        };

        assert_eq!(files.base_ref, "custom-branch");
    }

    /// Mock whose first candidate resolves: exactly one `git rev-parse`
    fn mock_resolving() -> MockGitExecutor {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args[0] == "rev-parse")
            .times(1)
            .returning(|_, _| Ok(String::new()));
        mock
    }

    /// Exec root holding `files` (parent dirs created)
    fn root_with(files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for file in files {
            let path = root.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        root
    }

    /// True for the `git diff` listings
    fn is_diff(args: &[String]) -> bool {
        args[0] == "diff"
    }

    /// True for the untracked listing (`ls-files --others`)
    fn is_untracked(args: &[String]) -> bool {
        args[0] == "ls-files" && args.iter().any(|a| a == "--others")
    }

    /// Expect one index read (`ls-files -z -s -t`) answering `entries`
    fn expect_index(mock: &mut MockGitExecutor, entries: &'static str) {
        mock.expect_run_command()
            .withf(|_, args: &[String]| args == ["ls-files", "-z", "-s", "-t"])
            .times(1)
            .returning(move |_, _| Ok(entries.to_string()));
    }

    /// `ls-files -s -t` entry of gitlink `sub`
    const SUB_GITLINK: &str = "H 160000 1111111111111111111111111111111111111111 0\tsub\0";

    /// No `--diff-filter`: deletions are listed too, told apart on disk
    #[test]
    fn get_changed_files_lists_every_change_type() {
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a.starts_with("--diff-filter")))
            .times(3)
            .returning(|_, _| Ok(String::new()));

        let _ = get_changed_files_with_executor(Path::new("/tmp"), "main", &mock).unwrap();
    }

    /// Listed paths absent from the exec root are deletions, whichever
    /// listing named them
    #[test]
    fn get_changed_files_splits_deletions_off() {
        let root = root_with(&["a.rs", "c.rs"]);
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Ok("a.rs\0gone.rs\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| is_diff(args) && !args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Ok("c.rs\0rm.rs\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| is_untracked(args))
            .times(1)
            .returning(|_, _| Ok(String::new()));
        expect_index(&mut mock, "");

        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        assert_eq!(result.files, ["a.rs", "c.rs"]);
        assert_eq!(result.deleted, ["gone.rs", "rm.rs"]);
    }

    #[test]
    fn get_changed_files_uses_merge_base_against_head() {
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "--merge-base")
                    && args.iter().any(|a| a == "HEAD")
                    && args.iter().any(|a| a == "origin/main")
            })
            .times(1)
            .returning(|_, _| Ok(String::new()));

        // Remaining calls (uncommitted diff + untracked ls-files) — no --merge-base
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        let _ = get_changed_files_with_executor(Path::new("/tmp"), "origin/main", &mock).unwrap();
    }

    #[test]
    fn get_changed_files_resolves_then_unions_three_listings() {
        use mockall::Sequence;
        let mut mock = mock_resolving();
        let mut seq = Sequence::new();

        // First listing: committed (merge-base) — returns a.rs, b.rs
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _| Ok("a.rs\0b.rs\0".to_string()));

        // Second listing: uncommitted — returns b.rs, c.rs
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                !args.iter().any(|a| a == "--merge-base")
                    && args.iter().any(|a| a == "HEAD")
                    && is_diff(args)
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _| Ok("b.rs\0c.rs\0".to_string()));

        // Third listing: untracked (ls-files --others --exclude-standard) — returns c.rs, d.rs
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args.iter().any(|a| a == "ls-files")
                    && args.iter().any(|a| a == "--others")
                    && args.iter().any(|a| a == "--exclude-standard")
            })
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _| Ok("c.rs\0d.rs\0".to_string()));

        let root = root_with(&["a.rs", "b.rs", "c.rs", "d.rs"]);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();

        // Committed-first order, untracked appended, deduped across all three sources
        assert_eq!(result.files, vec!["a.rs", "b.rs", "c.rs", "d.rs"]);
        assert_eq!(result.base_ref, "main");
    }

    #[test]
    fn get_changed_files_includes_untracked_when_no_diff() {
        let mut mock = mock_resolving();

        mock.expect_run_command()
            .withf(|_, args: &[String]| is_diff(args))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        // Mock returns only non-gitignored paths — the real git binary applies
        // --exclude-standard, we just test plumbing.
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "ls-files"))
            .times(1)
            .returning(|_, _| Ok("new_file.rs\0src/new_mod.rs\0".to_string()));

        let root = root_with(&["new_file.rs", "src/new_mod.rs"]);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        assert_eq!(result.files, vec!["new_file.rs", "src/new_mod.rs"]);
    }

    /// Every listing runs where it is called (the exec root) and prints
    /// paths relative to it, limited to its subtree: `--relative` for the
    /// diffs (whatever the user's `diff.relative`), plain `ls-files`. The
    /// diffs list a rename as both paths (`--no-renames`, whatever the
    /// user's `diff.renames`)
    #[test]
    fn get_changed_files_lists_paths_relative_to_the_run_dir() {
        let mut mock = mock_resolving();
        let expected: [&[&str]; 3] = [
            &[
                "diff",
                "-z",
                "--name-only",
                "--relative",
                "--no-renames",
                "--merge-base",
                "--end-of-options",
                "main",
                "HEAD",
                "--",
            ],
            &[
                "diff",
                "-z",
                "--name-only",
                "--relative",
                "--no-renames",
                "HEAD",
            ],
            &["ls-files", "-z", "--others", "--exclude-standard"],
        ];
        let root = root_with(&["src/0.rs", "src/1.rs", "src/2.rs"]);
        let svc = root.path().to_path_buf();
        for (i, args) in expected.into_iter().enumerate() {
            let output = format!("src/{i}.rs\0");
            let svc = svc.clone();
            mock.expect_run_command()
                .withf(move |dir, actual: &[String]| dir == svc && actual == args)
                .times(1)
                .return_once(move |_, _| Ok(output));
        }

        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        assert_eq!(result.files, vec!["src/0.rs", "src/1.rs", "src/2.rs"]);
    }

    #[test]
    fn get_changed_files_drops_untracked_nested_repo_dirs() {
        let mut mock = mock_resolving();

        mock.expect_run_command()
            .withf(|_, args: &[String]| is_diff(args))
            .times(2)
            .returning(|_, _| Ok(String::new()));

        // `ls-files --others` lists an untracked nested repo as `dir/`
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "ls-files"))
            .times(1)
            .returning(|_, _| Ok("sub/a.rs\0vendor/lib/\0".to_string()));

        let root = root_with(&["sub/a.rs"]);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        assert_eq!(result.files, vec!["sub/a.rs"]);
    }

    /// Exec root holding directory `sub/` (a submodule / nested repo checkout)
    /// and files `a.rs`, `.gitmodules`
    fn root_with_sub_dir() -> tempfile::TempDir {
        let root = root_with(&[".gitmodules"]);
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("a.rs"), "").unwrap();
        root
    }

    #[test]
    fn get_changed_files_drops_gitlink_dirs_from_the_diffs() {
        let root = root_with_sub_dir();
        let mut mock = mock_resolving();
        // A submodule pointer bump (committed) and a dirty submodule
        // (uncommitted) are both listed as a bare `sub`
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Ok("sub\0.gitmodules\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base") && is_diff(args))
            .times(1)
            .returning(|_, _| Ok("a.rs\0sub\0gone.rs\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| is_untracked(args))
            .times(1)
            .returning(|_, _| Ok(String::new()));
        expect_index(&mut mock, SUB_GITLINK);

        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        // Files kept in order; `gone.rs` is missing on disk: not a dir, deleted
        assert_eq!(result.files, vec![".gitmodules", "a.rs"]);
        assert_eq!(result.deleted, vec!["gone.rs"]);
    }

    #[test]
    fn get_staged_files_drops_gitlink_dirs() {
        let root = root_with_sub_dir();
        let mut mock = MockGitExecutor::new();
        // Staged submodule pointer bump, listed as a bare `sub`
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--cached"))
            .times(1)
            .returning(|_, _| Ok(".gitmodules\0sub\0a.rs\0".to_string()));
        expect_index(&mut mock, SUB_GITLINK);

        let result = get_staged_files_with_executor(root.path(), &mock).unwrap();
        assert_eq!(result.files, vec![".gitmodules", "a.rs"]);
        assert!(result.deleted.is_empty());
    }

    /// The index read for a path that is no file on disk fails like the
    /// listings: the error propagates
    #[test]
    fn get_changed_files_index_failure_propagates() {
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| is_diff(args))
            .times(2)
            .returning(|_, _| Ok("gone.rs\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| is_untracked(args))
            .times(1)
            .returning(|_, _| Ok(String::new()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "-s"))
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("index unreadable")));

        let root = root_with(&[]);
        let err = get_changed_files_with_executor(root.path(), "main", &mock).unwrap_err();
        assert_eq!(format!("{err:#}"), "index unreadable");
    }

    #[test]
    fn get_changed_files_committed_failure_propagates() {
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("fatal: no merge base found")));

        let err = get_changed_files_with_executor(Path::new("/tmp"), "main", &mock).unwrap_err();
        assert_eq!(format!("{err:#}"), "fatal: no merge base found");
    }

    fn default_git_config() -> crate::config::GitConfig {
        crate::config::GitConfig {
            base_branch: "main".to_string(),
            fallback_branch: "HEAD~1".to_string(),
        }
    }

    #[test]
    fn detect_changes_errors_when_uncommitted_diff_fails() {
        let mut mock = mock_resolving();

        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Ok("committed.rs\0".to_string()));

        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base") && is_diff(args))
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("uncommitted diff blew up")));

        let result = detect_changes_with_executor(Path::new("/tmp"), &default_git_config(), &mock);
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("uncommitted diff blew up"), "got: {msg}");
    }

    #[test]
    fn detect_changes_errors_when_untracked_list_fails() {
        let mut mock = mock_resolving();

        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Ok("a.rs\0".to_string()));

        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base") && is_diff(args))
            .times(1)
            .returning(|_, _| Ok(String::new()));

        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "ls-files"))
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("ls-files refused")));

        let result = detect_changes_with_executor(Path::new("/tmp"), &default_git_config(), &mock);
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("ls-files refused"), "got: {msg}");
    }

    #[test]
    fn get_staged_files_reads_only_the_index() {
        let mut mock = MockGitExecutor::new();
        // Index diff only: no base ref, unstaged diff or untracked
        mock.expect_run_command()
            .withf(|_, args: &[String]| {
                args == [
                    "diff",
                    "-z",
                    "--cached",
                    "--name-only",
                    "--relative",
                    "--no-renames",
                ]
            })
            .times(1)
            .returning(|_, _| Ok("a.rs\0src/b.rs\0gone.rs\0".to_string()));
        // `gone.rs` is no file on disk: the index entries tell it apart
        expect_index(&mut mock, "");

        let root = root_with(&["a.rs", "src/b.rs"]);
        let result = get_staged_files_with_executor(root.path(), &mock).unwrap();

        // gone.rs staged (deleted, or changed then deleted on disk): deleted
        assert_eq!(result.files, vec!["a.rs", "src/b.rs"]);
        assert_eq!(result.deleted, vec!["gone.rs"]);
        assert_eq!(result.base_ref, STAGED_BASE_REF);
        assert!(result.is_staged());
        assert!(!result.is_cli_files());
    }

    #[test]
    fn path_listings_are_nul_separated() {
        let mut mock = mock_resolving();
        // Right after the subcommand: before `--end-of-options` / `--`
        mock.expect_run_command()
            .withf(|_, args: &[String]| args[1] == "-z")
            .times(3)
            .returning(|_, _| Ok(String::new()));
        get_changed_files_with_executor(Path::new("/tmp"), "main", &mock).unwrap();
    }

    #[test]
    fn nul_separated_paths_keep_quotes_newlines_and_unicode() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .returning(|_, _| Ok("src/café.py\0src/new\nline.py\0".to_string()));
        mock.expect_run_command()
            .withf(|_, args: &[String]| !args.iter().any(|a| a == "--merge-base"))
            .returning(|_, _| Ok("src/a\"b.py\0src/back\\slash.py\0".to_string()));

        let names = [
            "src/café.py",
            "src/new\nline.py",
            "src/a\"b.py",
            "src/back\\slash.py",
        ];
        let root = root_with(&names);
        let result = get_changed_files_with_executor(root.path(), "main", &mock).unwrap();
        assert_eq!(
            result.files,
            vec![
                "src/café.py",
                "src/new\nline.py",
                "src/a\"b.py",
                "src/back\\slash.py"
            ]
        );
    }

    #[test]
    fn non_utf8_output_names_the_bad_entry() {
        let err = NonUtf8Output::new(b"ok.rs\0src/caf\xff.py\0");
        assert_eq!(
            err.to_string(),
            "git printed a non-UTF-8 path `src/caf\u{fffd}.py`: ci-tui needs UTF-8 file names, \
             rename it (or bypass git with --files)"
        );
    }

    #[test]
    fn non_utf8_output_keeps_newlines_inside_names() {
        // `-z` entry with a newline: named whole, not just its last line
        let err = NonUtf8Output::new(b"ok.rs\0dir\nsub/caf\xff.py\0");
        assert_eq!(err.0, "dir\nsub/caf\u{fffd}.py");
        // Non-`-z` output (rev-parse): trailing newline dropped
        assert_eq!(
            NonUtf8Output::new(b"/caf\xff/repo\n").0,
            "/caf\u{fffd}/repo"
        );
    }

    /// [`mock_resolving`] whose committed diff prints a non-UTF-8 path
    fn mock_non_utf8_diff() -> MockGitExecutor {
        let mut mock = mock_resolving();
        mock.expect_run_command()
            .withf(|_, args: &[String]| args.iter().any(|a| a == "--merge-base"))
            .times(1)
            .returning(|_, _| Err(NonUtf8Output::new(b"caf\xff.py\0").into()));
        mock
    }

    #[test]
    fn detect_changes_does_not_fall_back_past_non_utf8_output() {
        // Only origin/main is diffed: falling back would use the wrong base
        let mock = mock_non_utf8_diff();
        let err = detect_changes_with_executor(Path::new("/tmp"), &default_git_config(), &mock)
            .unwrap_err();
        assert!(err.is::<NonUtf8Output>(), "got: {err:#}");
    }

    #[test]
    fn get_changed_files_non_utf8_is_not_a_bad_ref() {
        let mock = mock_non_utf8_diff();
        let err = get_changed_files_with_executor(Path::new("/tmp"), "main", &mock).unwrap_err();
        assert!(err.is::<NonUtf8Output>(), "got: {err:#}");
    }

    #[test]
    fn non_utf8_output_is_found_through_context() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .returning(|_, _| Err(NonUtf8Output::new(b"caf\xff.py\0").into()));

        let err = get_staged_files_with_executor(Path::new("/tmp"), &mock).unwrap_err();
        assert!(format!("{err:#}").starts_with("could not read staged files"));
        assert!(err.is::<NonUtf8Output>(), "got: {err:#}");
    }

    #[test]
    fn get_staged_files_propagates_git_error() {
        let mut mock = MockGitExecutor::new();
        mock.expect_run_command()
            .times(1)
            .returning(|_, _| Err(anyhow::anyhow!("not a git repository")));

        let err = get_staged_files_with_executor(Path::new("/tmp"), &mock).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a git repository"),
            "got: {err:#}"
        );
    }

    /// [`GitFailed`] of the real binary running `args` in `dir`
    fn git_failure(dir: &Path, args: &[&str]) -> GitFailed {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        RealGitExecutor
            .run_command(dir, &args)
            .unwrap_err()
            .downcast::<GitFailed>()
            .unwrap()
    }

    #[test]
    fn real_executor_keeps_exit_code_of_missing_ref() {
        if crate::watch::tests::in_git_hook() {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(init.success());

        let failed = git_failure(tmp.path(), &["rev-parse", "--verify", "--quiet", "nosuch"]);
        assert_eq!(failed.code, Some(1));
    }

    #[test]
    fn real_executor_keeps_exit_code_outside_a_repo() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Explicit dir: a plain tempdir could sit in a work tree, or a hook's
        // GIT_DIR could redirect git to one
        let args = [
            "--git-dir=not-a-repo",
            "rev-parse",
            "--verify",
            "--quiet",
            "nosuch",
        ];
        let failed = git_failure(tmp.path(), &args);
        assert_eq!(failed.code, Some(128));
        assert_eq!(
            failed.to_string(),
            format!("git command failed: {}", failed.stderr)
        );
        assert!(failed.stderr.contains("not a git repository"), "{failed}");
    }

    #[test]
    fn is_staged_false_for_base_ref_and_cli_files() {
        assert!(!make_changed_files(vec![]).is_staged());
        let cli = ChangedFiles {
            files: vec![],
            base_ref: CLI_FILES_BASE_REF.to_string(),
            ..Default::default()
        };
        assert!(!cli.is_staged());
    }

    #[test]
    fn cli_files_base_ref_is_human_readable() {
        assert_eq!(CLI_FILES_BASE_REF, "--files (manual)");
        assert_ne!(CLI_FILES_BASE_REF, "cli");
    }
}
