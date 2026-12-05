//! Result cache: skip checks whose inputs are unchanged since their last
//! passing run (shown as "cached ✓"; `--no-cache` turns reads off).
//!
//! Key per check ([`stamp_keys`], run by `select_checks`): key scheme
//! version ([`KEY_VERSION`]) + check id +
//! resolved command + content of its `{files}` (plus the changed source
//! files behind its test discovery, so editing only the source re-runs its
//! tests, the `file_pattern` matches `files_filter` dropped, so editing
//! only a fixture re-runs its tests, and the deleted paths either trigger
//! matches, so deleting a file re-runs its checks) + hash of the config
//! text as written and its local overrides (minus the UI-only `notify`),
//! plus the plain-image mount with its `${VAR}`s expanded.
//! Every file is read under the execution root, where all paths resolve:
//! git lists changed files relative to it, `--files` are rewritten relative
//! to it, test discovery finds tests there. A deletion git listed
//! ([`ChangedFiles::deleted`]) keys as a deletion marker while it stays
//! absent. Checks without concrete
//! files (always-run, run-all, on-demand, skipped; so a check only
//! deletions triggered) or with another missing / unreadable file (e.g. a
//! container-only path given to `--files`) get no key and are never cached.
//! A pass is stored only if its key still matches when it finishes (files
//! edited, deleted or restored during the run are not cached).
//!
//! Only these inputs count: edits elsewhere (`Cargo.toml`, unchanged files
//! the changed ones use, a new base ref, the docker image, other env) do not
//! invalidate a pass. `--no-cache`, or `r` in the TUI, runs it anyway.
//!
//! Store ([`ResultCache`]): `<git dir>/ci-tui/results.json` maps check id to
//! the key of its latest pass. A pass overwrites the entry, a failure (not a
//! check that did not run) removes it, so the store holds at most one entry
//! per check (config validation keeps ids unique). Each change re-reads the
//! file under a lock and applies only itself, so concurrent runs in one
//! worktree keep each other's changes. Cache problems (not a git repo,
//! unreadable / corrupt file, write error) never fail a run: they only turn
//! caching off.
//!
//! Hashing uses std's `DefaultHasher` (SipHash with fixed keys, stable across
//! runs): no extra dependency. A toolchain changing the algorithm only costs
//! one cache miss per check; 64 bits make a false hit negligible.

use crate::checks::CheckToRun;
use crate::config::{CiConfig, DockerMode};
use crate::git::{is_absent, ChangedFiles};
use crate::runner::{CheckResult, CheckStatus};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Cache directory inside the git dir
const CACHE_DIR: &str = "ci-tui";
/// Cache file inside [`CACHE_DIR`]
const CACHE_FILE: &str = "results.json";
/// Lock file inside [`CACHE_DIR`], held while a change is applied
const LOCK_FILE: &str = "results.lock";
/// Version of how keys are computed and of what a pass means, mixed into
/// every key. Bump when how commands are built or run changes: a pass an
/// older build recorded may not hold for this one, so its entries must stop
/// matching (1: env keys like `A.B` reach commands, #318; 2: `host: true`
/// pre-commands get their env, ignored under `runner: local`, #314; 3:
/// plain-image mount / work_dir / image passed verbatim, #313; before,
/// unversioned)
const KEY_VERSION: u32 = 3;

/// Result cache key of a check ([`CheckToRun::cache_key`]), with what it
/// takes to recompute it when the run finishes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    /// Hash of all inputs; stored for a pass
    value: u64,
    /// Input files, resolved ([`input_paths`])
    inputs: Vec<PathBuf>,
    /// Config file hash the value covers
    config_hash: u64,
}

impl CacheKey {
    /// True when `check`'s inputs still hash to this key (not edited,
    /// deleted or re-created since it was stamped, e.g. while the check
    /// ran). A key exists only when every input was readable or a listed
    /// deletion, so any absent input now hashes as deleted: it mismatches a
    /// file deleted since, and a re-created deletion's content mismatches.
    fn still_matches(&self, check: &CheckToRun) -> bool {
        let hash = |path: &Path| input_hash(path, true);
        key_value(check, &self.inputs, self.config_hash, hash) == Some(self.value)
    }
}

/// What an input file contributes to a key
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InputHash {
    /// Content hash
    Content(u64),
    /// A deletion git listed, still absent: keys on the deletion itself
    Deleted,
}

/// Stable hash of `bytes`
pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Set every check's [`CheckToRun::cache_key`] from the current contents of
/// its files under `exec_root` (each file read once; see the module doc),
/// the deletions `changed_files` lists keyed as deleted. Reads files:
/// blocking.
pub(crate) fn stamp_keys(
    checks: &mut [CheckToRun],
    config: &CiConfig,
    changed_files: &ChangedFiles,
    exec_root: &Path,
) {
    let deleted: HashSet<PathBuf> = changed_files
        .deleted
        .iter()
        .map(|path| exec_root.join(path))
        .collect();
    let mut hashes: HashMap<PathBuf, Option<InputHash>> = HashMap::new();
    let mut hashed = |path: &Path| {
        *hashes
            .entry(path.to_path_buf())
            .or_insert_with(|| input_hash(path, deleted.contains(path)))
    };
    for check in checks {
        let inputs = input_paths(check, exec_root);
        let config_hash = config_hash(config);
        check.cache_key =
            key_value(check, &inputs, config_hash, &mut hashed).map(|value| CacheKey {
                value,
                inputs,
                config_hash,
            });
    }
}

/// Hash of the config text ([`CiConfig::source_hash`]) and, in plain-image
/// mode, the mount `docker run` gets
/// ([`crate::config::ImageConfig::expanded_mount`]): a
/// pass with another `${VAR}` value mounted other files, so it must not
/// match. (A non-UTF-8 value never gets this far: preflight exits 3.)
fn config_hash(config: &CiConfig) -> u64 {
    let mount = match config.docker().map(|docker| &docker.mode) {
        Some(DockerMode::Image(image)) => image.expanded_mount(),
        _ => None,
    };
    let mut hasher = DefaultHasher::new();
    (config.source_hash, mount).hash(&mut hasher);
    hasher.finish()
}

/// Input files `check`'s key covers, under `exec_root`: its files (changed
/// ones and discovered tests), then its other trigger inputs
/// ([`CheckToRun::trigger_inputs`]: discovery sources, matches
/// `files_filter` dropped, deletions). Also what `--watch` snapshots at a
/// run start ([`crate::ui::app::App::queue_watch`]).
pub(crate) fn input_paths(check: &CheckToRun, exec_root: &Path) -> Vec<PathBuf> {
    let files = check.files.paths().iter().chain(&check.trigger_inputs);
    files.map(|path| exec_root.join(path)).collect()
}

/// The files of the list `check` was selected from (for `--watch`, a batch
/// of saves; deletions too) that are its inputs: a file it never reads must
/// not keep a covered save from being dropped. Compared resolved under
/// `exec_root` ([`input_paths`]). All of them when none is: a check without
/// triggers has no inputs.
pub(crate) fn saved_inputs(check: &CheckToRun, exec_root: &Path) -> Vec<String> {
    let selected_from = check.selected_from.as_ref();
    let inputs: HashSet<PathBuf> = input_paths(check, exec_root).into_iter().collect();
    let is_input = |file: &&String| inputs.contains(&exec_root.join(file));
    let saved = || selected_from.files.iter().chain(&selected_from.deleted);
    let kept: Vec<String> = saved().filter(is_input).cloned().collect();
    match kept.is_empty() {
        true => saved().cloned().collect(),
        false => kept,
    }
}

/// Content hash of `path`; `None` when missing or unreadable (directory,
/// permissions)
pub(crate) fn file_hash(path: &Path) -> Option<u64> {
    std::fs::read(path).ok().map(|bytes| hash_bytes(&bytes))
}

/// Key contribution of input `path`: its content, else
/// [`InputHash::Deleted`] for a `deletion` (git listed it) still absent
/// ([`crate::git::is_absent`]). `None` otherwise: a missing input git did
/// not list as deleted (e.g. a container-only path given to `--files`) or
/// an unreadable one must not key on a constant.
fn input_hash(path: &Path, deletion: bool) -> Option<InputHash> {
    match file_hash(path) {
        Some(hash) => Some(InputHash::Content(hash)),
        None if deletion && is_absent(path) => Some(InputHash::Deleted),
        None => None,
    }
}

/// Key value of `check` with `hash` per input file; `None` without
/// concrete files or with an unhashable input
fn key_value(
    check: &CheckToRun,
    inputs: &[PathBuf],
    config_hash: u64,
    mut hash: impl FnMut(&Path) -> Option<InputHash>,
) -> Option<u64> {
    if check.files.paths().is_empty() {
        return None;
    }
    let mut hasher = DefaultHasher::new();
    (
        KEY_VERSION,
        check.id(),
        &check.resolved_command,
        config_hash,
    )
        .hash(&mut hasher);
    for path in inputs {
        (path, hash(path)?).hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// Key of the latest passing run per check id, persisted in the git dir.
#[derive(Debug, Default)]
pub struct ResultCache {
    /// Cache file; `None` = off (not a git repo, or a write failed)
    path: Option<PathBuf>,
    /// Checks get keys (see [`Self::keys_checks`]); `false` = disabled
    keys: bool,
    /// Serve unchanged checks from the cache (`false` with `--no-cache`)
    read: bool,
    /// Check id -> key of its latest pass
    entries: HashMap<String, u64>,
}

impl ResultCache {
    /// A cache that keys, serves and records nothing (fix mode, tests)
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Cache in the git dir of the repo containing `cwd` (a linked worktree
    /// has its own); disabled outside a repo. `read = false` still records.
    pub fn open(cwd: &Path, read: bool) -> Self {
        match crate::git::git_dir(cwd) {
            Ok(dir) => Self::at(dir.join(CACHE_DIR).join(CACHE_FILE), read),
            Err(_) => Self::disabled(),
        }
    }

    /// Cache stored at `path`. A missing, unreadable or corrupt file starts
    /// empty (overwritten on the next change).
    pub fn at(path: PathBuf, read: bool) -> Self {
        Self {
            entries: read_entries(&path),
            path: Some(path),
            keys: true,
            read,
        }
    }

    /// True unless disabled: `select_checks` keys checks (files read under
    /// the execution root); disabled, nothing is keyed or cached
    pub fn keys_checks(&self) -> bool {
        self.keys
    }

    /// True unless `--no-cache`: fresh checks are served from the cache
    pub(crate) fn reads(&self) -> bool {
        self.read
    }

    /// True when `check` passed last time with the same key: serve it as
    /// [`CheckResult::cached`] instead of running it
    pub fn is_fresh(&self, check: &CheckToRun) -> bool {
        self.read
            && check
                .cache_key
                .as_ref()
                .is_some_and(|key| self.entries.get(check.id()) == Some(&key.value))
    }

    /// Split `checks` into (fresh: serve as cached, the rest: run)
    pub fn split_fresh<C: Borrow<CheckToRun>>(
        &self,
        checks: impl IntoIterator<Item = C>,
    ) -> (Vec<C>, Vec<C>) {
        checks.into_iter().partition(|c| self.is_fresh(c.borrow()))
    }

    /// [`Self::record`] for the check in `checks` that produced `result`
    pub fn record_for(&mut self, checks: &[CheckToRun], result: &CheckResult) -> io::Result<()> {
        match checks.iter().find(|c| c.id() == result.check_id) {
            Some(check) => self.record(check, result),
            None => Ok(()),
        }
    }

    /// Record a finished run of `check`: a pass stores its key (replacing the
    /// previous one) if its files still hash to it, a failure drops the
    /// entry; cached / cancelled / not-run ([`CheckResult::not_run`]: a failed
    /// pre-command blocked it, its task panicked) results change nothing, so
    /// the pass of its inputs stands. Saves on change. A write error is
    /// returned once, then the cache is off for the rest of the run.
    pub fn record(&mut self, check: &CheckToRun, result: &CheckResult) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if result.cached || result.not_run {
            return Ok(());
        }
        let passed = result.status == CheckStatus::Passed;
        let pass = match &check.cache_key {
            Some(key) if passed && key.still_matches(check) => Some(key.value),
            _ if result.status.is_failure() => None,
            _ => return Ok(()),
        };
        let id = check.id();
        let updated = update(path, &mut self.entries, |entries| match pass {
            Some(value) => entries.insert(id.to_string(), value) != Some(value),
            None => entries.remove(id).is_some(),
        });
        if updated.is_err() {
            self.path = None;
        }
        updated
    }
}

/// Apply `change` (true when it changed something, then saved) to the
/// entries stored at `path`, re-read into `entries` under the lock: another
/// run's changes since this one loaded are kept, not overwritten
fn update(
    path: &Path,
    entries: &mut HashMap<String, u64>,
    change: impl FnOnce(&mut HashMap<String, u64>) -> bool,
) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Released on drop
    let lock = std::fs::File::create(dir.join(LOCK_FILE))?;
    lock.lock()?;
    *entries = read_entries(path);
    if !change(entries) {
        return Ok(());
    }
    write_atomic(path, &serde_json::to_vec(entries)?)
}

/// Entries stored at `path`; empty when missing, unreadable or corrupt
fn read_entries(path: &Path) -> HashMap<String, u64> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Write via a unique temp file + rename: readers (another ci-tui run in the
/// same worktree) never see a partial file
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::CheckFiles;
    use crate::config::CheckDefinition;
    use std::collections::HashMap;

    // Inline fixtures: library tests cannot import tests/common (see CLAUDE.md)
    fn check(id: &str, command: &str, files: CheckFiles) -> CheckToRun {
        CheckToRun {
            id: id.into(),
            group: "g".into(),
            definition: CheckDefinition {
                name: id.into(),
                command: command.into(),
                service: None,
                fix_command: None,
                triggers: None,
                on_demand: false,
                allow_failure: false,
                env: HashMap::new(),
                timeout: None,
                error_pattern: None,
            },
            files,
            resolved_command: command.into(),
            resolved_fix_command: None,
            cache_key: None,
            trigger_inputs: Vec::new(),
            selected_from: Default::default(),
        }
    }

    fn files(paths: &[&str]) -> CheckFiles {
        CheckFiles::Files(paths.iter().map(|p| p.to_string()).collect())
    }

    /// Tempdir root holding `a.rs`
    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        dir
    }

    /// Inputs of `c` plus `sources`, all under `root`
    fn inputs(c: &CheckToRun, sources: &[&str], root: &Path) -> Vec<PathBuf> {
        let paths = c.files.paths().iter().map(String::as_str);
        paths
            .chain(sources.iter().copied())
            .map(|p| root.join(p))
            .collect()
    }

    /// Key value of `c` with `sources`, the `deleted` paths git listed and
    /// config hash `config`, files under `root`
    fn key(
        c: &CheckToRun,
        sources: &[&str],
        deleted: &[&str],
        config: u64,
        root: &Path,
    ) -> Option<u64> {
        let deleted: HashSet<PathBuf> = deleted.iter().map(|p| root.join(p)).collect();
        let hash = |path: &Path| input_hash(path, deleted.contains(path));
        key_value(c, &inputs(c, sources, root), config, hash)
    }

    fn keyed(id: &str, command: &str, root: &Path) -> CheckToRun {
        let mut c = check(id, command, files(&["a.rs"]));
        c.cache_key = key(&c, &[], &[], 1, root).map(|value| CacheKey {
            value,
            inputs: inputs(&c, &[], root),
            config_hash: 1,
        });
        c
    }

    fn cache_at(path: PathBuf) -> ResultCache {
        ResultCache::at(path, true)
    }

    fn result(id: &str, status: CheckStatus) -> CheckResult {
        CheckResult {
            status,
            ..CheckResult::pending(id)
        }
    }

    #[test]
    fn key_is_stable_for_identical_inputs() {
        let dir = root();
        let c = check("lint", "lint a.rs", files(&["a.rs"]));
        assert!(key(&c, &[], &[], 1, dir.path()).is_some());
        assert_eq!(
            key(&c, &[], &[], 1, dir.path()),
            key(&c, &[], &[], 1, dir.path())
        );
    }

    #[test]
    fn key_changes_with_each_component() {
        let dir = root();
        let base = check("lint", "lint a.rs", files(&["a.rs"]));
        let k = |c: &CheckToRun, sources: &[&str], config: u64| {
            key(c, sources, &[], config, dir.path())
        };
        let original = k(&base, &[], 1);

        let other_id = check("other", "lint a.rs", files(&["a.rs"]));
        assert_ne!(k(&other_id, &[], 1), original, "check id");
        let other_cmd = check("lint", "lint --strict a.rs", files(&["a.rs"]));
        assert_ne!(k(&other_cmd, &[], 1), original, "resolved command");
        assert_ne!(k(&base, &[], 2), original, "config hash");

        std::fs::write(dir.path().join("src.rs"), "fn s() {}").unwrap();
        let with_source = k(&base, &["src.rs"], 1);
        assert_ne!(with_source, original, "discovery source added");
        std::fs::write(dir.path().join("src.rs"), "fn s() { changed() }").unwrap();
        assert_ne!(k(&base, &["src.rs"], 1), with_source, "source content");

        std::fs::write(dir.path().join("a.rs"), "fn a() { changed() }").unwrap();
        assert_ne!(k(&base, &[], 1), original, "matched file content");
    }

    #[rstest::rstest]
    #[case::always_run(CheckFiles::Files(vec![]))]
    #[case::run_all(CheckFiles::RunAll)]
    #[case::on_demand(CheckFiles::OnDemand)]
    #[case::skipped(CheckFiles::SkippedNoMatch)]
    fn no_key_without_concrete_files(#[case] files: CheckFiles) {
        let dir = root();
        assert_eq!(key(&check("c", "c", files), &[], &[], 1, dir.path()), None);
    }

    // Edge case: a directory (e.g. a submodule path) cannot be read as a
    // file; a missing one (e.g. a container-only path given to `--files`) must
    // not key on a constant
    #[rstest::rstest]
    #[case::directory("sub")]
    #[case::missing("app/src/a.rs")]
    fn no_key_with_an_unreadable_file(#[case] path: &str) {
        let dir = root();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let c = check("lint", "lint", files(&["a.rs", path]));
        assert_eq!(key(&c, &[], &[], 1, dir.path()), None);
    }

    /// A deletion git listed keys on the deletion: distinct from the file's
    /// content and from its absence among the inputs
    #[test]
    fn listed_deletion_keys_as_deleted() {
        let dir = root();
        let c = check("lint", "lint", files(&["a.rs"]));
        let deleted = key(&c, &["b.rs"], &["b.rs"], 1, dir.path());
        assert!(deleted.is_some(), "a listed deletion is hashable");
        assert_ne!(
            deleted,
            key(&c, &[], &[], 1, dir.path()),
            "without the deletion"
        );

        std::fs::write(dir.path().join("b.rs"), "").unwrap();
        let restored = key(&c, &["b.rs"], &["b.rs"], 1, dir.path());
        assert!(restored.is_some());
        assert_ne!(restored, deleted, "re-created: its content counts");
    }

    /// guard: a missing input git did not list as deleted (a container-only
    /// `--files` path) gives no key, even next to listed deletions
    #[test]
    fn missing_input_not_listed_as_deleted_gives_no_key() {
        let dir = root();
        let c = check("lint", "lint", files(&["a.rs", "app/src/a.rs"]));
        assert_eq!(key(&c, &["b.rs"], &["b.rs"], 1, dir.path()), None);
    }

    /// The key covers the deleted discovery sources; a pass is stored while
    /// they stay deleted
    #[test]
    fn stamp_keys_covers_deletions() {
        let (config, mut changed, dir) = discovery_setup();
        changed.deleted = vec!["src/gone.rs".into()];
        let checks = crate::checks::select_checks(&config, &changed, dir.path(), true).checks;
        let key = checks[0].cache_key.clone().expect("keyed");
        let gone = dir.path().join("src/gone.rs");
        assert!(key.inputs.contains(&gone), "{key:?}");
        assert!(key.still_matches(&checks[0]));

        std::fs::write(&gone, "back").unwrap();
        assert!(!key.still_matches(&checks[0]), "re-created during the run");
    }

    /// Config with a test-discovery check `unit` (`src/{path}.rs` ->
    /// `tests/{path}_test.rs`) and a `src/a.rs` change, files under a tempdir
    fn discovery_setup() -> (CiConfig, ChangedFiles, tempfile::TempDir) {
        // Edge case: a test-discovery check whose files are only the tests
        let config: CiConfig = serde_yaml::from_str(
            r#"
version: 2
runner: local
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  rust_src: { pattern: '^src/.*\.rs$' }
checks:
  g:
    checks:
      unit:
        name: Unit
        command: t {files}
        triggers:
          test_discovery:
            source_pattern: rust_src
            strategies:
              - type: path_mapping
                rules: [{ source: "src/{path}.rs", tests: ["tests/{path}_test.rs"] }]
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in [("src/a.rs", "a"), ("tests/a_test.rs", "t")] {
            std::fs::create_dir_all(dir.path().join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(path), content).unwrap();
        }
        let changed = ChangedFiles {
            files: vec!["src/a.rs".into()],
            base_ref: "main".into(),
            ..Default::default()
        };
        (config, changed, dir)
    }

    /// The key covers the discovered test and the changed source behind it
    #[rstest::rstest]
    #[case::discovery_source("src/a.rs")]
    #[case::discovered_test("tests/a_test.rs")]
    fn stamp_keys_covers_discovery_sources(#[case] edited: &str) {
        let (config, changed, dir) = discovery_setup();
        let stamped = || {
            let checks = crate::checks::select_checks(&config, &changed, dir.path(), true).checks;
            assert_eq!(checks[0].files, files(&["tests/a_test.rs"]));
            checks[0].cache_key.clone().expect("keyed").value
        };
        let before = stamped();
        std::fs::write(dir.path().join(edited), "changed").unwrap();
        assert_ne!(stamped(), before);
    }

    #[test]
    fn stamp_keys_covers_files_dropped_by_files_filter() {
        // Edge case: `files_filter` drops a changed fixture from `{files}`;
        // the key still covers it, so editing only the fixture re-runs
        let config: CiConfig = serde_yaml::from_str(
            r#"
version: 2
runner: local
git: { base_branch: main, fallback_branch: HEAD~1 }
file_patterns:
  tests: { pattern: '^tests/' }
checks:
  g:
    checks:
      unit:
        name: Unit
        command: t {files}
        triggers: { file_pattern: tests, files_filter: '_test\.rs$' }
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("tests/fixtures")).unwrap();
        let fixture = dir.path().join("tests/fixtures/case.rs");
        std::fs::write(dir.path().join("tests/a_test.rs"), "t").unwrap();
        std::fs::write(&fixture, "f").unwrap();
        let changed = ChangedFiles {
            files: vec!["tests/a_test.rs".into(), "tests/fixtures/case.rs".into()],
            base_ref: "main".into(),
            ..Default::default()
        };
        let stamped = || {
            let checks = crate::checks::select_checks(&config, &changed, dir.path(), true).checks;
            assert_eq!(checks[0].files, files(&["tests/a_test.rs"]));
            checks[0].cache_key.clone().expect("keyed")
        };
        let before = stamped();
        assert_eq!(
            before.inputs,
            vec![dir.path().join("tests/a_test.rs"), fixture.clone()]
        );
        std::fs::write(&fixture, "f changed").unwrap();
        assert_ne!(stamped().value, before.value, "dropped fixture is an input");
    }

    #[test]
    fn select_checks_unkeyed_stamps_nothing() {
        let (config, changed, dir) = discovery_setup();
        let checks = crate::checks::select_checks(&config, &changed, dir.path(), false).checks;
        assert_eq!(checks[0].cache_key, None);
    }

    #[test]
    fn recorded_pass_is_fresh_after_reload() {
        let dir = root();
        let path = dir.path().join("git/ci-tui/results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut cache = cache_at(path.clone());
        assert!(!cache.is_fresh(&lint));

        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        assert!(cache.is_fresh(&lint));
        assert!(cache_at(path.clone()).is_fresh(&lint));
        let no_cache = ResultCache::at(path, false);
        assert!(!no_cache.is_fresh(&lint), "--no-cache");
    }

    #[test]
    fn pass_keyed_without_key_version_is_not_served() {
        // A pass an older build recorded (e.g. one dropping env keys like
        // `A.B`, #318) must not count for the current one
        let dir = root();
        let path = dir.path().join("git/ci-tui/results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut unversioned = DefaultHasher::new();
        (lint.id(), &lint.resolved_command, 1u64).hash(&mut unversioned);
        for input in inputs(&lint, &[], dir.path()) {
            (&input, input_hash(&input, false).unwrap()).hash(&mut unversioned);
        }
        let stored = HashMap::from([("lint", unversioned.finish())]);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();

        assert!(!cache_at(path).is_fresh(&lint));
    }

    /// A pass keyed with version 1 (host pre-commands ran without env, its
    /// group's setup skipped while every check is cached) must not count
    #[test]
    fn pass_keyed_with_version_1_is_not_served() {
        let dir = root();
        let path = dir.path().join("git/ci-tui/results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut v1 = DefaultHasher::new();
        (1u32, lint.id(), &lint.resolved_command, 1u64).hash(&mut v1);
        for input in inputs(&lint, &[], dir.path()) {
            (&input, input_hash(&input, false).unwrap()).hash(&mut v1);
        }
        let stored = HashMap::from([("lint", v1.finish())]);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();

        assert!(!cache_at(path).is_fresh(&lint));
    }

    /// A not-run failure (a failed pre-command blocked the check, simple
    /// mode's panicked check task) leaves the pass of its inputs alone
    #[test]
    fn not_run_failure_keeps_the_pass() {
        let dir = root();
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut cache = cache_at(dir.path().join("results.json"));
        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();

        let panicked = CheckResult {
            not_run: true,
            ..result("lint", CheckStatus::Failed)
        };
        cache.record(&lint, &panicked).unwrap();

        assert!(cache.is_fresh(&lint));
        let reopened = cache_at(dir.path().join("results.json"));
        assert!(reopened.is_fresh(&lint), "not saved as dropped either");
    }

    #[test]
    fn pass_after_files_changed_since_stamping_is_not_stored() {
        let dir = root();
        let path = dir.path().join("results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        // Edited while the check ran: the pass may be for other content
        std::fs::write(dir.path().join("a.rs"), "fn a() { edited() }").unwrap();
        let mut cache = cache_at(path.clone());
        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        assert!(!path.exists());

        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        assert!(!cache.is_fresh(&lint), "undoing the edit serves nothing");
    }

    #[test]
    fn new_pass_overwrites_the_single_entry_per_check() {
        let dir = root();
        let path = dir.path().join("results.json");
        let mut cache = cache_at(path.clone());
        let old = keyed("lint", "lint a.rs", dir.path());
        let new = keyed("lint", "lint --strict a.rs", dir.path());
        cache
            .record(&old, &result("lint", CheckStatus::Passed))
            .unwrap();
        cache
            .record(&new, &result("lint", CheckStatus::Passed))
            .unwrap();

        let reloaded = cache_at(path);
        assert_eq!(reloaded.entries.len(), 1);
        assert!(reloaded.is_fresh(&new) && !reloaded.is_fresh(&old));
    }

    #[rstest::rstest]
    #[case::failed(CheckStatus::Failed)]
    #[case::timed_out(CheckStatus::TimedOut)]
    fn failure_drops_entry_and_is_never_stored(#[case] status: CheckStatus) {
        let dir = root();
        let path = dir.path().join("results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut cache = cache_at(path.clone());
        cache
            .record(&lint, &result("lint", status.clone()))
            .unwrap();
        assert!(!path.exists(), "failure alone writes nothing");

        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        cache.record(&lint, &result("lint", status)).unwrap();
        assert!(!cache.is_fresh(&lint));
        assert!(!cache_at(path).is_fresh(&lint));
    }

    #[test]
    fn unkeyed_cancelled_and_cached_results_are_not_stored() {
        let dir = root();
        let path = dir.path().join("results.json");
        let mut cache = cache_at(path.clone());
        let unkeyed = check("always", "always", files(&[]));
        let lint = keyed("lint", "lint a.rs", dir.path());
        cache
            .record(&unkeyed, &result("always", CheckStatus::Passed))
            .unwrap();
        cache
            .record(&lint, &result("lint", CheckStatus::Cancelled))
            .unwrap();
        cache.record(&lint, &CheckResult::cached("lint")).unwrap();
        assert!(!path.exists());
        assert!(!cache.is_fresh(&unkeyed));
    }

    #[test]
    fn split_fresh_separates_cached_from_runnable() {
        let dir = root();
        let mut cache = cache_at(dir.path().join("results.json"));
        let (lint, other) = (
            keyed("lint", "lint a.rs", dir.path()),
            keyed("other", "other a.rs", dir.path()),
        );
        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        let (fresh, run) = cache.split_fresh([&lint, &other]);
        assert_eq!(fresh[0].id(), "lint");
        assert_eq!(run[0].id(), "other");
    }

    #[test]
    fn concurrent_runs_keep_each_others_changes() {
        let dir = root();
        let path = dir.path().join("results.json");
        let lint = keyed("lint", "lint a.rs", dir.path());
        let other = keyed("other", "other a.rs", dir.path());
        let pass = |id| result(id, CheckStatus::Passed);
        cache_at(path.clone()).record(&lint, &pass("lint")).unwrap();
        // Both runs load {lint}; one drops it, then the other stores `other`
        let mut first = cache_at(path.clone());
        let mut second = cache_at(path.clone());
        second
            .record(&lint, &result("lint", CheckStatus::Failed))
            .unwrap();
        first.record(&other, &pass("other")).unwrap();

        let reloaded = cache_at(path);
        assert!(!reloaded.is_fresh(&lint), "the failure's removal survives");
        assert!(reloaded.is_fresh(&other));
    }

    #[test]
    fn corrupt_file_starts_empty() {
        let dir = root();
        let path = dir.path().join("results.json");
        std::fs::write(&path, "{not json").unwrap();
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut cache = cache_at(path.clone());
        assert!(!cache.is_fresh(&lint));
        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        assert!(cache_at(path).is_fresh(&lint));
    }

    #[test]
    fn write_error_is_reported_once_then_cache_is_off() {
        let dir = root();
        // A file where the cache dir should be
        std::fs::write(dir.path().join("ci-tui"), "").unwrap();
        let mut cache = cache_at(dir.path().join("ci-tui/results.json"));
        let lint = keyed("lint", "lint a.rs", dir.path());
        let other = keyed("other", "other a.rs", dir.path());
        assert!(cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .is_err());
        assert!(cache
            .record(&other, &result("other", CheckStatus::Passed))
            .is_ok());
    }

    #[test]
    fn disabled_cache_serves_and_stores_nothing() {
        let dir = root();
        let lint = keyed("lint", "lint a.rs", dir.path());
        let mut cache = ResultCache::disabled();
        assert!(!cache.keys_checks());
        cache
            .record(&lint, &result("lint", CheckStatus::Passed))
            .unwrap();
        assert!(!cache.is_fresh(&lint));
    }
}
