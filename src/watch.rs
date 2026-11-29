//! `--watch` (TUI): saving files re-runs the checks they affect.
//!
//! A `notify` watcher on each dir of the execution root worth watching
//! ([`walk`]: not gitignored, not `.git/` / `.ci-tui/`, not a nested repo;
//! dirs created later are added as they appear) feeds a thread that
//! debounces bursts of saves into one batch ([`next_batch`]), keeps the
//! exec-root-relative paths worth checking ([`keep_paths`]: also not editor
//! temp files, not matched by `ignore_patterns`, not gitignored; tracked
//! files removed kept) and sends the checks they affect
//! ([`affected_checks`]), each with its saved inputs ([`WatchBatch`]), to
//! the TUI, which re-runs them like `r`.

use crate::cache::saved_inputs;
use crate::checks::{select_checks, CheckFiles, CheckToRun, Decision};
use crate::config::CiConfig;
use crate::git::{stat_listed, ChangedFiles, OnDisk, CLI_FILES_BASE_REF};
use crate::test_discovery::run_with_timeout;
use anyhow::{Context, Result};
use ignore::{DirEntry, WalkBuilder};
use notify::event::{EventKind, ModifyKind, RemoveKind};
use notify::{PathOp, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Quiet window closing a batch: saves within it re-run checks once
const DEBOUNCE: Duration = Duration::from_millis(300);
/// Longest a batch waits for quiet, so constant writes elsewhere cannot
/// hold back saves
const MAX_BATCH_WAIT: Duration = Duration::from_secs(2);
/// Root-relative dirs never watched for saves: git's own writes and
/// ci-tui's (result cache under `.git/`, logs) would re-trigger checks
const ALWAYS_IGNORED: [&str; 2] = [".git/", ".ci-tui/"];
/// Longest a git command of [`keep_paths`] may take: after it a
/// `check-ignore` drops the batch, a `diff` finds no tracked removals
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Running watcher; dropping it stops watching (and its batch thread)
pub struct Watch {
    _watcher: Arc<Mutex<RecommendedWatcher>>,
}

/// Checks a batch of saves selects, for the TUI
#[derive(Debug)]
pub struct WatchBatch {
    pub checks: Vec<SavedCheck>,
}

/// A check a batch of saves selects
#[derive(Debug)]
pub struct SavedCheck {
    pub check: CheckToRun,
    /// The batch's kept saved files, exec-root-relative (sorted, deduped)
    /// that are the check's inputs ([`saved_inputs`]), all of them for a
    /// check without any: their content tells apart what its run covered or
    /// wrote itself ([`crate::ui::app::App::queue_watch`])
    pub saved: Vec<String>,
}

/// Watched tree: the exec root, where changed-file paths resolve (local
/// mode: the repo root; docker mode: the project dir, saves outside it
/// cannot resolve in the container)
struct Root {
    /// Canonical path
    path: PathBuf,
    /// `path` is in a git repo (at its top or below): gitignored paths
    /// (parent dirs' `.gitignore`s included) are neither watched nor checked
    git: bool,
}

/// Watch `exec_root`, sending each batch's [`affected_checks`] to `tx`,
/// with paths relative to it. Errors when the watcher cannot start (e.g.
/// inotify watch limit reached).
pub fn start(
    config: Arc<CiConfig>,
    exec_root: PathBuf,
    tx: UnboundedSender<WatchBatch>,
) -> Result<Watch> {
    let root = watch_root(&exec_root);
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Watch errors (e.g. a vanished dir) only lose those events
        if let Some(event) = event.ok().filter(|e| is_save(&e.kind)) {
            event.paths.into_iter().for_each(|p| drop(event_tx.send(p)));
        }
    })
    .context("--watch: failed to create file watcher")?;
    let failed = || format!("--watch: failed to watch {}", root.path.display());
    watcher
        .watch(&root.path, RecursiveMode::NonRecursive)
        .with_context(failed)?;
    let (dirs, _) = walk(&root, &root.path);
    add_watches(&mut watcher, &dirs).with_context(failed)?;
    let watcher = Arc::new(Mutex::new(watcher));
    let weak = Arc::downgrade(&watcher);
    std::thread::Builder::new()
        .name("watch".to_string())
        .spawn(move || watch_loop(&event_rx, &root, &weak, &config, &tx))
        .context("--watch: failed to start watch thread")?;
    Ok(Watch { _watcher: watcher })
}

/// [`Root`] of `exec_root`: its real path (watchers may report events
/// under it, e.g. macOS FSEvents; saved paths and discovered tests resolve
/// under it alike)
fn watch_root(exec_root: &Path) -> Root {
    Root {
        path: exec_root
            .canonicalize()
            .unwrap_or_else(|_| exec_root.to_path_buf()),
        git: crate::git::repo_root(exec_root).is_ok(),
    }
}

/// Batch thread: until the watcher or the TUI is gone, watch new dirs and
/// send each batch's affected checks
fn watch_loop(
    events: &Receiver<PathBuf>,
    root: &Root,
    watcher: &Weak<Mutex<RecommendedWatcher>>,
    config: &CiConfig,
    tx: &UnboundedSender<WatchBatch>,
) {
    while let Some(mut batch) = next_batch(events, DEBOUNCE, MAX_BATCH_WAIT) {
        let Some(watcher) = watcher.upgrade() else {
            return;
        };
        let found = watch_new_dirs(&watcher, root, &batch);
        drop(watcher);
        batch.extend(found);
        let saved = keep_paths(root, batch, config);
        let batch = watch_batch(config, saved, &root.path);
        if !batch.checks.is_empty() && tx.send(batch).is_err() {
            return;
        }
    }
}

/// A file content / name change: create, modify (not metadata only), remove.
/// Not a directory's removal (`rm -r`): its path is no file (gone, it would
/// pass as a deletion); the removals of its files are saves.
fn is_save(kind: &EventKind) -> bool {
    match kind {
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        EventKind::Remove(RemoveKind::Folder) => false,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => true,
        _ => false,
    }
}

/// Dirs under `dir` (itself included) worth watching, and the files in
/// them. Below it, a dir is skipped (with its subtree) when gitignored (in
/// a repo; nested `.gitignore`s count), `.git/` / `.ci-tui/`, or a nested
/// repo / submodule ([`watchable`]).
fn walk(root: &Root, dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let base = root.path.clone();
    let (dirs, files): (Vec<DirEntry>, Vec<DirEntry>) = WalkBuilder::new(dir)
        .hidden(false)
        .ignore(false)
        .parents(root.git)
        .git_ignore(root.git)
        .git_exclude(root.git)
        .git_global(root.git)
        .filter_entry(move |entry| !is_dir(entry) || watchable(&base, entry.path()))
        .build()
        // Unreadable entries only lose their saves
        .filter_map(Result::ok)
        .partition(is_dir);
    let paths = |entries: Vec<DirEntry>| entries.into_iter().map(DirEntry::into_path).collect();
    (paths(dirs), paths(files))
}

fn is_dir(entry: &DirEntry) -> bool {
    entry.file_type().is_some_and(|t| t.is_dir())
}

/// Dir `path` below `base` may be watched: not `.git/` / `.ci-tui/`, not a
/// nested repo or submodule (it has a `.git` entry)
fn watchable(base: &Path, path: &Path) -> bool {
    let Some(rel) = path
        .strip_prefix(base)
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
    else {
        return false;
    };
    let rel = format!("{}/", rel.to_string_lossy());
    !ALWAYS_IGNORED.iter().any(|d| rel.starts_with(d)) && !path.join(".git").exists()
}

/// Watch each of `dirs` non-recursively; one gone meanwhile is skipped
fn add_watches(watcher: &mut RecommendedWatcher, dirs: &[PathBuf]) -> notify::Result<()> {
    let mut ops: Vec<_> = dirs
        .iter()
        .map(|dir| PathOp::watch_non_recursive(dir.clone()))
        .collect();
    // The batch stops at the first failed op; a vanished dir is skipped and
    // the rest retried
    while let Err(e) = watcher.update_paths(ops) {
        if e.origin.is_none() || !matches!(e.source.kind, notify::ErrorKind::PathNotFound) {
            return Err(e.source);
        }
        ops = e.remaining;
    }
    Ok(())
}

/// Watch the dirs `batch` created (and their subdirs) like the initial
/// ones ([`walk`]); returns the files already in them, as saved when the
/// dir appeared: they were written before the watch (`mkdir -p` + write,
/// checkout)
fn watch_new_dirs(
    watcher: &Mutex<RecommendedWatcher>,
    root: &Root,
    batch: &[PathBuf],
) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for dir in batch {
        let new = dir.is_dir() && seen.insert(dir) && watchable(&root.path, dir);
        if !new || dir_gitignored(root, dir) {
            continue;
        }
        let (dirs, files) = walk(root, dir);
        let mut watcher = watcher.lock().unwrap_or_else(PoisonError::into_inner);
        // A failed watch (watch limit) only loses saves there
        let _ = add_watches(&mut watcher, &dirs);
        found.extend(files);
    }
    found
}

/// Dir `dir` is gitignored; when git fails it is not (watched: its saved
/// files still go through [`keep_paths`])
fn dir_gitignored(root: &Root, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(&root.path) else {
        return false;
    };
    let rel = format!("{}/", rel.to_string_lossy());
    gitignored(root, &[rel]).is_some_and(|ignored| !ignored.is_empty())
}

/// Next batch from `rx`: blocks for a first item, then takes items until
/// none came for `quiet` or `max_wait` passed since the first (also while
/// items keep coming). `None` once `rx` is disconnected and drained.
fn next_batch<T>(rx: &Receiver<T>, quiet: Duration, max_wait: Duration) -> Option<Vec<T>> {
    let mut batch = vec![rx.recv().ok()?];
    let deadline = Instant::now() + max_wait;
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    while let Some(left) = left() {
        match rx.recv_timeout(quiet.min(left)) {
            Ok(item) => batch.push(item),
            Err(_) => break,
        }
    }
    Some(batch)
}

/// Saved `paths` as sorted, deduped root-relative files worth checking:
/// under `root`, not in `.git/` / `.ci-tui/`, not editor temp files, not
/// matched by `ignore_patterns`, not directories, and not gitignored (none
/// of these when git fails in a repo: better a lost batch than re-running
/// on ignored files). Cheap filters first: a build can save thousands of
/// paths per batch. Tracked removals ([`tracked_removals`]) are kept,
/// directory or gitignored: they are deletions.
fn keep_paths(root: &Root, paths: Vec<PathBuf>, config: &CiConfig) -> Vec<String> {
    let mut files: Vec<String> = paths
        .into_iter()
        .filter_map(|path| {
            Some(
                path.strip_prefix(&root.path)
                    .ok()?
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .filter(|file| worth_checking(file, config))
        .collect();
    files.sort();
    files.dedup();
    let listed = stat_listed(&root.path, files);
    let removed = tracked_removals(root, &listed);
    let mut files: Vec<String> = listed
        .into_iter()
        .filter(|(file, kind)| {
            !matches!(kind, OnDisk::Dir | OnDisk::DirLink) && !removed.contains(file)
        })
        .map(|(file, _)| file)
        .collect();
    if !files.is_empty() {
        match gitignored(root, &files) {
            Some(ignored) => files.retain(|file| !ignored.contains(file)),
            None => files.clear(),
        }
    }
    files.extend(
        removed
            .into_iter()
            .filter(|file| worth_checking(file, config)),
    );
    files.sort();
    files.dedup();
    files
}

/// Root-relative `file` passes the cheap filters: not the root, not in
/// `.git/` / `.ci-tui/`, not an editor temp file, not `ignore_patterns`
fn worth_checking(file: &str, config: &CiConfig) -> bool {
    !file.is_empty()
        && !ALWAYS_IGNORED.iter().any(|d| file.starts_with(d))
        && !is_editor_temp(file)
        && !config.should_ignore_file(file)
}

/// The tracked files the saves removed: the working tree's deletions
/// ([`deleted_in_worktree`]) that are a saved path (a tracked file replaced
/// by a directory too) or under a saved path that is gone (a directory
/// moved away is reported as its path only). Git listing them is the proof:
/// `check-ignore` would call a `git rm`'d file matching `.gitignore`
/// ignored. Empty outside a repo, when every saved path is a file, or when
/// git fails.
fn tracked_removals(root: &Root, listed: &[(String, OnDisk)]) -> HashSet<String> {
    if !root.git || !listed.iter().any(|(_, kind)| kind.not_a_file()) {
        return HashSet::new();
    }
    let Some(deleted) = deleted_in_worktree(root) else {
        return HashSet::new();
    };
    let saved: HashSet<&str> = listed.iter().map(|(file, _)| file.as_str()).collect();
    let gone: Vec<String> = listed
        .iter()
        .filter(|(_, kind)| *kind == OnDisk::Absent)
        .map(|(file, _)| format!("{file}/"))
        .collect();
    let removed = |entry: &String| {
        saved.contains(entry.as_str()) || gone.iter().any(|dir| entry.starts_with(dir))
    };
    deleted.into_iter().filter(removed).collect()
}

/// Tracked files missing from the working tree under `root` (relative to
/// it): `git diff --diff-filter=D HEAD`. `None` when git fails (unborn
/// HEAD too) or times out.
fn deleted_in_worktree(root: &Root) -> Option<Vec<String>> {
    let mut command = Command::new("git");
    crate::utils::own_process_group(&mut command)
        .args([
            "diff",
            "-z",
            "--name-only",
            "--no-renames",
            "--relative",
            "--diff-filter=D",
            "HEAD",
        ])
        .current_dir(&root.path);
    let output = run_with_timeout(command, "", GIT_TIMEOUT).ok()?;
    if output.code != Some(0) {
        return None;
    }
    let deleted = output.stdout.split('\0').filter(|path| !path.is_empty());
    Some(deleted.map(str::to_string).collect())
}

/// Editor temp file written beside a save (by file name): vim's `4913`
/// probe, swap files (`*.swp`, `*.swx`), backups (`*~`), emacs lock (`.#*`)
/// and auto-save (`#*#`) files
fn is_editor_temp(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    let autosave = name.len() > 1 && name.starts_with('#') && name.ends_with('#');
    name == "4913"
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with('~')
        || name.starts_with(".#")
        || autosave
}

/// `files` (root-relative; `dir/` for a dir) that git ignores, run in
/// `root` (in a subdir git takes and prints paths relative to it); tracked
/// files never are. None outside a repo. `None` when git fails (exit other
/// than 0 / 1) or times out.
fn gitignored(root: &Root, files: &[String]) -> Option<HashSet<String>> {
    if !root.git {
        return Some(HashSet::new());
    }
    let mut command = Command::new("git");
    crate::utils::own_process_group(&mut command)
        .args(["check-ignore", "--stdin", "-z"])
        .current_dir(&root.path);
    let input: String = files.iter().map(|file| format!("{file}\0")).collect();
    let output = run_with_timeout(command, &input, GIT_TIMEOUT).ok()?;
    // Exit 1 = none ignored; output is empty then
    if !matches!(output.code, Some(0 | 1)) {
        return None;
    }
    let ignored = output.stdout.split('\0').filter(|path| !path.is_empty());
    Some(ignored.map(str::to_string).collect())
}

/// Checks the saved `files` select to run automatically (not on-demand or
/// skipped); none for no files. A saved path gone from `exec_root` (a
/// removal, or a directory now) is a deletion ([`ChangedFiles::listed`]):
/// it fires triggers, never reaches `{files}`. A `{files}` check whose
/// matches are only deletions is skipped here but affected all the same:
/// its refresh tells whether other changed files are left to run on.
/// Blocking: test discovery reads files.
pub fn affected_checks(config: &CiConfig, files: Vec<String>, exec_root: &Path) -> Vec<CheckToRun> {
    if files.is_empty() {
        return Vec::new();
    }
    let saved = ChangedFiles::listed(files, CLI_FILES_BASE_REF.to_string(), exec_root);
    let selected = select_checks(config, &saved, exec_root, false);
    let affected = |check: &CheckToRun| match check.files {
        CheckFiles::SkippedNoMatch => check
            .trigger_inputs
            .iter()
            .any(|path| saved.deleted.contains(path)),
        _ => check.decision() == Decision::Run,
    };
    selected.checks.into_iter().filter(affected).collect()
}

/// [`affected_checks`] of the saved `files`, each with its saved inputs,
/// told apart by path under `root`, the watch root (canonical), where the
/// saved paths and discovered tests both resolve. Blocking, like
/// [`affected_checks`].
pub fn watch_batch(config: &CiConfig, files: Vec<String>, root: &Path) -> WatchBatch {
    let with_inputs = |check: CheckToRun| SavedCheck {
        saved: saved_inputs(&check, root),
        check,
    };
    let checks = affected_checks(config, files, root);
    WatchBatch {
        checks: checks.into_iter().map(with_inputs).collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc;

    // Edge case: `lint` runs on PHP files, `yaml` on YAML files; vendor/ ignored
    fn config() -> CiConfig {
        serde_yaml::from_str(
            r#"
version: 2
runner: local
git: { base_branch: main, fallback_branch: HEAD~1 }
ignore_patterns: ['^vendor/']
file_patterns:
  php: { pattern: '\.php$' }
  yaml: { pattern: '\.ya?ml$' }
checks:
  fast:
    checks:
      lint: { name: Lint, command: "lint {files}", triggers: { file_pattern: php } }
      yaml: { name: Yaml, command: "yaml {files}", triggers: { file_pattern: yaml } }
"#,
        )
        .unwrap()
    }

    /// Watched tree at `path`; `git`: a repo
    fn root(path: &Path, git: bool) -> Root {
        Root {
            path: path.to_path_buf(),
            git,
        }
    }

    /// #270: removing a directory (`rm -r`) is not a save of its path: its
    /// files' removals are; a file removal (or an unknown kind) is
    #[test]
    fn test_folder_removal_is_no_save() {
        assert!(!is_save(&EventKind::Remove(RemoveKind::Folder)));
        assert!(is_save(&EventKind::Remove(RemoveKind::File)));
        assert!(is_save(&EventKind::Remove(RemoveKind::Any)));
    }

    /// #270: a removed file is a deletion: it fires the triggers it matches
    /// but never reaches `{files}`. A check without `{files}` runs its full
    /// command; a `{files}` check left with nothing is sent all the same:
    /// its refresh decides (other changed files to run on, or skipped)
    #[test]
    fn test_removed_file_is_a_deletion() {
        // Edge case: `all` runs its full command on PHP changes
        let config: CiConfig = serde_yaml::from_str(
            r#"
version: 2
runner: local
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  php: { pattern: '\.php$' }
checks:
  fast:
    checks:
      lint: { name: Lint, command: "lint {files}", triggers: { file_pattern: php } }
      all: { name: All, command: "all", triggers: { file_pattern: php } }
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();

        let batch = watch_batch(&config, vec!["gone.php".to_string()], dir.path());

        let ids: Vec<&str> = batch.checks.iter().map(|c| c.check.id()).collect();
        assert_eq!(ids, ["lint", "all"]);
        let (lint, all) = (&batch.checks[0], &batch.checks[1]);
        assert_eq!(lint.check.files, crate::checks::CheckFiles::SkippedNoMatch);
        assert_eq!(all.check.files, crate::checks::CheckFiles::RunAll);
        for check in &batch.checks {
            assert_eq!(check.saved, ["gone.php"], "the removal is its saved input");
        }
    }

    /// guard: a save `files_filter` keeps out of `{files}` (no deletion)
    /// leaves the check skipped: not sent
    #[test]
    fn test_files_filter_dropped_save_sends_no_skipped_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A.php"), "a").unwrap();
        let mut config = config();
        let lint = &mut config.checks["fast"].checks["lint"];
        let triggers = lint.triggers.as_mut().unwrap();
        triggers.files_filter = Some(regex::Regex::new(r"Test\.php$").unwrap());

        let checks = affected_checks(&config, vec!["A.php".to_string()], dir.path());

        assert!(checks.is_empty(), "{:?}", ids(&checks));
    }

    /// `keep_paths` of `paths` under a fake root (no git: nothing gitignored)
    fn kept(paths: &[&str]) -> Vec<String> {
        let root = root(Path::new("/nonexistent-ci-tui-watch"), false);
        let paths = paths.iter().map(|p| root.path.join(p)).collect();
        keep_paths(&root, paths, &config())
    }

    #[test]
    fn test_burst_of_saves_is_one_batch() {
        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let sender = std::thread::spawn(move || {
            for i in 0..5 {
                tx.send(i).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            // Still connected: the batch must end on the quiet window
            let _ = done_rx.recv();
        });
        let quiet = Duration::from_millis(200);

        let batch = next_batch(&rx, quiet, Duration::from_secs(10));

        assert_eq!(batch, Some(vec![0, 1, 2, 3, 4]));
        drop(done_tx);
        sender.join().unwrap();
        assert_eq!(next_batch(&rx, quiet, Duration::from_secs(10)), None);
    }

    #[test]
    fn test_saves_after_quiet_window_are_next_batch() {
        let (tx, rx) = mpsc::channel();
        let quiet = Duration::from_millis(50);
        tx.send(1).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            tx.send(2).unwrap();
        });

        assert_eq!(
            next_batch(&rx, quiet, Duration::from_secs(10)),
            Some(vec![1])
        );
        assert_eq!(
            next_batch(&rx, quiet, Duration::from_secs(10)),
            Some(vec![2])
        );
        sender.join().unwrap();
    }

    #[test]
    fn test_constant_saves_flush_at_max_wait() {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let sender = std::thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = tx.send(0);
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let started = Instant::now();
        let batch = next_batch(&rx, Duration::from_millis(100), Duration::from_millis(300));

        assert!(batch.is_some_and(|b| !b.is_empty()));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "flushed at max wait"
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sender.join().unwrap();
    }

    /// Saves queued faster than the batch drains them (a build) still end
    /// the batch at `max_wait`, not once drained
    #[test]
    fn test_flood_of_saves_flushes_at_max_wait() {
        const QUEUED: usize = 1_000_000;
        let (tx, rx) = mpsc::channel();
        (0..QUEUED).for_each(|i| tx.send(i).unwrap());

        let started = Instant::now();
        let batch = next_batch(&rx, Duration::from_secs(10), Duration::from_millis(1)).unwrap();

        assert!(batch.len() < QUEUED, "stopped at max wait, not drained");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(tx);
    }

    #[test]
    fn test_keep_paths_repo_relative_sorted_deduped() {
        assert_eq!(
            kept(&["src/B.php", "src/A.php", "src/B.php"]),
            ["src/A.php", "src/B.php"]
        );
    }

    #[test]
    fn test_keep_paths_drops_paths_outside_root() {
        let root = root(Path::new("/nonexistent-ci-tui-watch"), false);
        let paths = vec![PathBuf::from("/elsewhere/a.php"), root.path.join("a.php")];
        assert_eq!(keep_paths(&root, paths, &config()), ["a.php"]);
    }

    #[rstest::rstest]
    #[case::git_dir(".git/index")]
    #[case::git_cache(".git/ci-tui/results.json")]
    #[case::ci_tui_logs(".ci-tui/logs/lint.log")]
    #[case::ci_tui_gitignore(".ci-tui/.gitignore")]
    fn test_keep_paths_drops_git_and_ci_tui_dirs(#[case] path: &str) {
        assert!(kept(&[path]).is_empty(), "{path} kept");
    }

    #[rstest::rstest]
    #[case::vim_probe("src/4913")]
    #[case::vim_swap("src/.A.php.swp")]
    #[case::vim_swap_x("src/.A.php.swx")]
    #[case::backup("src/A.php~")]
    #[case::emacs_lock("src/.#A.php")]
    #[case::emacs_autosave("src/#A.php#")]
    fn test_keep_paths_drops_editor_temp_files(#[case] path: &str) {
        assert_eq!(kept(&[path, "src/A.php"]), ["src/A.php"], "{path} kept");
    }

    #[test]
    fn test_keep_paths_keeps_dotfiles_like_git_dirs() {
        assert_eq!(
            kept(&[".gitignore", ".ci-tui.yaml"]),
            [".ci-tui.yaml", ".gitignore"]
        );
    }

    #[test]
    fn test_keep_paths_drops_ignore_patterns() {
        assert_eq!(kept(&["vendor/lib/A.php", "src/A.php"]), ["src/A.php"]);
    }

    #[test]
    fn test_keep_paths_drops_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let paths = vec![dir.path().join("src"), dir.path().join("src/A.php")];
        let root = root(dir.path(), false);
        assert_eq!(keep_paths(&root, paths, &config()), ["src/A.php"]);
    }

    /// Git env vars set by hooks (e.g. pre-commit) that redirect git to the
    /// outer repo instead of the test's tempdir repo
    const OUTER_GIT_ENV: [&str; 4] = ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE", "GIT_PREFIX"];

    /// Running inside a git hook: tempdir repos would see the outer one
    pub(crate) fn in_git_hook() -> bool {
        let set = OUTER_GIT_ENV.iter().any(|v| std::env::var_os(v).is_some());
        if set {
            eprintln!("skipped: outer git env set (running inside a git hook)");
        }
        set
    }

    /// Tempdir git repo with `.gitignore` `gitignore`
    fn repo(gitignore: &str) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .expect("git must be installed");
        assert!(status.success(), "git init failed");
        std::fs::write(repo.path().join(".gitignore"), gitignore).unwrap();
        repo
    }

    #[test]
    fn test_gitignored_reads_gitignore_not_tracked_files() {
        if in_git_hook() {
            return;
        }
        let repo = repo("build/\n*.log\n");
        std::fs::write(repo.path().join("tracked.log"), "").unwrap();
        let status = Command::new("git")
            .args(["add", "-f", "tracked.log"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(status.success());
        let files = ["build/out.php", "a.log", "tracked.log", "src/A.php"].map(String::from);
        let root = root(repo.path(), true);

        let ignored = gitignored(&root, &files);

        let expected = HashSet::from(["build/out.php".to_string(), "a.log".to_string()]);
        assert_eq!(ignored, Some(expected));
        let paths = files.iter().map(|f| repo.path().join(f)).collect();
        assert_eq!(
            keep_paths(&root, paths, &config()),
            ["src/A.php", "tracked.log"]
        );
    }

    /// Outside a repo nothing is gitignored, `.gitignore` or not
    #[test]
    fn test_gitignored_outside_repo_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "*.php\n").unwrap();
        let root = root(dir.path(), false);

        assert_eq!(
            gitignored(&root, &["a.php".to_string()]),
            Some(HashSet::new())
        );
        let paths = vec![dir.path().join("a.php")];
        assert_eq!(keep_paths(&root, paths, &config()), ["a.php"]);
    }

    /// `git check-ignore` failing in a repo (here: the repo is gone) drops
    /// the batch instead of keeping gitignored files
    #[test]
    fn test_keep_paths_drops_batch_when_git_fails_in_repo() {
        if in_git_hook() {
            return;
        }
        let dir = tempfile::tempdir().unwrap(); // not a repo: git exits 128
        let root = root(dir.path(), true);

        assert_eq!(gitignored(&root, &["a.php".to_string()]), None);
        let paths = vec![dir.path().join("a.php")];
        assert!(keep_paths(&root, paths, &config()).is_empty());
    }

    /// Run `git args` in `dir`, panicking on failure (throwaway identity)
    fn git(dir: &Path, args: &[&str]) {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
        let status = Command::new("git")
            .args(identity)
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git must be installed");
        assert!(status.success(), "git {args:?} failed");
    }

    /// [`repo`] committing `files` (written, parent dirs created; force-added
    /// so gitignored ones are tracked)
    fn committed_repo(gitignore: &str, files: &[&str]) -> tempfile::TempDir {
        let repo = repo(gitignore);
        for file in files {
            let path = repo.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "tracked").unwrap();
        }
        git(repo.path(), &["add", "-A", "-f"]);
        git(repo.path(), &["commit", "-q", "-m", "base"]);
        repo
    }

    /// `keep_paths` of `saved` (root-relative) in git repo `repo`
    fn kept_in(repo: &Path, saved: &[&str]) -> Vec<String> {
        let root = root(repo, true);
        let paths = saved.iter().map(|f| repo.join(f)).collect();
        keep_paths(&root, paths, &config())
    }

    /// #270: a dir moved out of the tree is reported as its path only; its
    /// tracked files are the removals
    #[test]
    fn test_keep_paths_keeps_tracked_files_of_dir_moved_out() {
        if in_git_hook() {
            return;
        }
        let repo = committed_repo("", &["src/pkg/P.php", "src/pkg/Q.php", "src/A.php"]);
        let away = tempfile::tempdir().unwrap();
        std::fs::rename(repo.path().join("src/pkg"), away.path().join("pkg")).unwrap();

        let kept = kept_in(repo.path(), &["src/pkg"]);

        assert!(kept.contains(&"src/pkg/P.php".to_string()), "{kept:?}");
        assert!(kept.contains(&"src/pkg/Q.php".to_string()), "{kept:?}");
        assert!(!kept.contains(&"src/A.php".to_string()), "{kept:?}");
    }

    /// #270: `git rm` of a tracked file `.gitignore` matches: check-ignore
    /// calls it ignored (no longer tracked), it is a removal all the same
    #[test]
    fn test_keep_paths_keeps_git_rm_of_ignored_tracked_file() {
        if in_git_hook() {
            return;
        }
        let repo = committed_repo("*.log\n", &["tracked.log"]);
        git(repo.path(), &["rm", "-q", "tracked.log"]);

        assert_eq!(kept_in(repo.path(), &["tracked.log"]), ["tracked.log"]);
    }

    /// #270: a tracked file replaced by a directory is a removal of the file,
    /// a deletion for the checks
    #[test]
    fn test_keep_paths_keeps_file_replaced_by_dir() {
        if in_git_hook() {
            return;
        }
        let repo = committed_repo("", &["src/B.php"]);
        std::fs::remove_file(repo.path().join("src/B.php")).unwrap();
        std::fs::create_dir(repo.path().join("src/B.php")).unwrap();

        let kept = kept_in(repo.path(), &["src/B.php"]);

        assert_eq!(kept, ["src/B.php"]);
        let saved = ChangedFiles::listed(kept, CLI_FILES_BASE_REF.to_string(), repo.path());
        assert_eq!(saved.deleted, ["src/B.php"]);
        assert!(saved.files.is_empty());
    }

    /// guard: an untracked gitignored file removed is still dropped
    #[test]
    fn test_keep_paths_drops_removed_untracked_ignored_file() {
        if in_git_hook() {
            return;
        }
        let repo = committed_repo("*.log\n", &["src/A.php"]);
        std::fs::write(repo.path().join("a.log"), "").unwrap();
        std::fs::remove_file(repo.path().join("a.log")).unwrap();

        assert!(kept_in(repo.path(), &["a.log"]).is_empty());
    }

    /// Repo-relative dirs [`walk`] finds under `root`
    fn walked(root: &Root) -> Vec<String> {
        let (dirs, _) = walk(root, &root.path);
        let mut dirs: Vec<String> = dirs
            .iter()
            .map(|d| {
                d.strip_prefix(&root.path)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        dirs.sort();
        dirs
    }

    /// Dirs `src/lib`, `target/debug` (gitignored), `.ci-tui/logs`, `sub`
    /// (nested repo) and `docs` (gitignored in `src/.gitignore`) in `dir`
    fn make_tree(dir: &Path) {
        for d in [
            "src/lib",
            "src/docs",
            "target/debug",
            ".ci-tui/logs",
            "sub/.git",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("src/.gitignore"), "docs/\n").unwrap();
    }

    #[test]
    fn test_walk_skips_gitignored_git_ci_tui_and_nested_repos() {
        if in_git_hook() {
            return;
        }
        let repo = repo("target/\n");
        make_tree(repo.path());

        assert_eq!(walked(&root(repo.path(), true)), ["", "src", "src/lib"]);
    }

    /// Repo whose root `.gitignore` ignores `svc/target/` and `*.log`, with
    /// [`make_tree`] in `svc/`; returns the repo and its `svc` dir
    fn svc_repo() -> (tempfile::TempDir, PathBuf) {
        let repo = repo("svc/target/\n*.log\n");
        let svc = repo.path().join("svc");
        make_tree(&svc);
        (repo, svc)
    }

    /// Watch root below the repo root (docker-mode config in a subdir):
    /// parent `.gitignore`s still apply, paths are relative to it
    #[test]
    fn test_walk_subdir_root_applies_parent_gitignore() {
        if in_git_hook() {
            return;
        }
        let (_repo, svc) = svc_repo();

        assert_eq!(walked(&root(&svc, true)), ["", "src", "src/lib"]);
    }

    #[test]
    fn test_keep_paths_subdir_root_relative_to_it() {
        if in_git_hook() {
            return;
        }
        let (repo, svc) = svc_repo();
        let root = root(&svc, true);
        let saved = [
            "target/T.php",
            "a.log",
            "src/A.php",
            ".ci-tui/x.php",
            "src/.A.php.swp",
        ];
        let mut paths: Vec<PathBuf> = saved.iter().map(|f| svc.join(f)).collect();
        paths.push(repo.path().join("other/O.php"));

        assert_eq!(keep_paths(&root, paths, &config()), ["src/A.php"]);
    }

    /// Outside a repo `.gitignore` does not apply
    #[test]
    fn test_walk_outside_repo_skips_only_ci_tui_and_nested_repos() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
        make_tree(dir.path());

        let expected = ["", "src", "src/docs", "src/lib", "target", "target/debug"];
        assert_eq!(walked(&root(dir.path(), false)), expected);
    }

    fn ids(checks: &[CheckToRun]) -> Vec<&str> {
        checks.iter().map(CheckToRun::id).collect()
    }

    /// Edge case: test discovery maps `src/{path}.php` to
    /// `tests/{path}Test.php`
    fn discovery_config() -> CiConfig {
        serde_yaml::from_str(
            r#"
version: 2
runner: local
local: { shell: sh }
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  source: { pattern: '^src/.*\.php$' }
checks:
  fast:
    checks:
      unit:
        name: Unit
        command: "unit {files}"
        triggers:
          test_discovery:
            source_pattern: source
            strategies:
              - type: path_mapping
                rules:
                  - source: src/{path}.php
                    tests:
                      - tests/{path}Test.php
"#,
        )
        .unwrap()
    }

    /// A saved test the check discovered is one of its inputs when the exec
    /// root is a symlinked project path (the watch root is its real path):
    /// dropping it would leave a new test unchecked
    #[test]
    fn test_watch_batch_keeps_discovered_test_saved_under_symlinked_exec_root() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().canonicalize().unwrap().join("sub");
        std::fs::create_dir_all(sub.join("tests")).unwrap();
        std::fs::write(sub.join("tests/aTest.php"), "test").unwrap();
        std::fs::create_dir_all(sub.join("src")).unwrap();
        std::fs::write(sub.join("src/a.php"), "a").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&sub, &link).unwrap();
        let saved = ["src/a.php", "tests/aTest.php"].map(String::from);

        let root = watch_root(&link);
        let batch = watch_batch(&discovery_config(), saved.to_vec(), &root.path);

        assert_eq!(root.path, sub);
        assert_eq!(batch.checks[0].saved, saved);
    }

    #[test]
    fn test_affected_checks_only_those_the_saves_select() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/A.php"), "a").unwrap();
        let files = vec!["src/A.php".to_string()];

        let checks = affected_checks(&config(), files, dir.path());

        assert_eq!(ids(&checks), ["lint"], "yaml not triggered");
        assert_eq!(checks[0].files.paths(), ["src/A.php"]);
    }

    #[test]
    fn test_affected_checks_skip_on_demand_check_the_save_matches() {
        // #267: `on_demand: true` waits for `t` even when a save matches it
        let dir = tempfile::tempdir().unwrap();
        let mut config = config();
        config.checks["fast"].checks["lint"].on_demand = true;
        let files = vec!["src/A.php".to_string()];

        assert!(affected_checks(&config, files, dir.path()).is_empty());
    }

    #[test]
    fn test_affected_checks_none_without_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(affected_checks(&config(), Vec::new(), dir.path()).is_empty());
    }

    #[test]
    fn test_start_fails_on_missing_root_with_env_exit_code() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let missing = Path::new("/nonexistent-ci-tui-watch");

        let err = start(Arc::new(config()), missing.to_path_buf(), tx)
            .err()
            .expect("watching a missing dir fails");

        assert!(format!("{err:#}").contains("--watch"), "{err:#}");
        assert_eq!(crate::exit::code_for(&err), crate::exit::ENV_ERROR);
    }

    /// Next batch from `rx` (within 10 s)
    fn recv_batch(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WatchBatch>) -> WatchBatch {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(batch) = rx.try_recv() {
                return batch;
            }
            assert!(Instant::now() < deadline, "no batch sent");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Files of the batch's only check
    fn batch_files(batch: &WatchBatch) -> Vec<String> {
        let checks: Vec<CheckToRun> = batch.checks.iter().map(|c| c.check.clone()).collect();
        assert_eq!(ids(&checks), ["lint"]);
        batch.checks[0].check.files.paths().to_vec()
    }

    #[test]
    fn test_start_sends_affected_checks_for_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = dir.path().to_path_buf();
        let _watch = start(Arc::new(config()), root.clone(), tx).unwrap();

        std::fs::write(dir.path().join("A.php"), "<?php").unwrap();

        let batch = recv_batch(&mut rx);
        assert_eq!(batch_files(&batch), ["A.php"]);
        assert_eq!(batch.checks[0].saved, ["A.php"]);
    }

    /// A dir created after start is watched, its subdirs too; files written
    /// before its watch existed (`mkdir -p` + write) count as saved
    #[test]
    fn test_start_watches_new_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = dir.path().to_path_buf();
        let _watch = start(Arc::new(config()), root.clone(), tx).unwrap();

        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/A.php"), "<?php").unwrap();
        assert_eq!(batch_files(&recv_batch(&mut rx)), ["a/b/A.php"]);

        std::fs::write(root.join("a/b/B.php"), "<?php").unwrap();
        assert_eq!(batch_files(&recv_batch(&mut rx)), ["a/b/B.php"]);
    }

    /// Saves in a gitignored dir (not watched) send nothing
    #[test]
    fn test_start_ignores_saves_in_gitignored_dir() {
        if in_git_hook() {
            return;
        }
        let repo = repo("target/\n");
        std::fs::create_dir_all(repo.path().join("target")).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = repo.path().to_path_buf();
        let _watch = start(Arc::new(config()), root.clone(), tx).unwrap();

        std::fs::write(root.join("target/A.php"), "<?php").unwrap();
        std::thread::sleep(DEBOUNCE * 3);
        std::fs::write(root.join("B.php"), "<?php").unwrap();

        assert_eq!(batch_files(&recv_batch(&mut rx)), ["B.php"]);
    }

    /// Exec root below the repo root (docker-mode config in a subdir): saves
    /// outside it send nothing, saves under it are relative to it
    #[test]
    fn test_start_in_subdir_sends_paths_relative_to_it() {
        if in_git_hook() {
            return;
        }
        let (repo, svc) = svc_repo();
        std::fs::create_dir_all(repo.path().join("other")).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _watch = start(Arc::new(config()), svc.clone(), tx).unwrap();

        std::fs::write(repo.path().join("other/A.php"), "<?php").unwrap();
        std::fs::write(repo.path().join("A.php"), "<?php").unwrap();
        std::fs::write(svc.join("target/T.php"), "<?php").unwrap();
        std::fs::write(svc.join("src/B.php"), "<?php").unwrap();

        assert_eq!(batch_files(&recv_batch(&mut rx)), ["src/B.php"]);
    }
}
