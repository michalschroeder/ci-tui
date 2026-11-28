//! Extracted helper functions for determine_checks().
//!
//! These functions handle specific responsibilities:
//! - Matching files to check triggers
//! - Handling test discovery
//! - Building CheckToRun instances via new_check_to_run

use crate::config::{CheckDefinition, CheckTriggers, CiConfig, TestDiscoveryConfig};
use crate::git::{ChangedFiles, Matches};
use crate::test_discovery;
use regex::Regex;
use std::collections::HashSet;
use std::path::Path;

use super::{resolve_command, CheckFiles, CheckToRun};

/// Single constructor for CheckToRun: resolves command + fix command from files.
pub(super) fn new_check_to_run(
    check_id: &str,
    check: &CheckDefinition,
    group_name: &str,
    files: CheckFiles,
) -> CheckToRun {
    let file_list: Vec<&str> = files.paths().iter().map(|s| s.as_str()).collect();
    let resolved_command = resolve_command(check, &file_list, false);
    let resolved_fix_command = check
        .fix_command
        .as_ref()
        .map(|_| resolve_command(check, &file_list, true));

    CheckToRun {
        id: check_id.to_string(),
        group: group_name.to_string(),
        definition: check.clone(),
        files,
        resolved_command,
        resolved_fix_command,
        cache_key: None,
        trigger_inputs: Vec::new(),
        selected_from: Default::default(),
    }
}

/// Build a CheckToRun from an evaluated [`Selection`]; `None` drops the
/// check (empty `triggers` block). The caller reads `selection.warnings()` first.
pub(crate) fn process_check(
    selection: Selection,
    group_name: &str,
    check_id: &str,
    check: &CheckDefinition,
) -> Option<CheckToRun> {
    let trigger_inputs = selection.trigger_inputs();
    let files = selection.into_check_files()?;
    Some(CheckToRun {
        trigger_inputs,
        ..new_check_to_run(check_id, check, group_name, files)
    })
}

/// Changed files and deletions matching file pattern `pattern_key` (none
/// for an unknown key)
pub(crate) fn match_file_pattern<'a>(
    config: &CiConfig,
    changed_files: &'a ChangedFiles,
    pattern_key: &str,
) -> Matches<'a> {
    config
        .get_compiled_file_pattern(pattern_key)
        .map(|re| changed_files.matching(re))
        .unwrap_or_default()
}

/// Outcome of evaluating a test_discovery trigger.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DiscoveryOutcome {
    /// source_pattern unknown, or no changed file or deletion matched it
    NoSources,
    /// Related test files were discovered
    TestsFound(Vec<String>),
    /// No tests found; command has no {files} placeholder — run the full suite
    NoTestsRunAll,
    /// No tests found; command uses {files} — nothing to run
    NoTestsSkip,
}

/// Evaluate a test_discovery trigger: matched source files (deleted ones
/// too: their tests may still exist), outcome, and discovery warnings (e.g.
/// a failed `grep_search`). Discovered tests `filter` rejects are dropped
/// before the outcome is decided.
pub(super) fn run_test_discovery<'a>(
    config: &CiConfig,
    changed_files: &'a ChangedFiles,
    project_root: &Path,
    discovery: &'a TestDiscoveryConfig,
    check: &CheckDefinition,
    filter: Option<&Regex>,
) -> DiscoveryEval<'a> {
    let Matches {
        present: sources,
        deleted,
    } = match_file_pattern(config, changed_files, &discovery.source_pattern);
    let (outcome, warnings, filtered_out) = if sources.is_empty() && deleted.is_empty() {
        (DiscoveryOutcome::NoSources, Vec::new(), Vec::new())
    } else {
        let all = [&sources[..], &deleted[..]].concat();
        let test_discovery::DiscoveredTests { tests, warnings } =
            test_discovery::find_related_tests(&discovery.strategies, &all, project_root);
        let (related_tests, filtered_out): (Vec<String>, Vec<String>) =
            tests.into_iter().partition(|test| keeps(filter, test));
        let outcome = if !related_tests.is_empty() {
            DiscoveryOutcome::TestsFound(related_tests)
        } else if needs_files(check) {
            DiscoveryOutcome::NoTestsSkip
        } else {
            DiscoveryOutcome::NoTestsRunAll
        };
        (outcome, warnings, filtered_out)
    };
    DiscoveryEval {
        config: discovery,
        sources,
        deleted,
        outcome,
        warnings,
        filtered_out,
    }
}

/// True when `path` passes `triggers.files_filter` (always without one)
pub(crate) fn keeps(filter: Option<&Regex>, path: &str) -> bool {
    filter.is_none_or(|re| re.is_match(path))
}

/// True when `check`'s command takes `{files}`: with none it has nothing to run
fn needs_files(check: &CheckDefinition) -> bool {
    check.command.contains("{files}")
}

/// Files state of a check whose trigger fired but left no files for
/// `{files}`: no `{files}` → full command; else skip. Not for `on_demand`
/// checks, which wait for a manual trigger whatever matched.
fn no_files_fallback(check: &CheckDefinition) -> CheckFiles {
    if needs_files(check) {
        CheckFiles::SkippedNoMatch
    } else {
        CheckFiles::RunAll
    }
}

/// How a check is selected. Single evaluation shared by `determine_checks`
/// and `--list`, so both always agree.
#[derive(Debug)]
pub(crate) enum Selection<'a> {
    /// No `triggers`: runs unconditionally, unless `on_demand`
    AlwaysRun { on_demand: bool },
    /// Result of evaluating the check's triggers (boxed: far larger than
    /// the other variant)
    Triggered(Box<TriggerEval<'a>>),
}

impl<'a> Selection<'a> {
    pub(crate) fn evaluate(
        config: &CiConfig,
        changed_files: &'a ChangedFiles,
        project_root: &Path,
        check: &'a CheckDefinition,
    ) -> Self {
        match &check.triggers {
            None => Self::AlwaysRun {
                on_demand: check.on_demand,
            },
            Some(triggers) => Self::Triggered(Box::new(TriggerEval::evaluate(
                config,
                changed_files,
                project_root,
                triggers,
                check,
            ))),
        }
    }

    /// The check is `on_demand: true`: once selected, it waits for a manual
    /// trigger ([`CheckFiles::OnDemand`]) whatever its triggers matched
    pub(crate) fn on_demand(&self) -> bool {
        match self {
            Self::AlwaysRun { on_demand } => *on_demand,
            Self::Triggered(eval) => eval.on_demand(),
        }
    }

    /// Non-fatal test discovery warnings (e.g. a failed `grep_search`).
    pub(crate) fn warnings(&self) -> &[String] {
        match self {
            Self::Triggered(eval) => eval.discovery.as_ref().map_or(&[], |d| &d.warnings),
            Self::AlwaysRun { .. } => &[],
        }
    }

    /// Changed paths behind the triggers that are not in `{files}`:
    /// discovery sources, `file_pattern` matches `files_filter` dropped,
    /// then the deleted matches of either (deduplicated, in that order).
    /// Matches kept for `{files}` are not repeated, but a discovery source
    /// that is also kept is.
    pub(crate) fn trigger_inputs(&self) -> Vec<String> {
        let Self::Triggered(eval) = self else {
            return Vec::new();
        };
        let (fp, discovery) = (eval.file_pattern.iter(), eval.discovery.iter());
        let paths = (discovery.clone().flat_map(|d| &d.sources))
            .chain(fp.clone().flat_map(|fp| &fp.dropped))
            .chain(discovery.flat_map(|d| &d.deleted))
            .chain(fp.flat_map(|fp| &fp.deleted));
        let mut seen = HashSet::new();
        paths
            .filter(|path| seen.insert(**path))
            .map(|path| path.to_string())
            .collect()
    }

    /// Files state for the check; `None` drops it (empty `triggers` block).
    pub(crate) fn into_check_files(self) -> Option<CheckFiles> {
        match self {
            Self::AlwaysRun { on_demand: true } => Some(CheckFiles::OnDemand),
            Self::AlwaysRun { on_demand: false } => Some(CheckFiles::Files(vec![])),
            Self::Triggered(eval) => eval.into_check_files(),
        }
    }
}

/// Per-trigger evaluation of a triggered check, each trigger paired with its config.
#[derive(Debug)]
pub(crate) struct TriggerEval<'a> {
    /// `file_pattern` evaluation, if configured
    pub file_pattern: Option<FilePatternEval<'a>>,
    /// `test_discovery` evaluation, if configured
    pub discovery: Option<DiscoveryEval<'a>>,
    /// `files_filter` regex, if configured: `{files}` keeps only matching paths
    pub files_filter: Option<&'a Regex>,
    /// The evaluated check (its no-files fallback)
    check: &'a CheckDefinition,
}

/// Evaluation of a `file_pattern` trigger.
#[derive(Debug)]
pub(crate) struct FilePatternEval<'a> {
    /// The `file_patterns` key
    pub key: &'a str,
    /// Changed files matching the pattern that `files_filter` keeps: the
    /// ones that go into `{files}`
    pub kept: Vec<&'a str>,
    /// Changed files matching the pattern that `files_filter` dropped
    pub dropped: Vec<&'a str>,
    /// Deleted paths matching the pattern: they fire the trigger like
    /// `dropped`, never reach `{files}`
    pub deleted: Vec<&'a str>,
}

impl<'a> FilePatternEval<'a> {
    /// Match changed files against file pattern `key`, split by `filter`.
    /// Shared by check selection and `--fix`.
    pub(crate) fn evaluate(
        config: &CiConfig,
        changed_files: &'a ChangedFiles,
        key: &'a str,
        filter: Option<&Regex>,
    ) -> Self {
        let Matches { present, deleted } = match_file_pattern(config, changed_files, key);
        let (kept, dropped) = present.into_iter().partition(|f| keeps(filter, f));
        Self {
            key,
            kept,
            dropped,
            deleted,
        }
    }

    /// True when no changed file or deletion matched the pattern
    pub(crate) fn is_empty(&self) -> bool {
        self.kept.is_empty() && self.dropped.is_empty() && self.deleted.is_empty()
    }
}

/// Evaluation of a `test_discovery` trigger.
#[derive(Debug)]
pub(crate) struct DiscoveryEval<'a> {
    /// The trigger's config
    pub config: &'a TestDiscoveryConfig,
    /// Changed files matching `source_pattern`
    pub sources: Vec<&'a str>,
    /// Deleted paths matching `source_pattern`: tests are discovered for
    /// them as for `sources`
    pub deleted: Vec<&'a str>,
    pub outcome: DiscoveryOutcome,
    /// Non-fatal warnings (e.g. a failed `grep_search`)
    pub warnings: Vec<String>,
    /// Discovered tests `files_filter` dropped (not in `outcome`)
    pub filtered_out: Vec<String>,
}

impl<'a> TriggerEval<'a> {
    fn evaluate(
        config: &CiConfig,
        changed_files: &'a ChangedFiles,
        project_root: &Path,
        triggers: &'a CheckTriggers,
        check: &'a CheckDefinition,
    ) -> Self {
        let files_filter = triggers.files_filter.as_ref();
        Self {
            file_pattern: triggers
                .file_pattern
                .as_deref()
                .map(|key| FilePatternEval::evaluate(config, changed_files, key, files_filter)),
            discovery: triggers.test_discovery.as_ref().map(|discovery| {
                run_test_discovery(
                    config,
                    changed_files,
                    project_root,
                    discovery,
                    check,
                    files_filter,
                )
            }),
            files_filter,
            check,
        }
    }

    /// Fallback files state when the `file_pattern` matched only files
    /// `files_filter` dropped or deleted paths, and `test_discovery` (if
    /// any) had no changed source: the trigger fired but left nothing for
    /// `{files}` (see [`no_files_fallback`]). `None` otherwise and for an
    /// `on_demand` check. Discovery without tests applies the same fallback.
    pub(crate) fn filter_fallback(&self) -> Option<CheckFiles> {
        let emptied = self
            .file_pattern
            .as_ref()
            .is_some_and(|fp| fp.kept.is_empty() && !fp.is_empty());
        let no_sources = self
            .discovery
            .as_ref()
            .is_none_or(|d| d.outcome == DiscoveryOutcome::NoSources);
        (emptied && no_sources && !self.on_demand()).then(|| no_files_fallback(self.check))
    }

    /// The check is `on_demand: true` (see [`Selection::on_demand`])
    pub(crate) fn on_demand(&self) -> bool {
        self.check.on_demand
    }

    /// True when the `file_pattern` trigger kept at least one file.
    pub(crate) fn file_pattern_matched(&self) -> bool {
        self.file_pattern
            .as_ref()
            .is_some_and(|fp| !fp.kept.is_empty())
    }

    /// Paths `files_filter` dropped from `{files}`, deduplicated:
    /// `file_pattern` matches, then discovered tests.
    pub(crate) fn filtered_out(&self) -> Vec<&str> {
        let matches = self
            .file_pattern
            .iter()
            .flat_map(|fp| fp.dropped.iter().copied());
        let tests = self
            .discovery
            .iter()
            .flat_map(|d| d.filtered_out.iter().map(String::as_str));
        let mut seen = HashSet::new();
        matches.chain(tests).filter(|f| seen.insert(*f)).collect()
    }

    /// Files state implied by the evaluation; `None` for an empty `triggers`
    /// block (no `file_pattern`, no `test_discovery`), on-demand for an
    /// `on_demand` check whatever matched.
    fn into_check_files(self) -> Option<CheckFiles> {
        if self.file_pattern.is_none() && self.discovery.is_none() {
            return None;
        }
        if self.on_demand() {
            return Some(CheckFiles::OnDemand);
        }
        if let Some(files) = self.filter_fallback() {
            return Some(files);
        }
        let mut matched_files: Vec<String> = self
            .file_pattern
            .into_iter()
            .flat_map(|fp| fp.kept)
            .map(String::from)
            .collect();

        match (
            self.discovery.map(|discovery| discovery.outcome),
            matched_files.is_empty(),
        ) {
            (Some(DiscoveryOutcome::TestsFound(tests)), _) => matched_files.extend(tests),
            (Some(DiscoveryOutcome::NoTestsRunAll), true) => return Some(CheckFiles::RunAll),
            _ => {}
        }

        // Deduplicate while preserving insertion order — output feeds {files} expansion + UI
        let mut seen = HashSet::new();
        matched_files.retain(|f| seen.insert(f.clone()));

        Some(if matched_files.is_empty() {
            CheckFiles::SkippedNoMatch
        } else {
            CheckFiles::Files(matched_files)
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports, dead_code)]

    use super::*;
    use crate::checks::Decision;
    use crate::config::{
        CheckDefinition, CheckTriggers, CiConfig, DockerConfig, FilePattern, GitConfig,
        PathMappingRule, TestDiscoveryConfig, TestDiscoveryStrategy,
    };
    use crate::git::ChangedFiles;
    use indexmap::IndexMap;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn base_config() -> CiConfig {
        let mut patterns = HashMap::new();
        patterns.insert(
            "rust".to_string(),
            FilePattern {
                pattern: r"\.rs$".to_string(),
                color: None,
            },
        );
        patterns.insert(
            "rust_src".to_string(),
            FilePattern {
                pattern: r"^src/.*\.rs$".to_string(),
                color: None,
            },
        );
        CiConfig::new(
            2,
            DockerConfig::compose_for_test(".", "app"),
            GitConfig {
                base_branch: "main".to_string(),
                fallback_branch: "HEAD~1".to_string(),
            },
            patterns,
            IndexMap::new(),
            Vec::new(),
        )
    }

    fn mk_check(
        cmd: &str,
        fix: Option<&str>,
        triggers: Option<CheckTriggers>,
        on_demand: bool,
    ) -> CheckDefinition {
        CheckDefinition {
            name: "N".to_string(),
            command: cmd.to_string(),
            service: None,
            fix_command: fix.map(String::from),
            triggers,
            on_demand,
            allow_failure: false,
            env: HashMap::new(),
            timeout: None,
            error_pattern: None,
        }
    }

    /// Evaluate `def` and build it, as `select_checks` does
    fn process(
        cfg: &CiConfig,
        cf: &ChangedFiles,
        root: &Path,
        group: &str,
        id: &str,
        def: &CheckDefinition,
    ) -> Option<CheckToRun> {
        let selection = Selection::evaluate(cfg, cf, root, def);
        process_check(selection, group, id, def)
    }

    fn changed(files: &[&str]) -> ChangedFiles {
        ChangedFiles {
            files: files.iter().map(|s| s.to_string()).collect(),
            base_ref: "main".to_string(),
            ..Default::default()
        }
    }

    /// `rust_src` changes map to `tests/{path}_test.rs`
    fn discovery_cfg() -> TestDiscoveryConfig {
        TestDiscoveryConfig {
            source_pattern: "rust_src".to_string(),
            strategies: vec![TestDiscoveryStrategy::PathMapping {
                rules: vec![PathMappingRule {
                    source: "src/{path}.rs".to_string(),
                    tests: vec!["tests/{path}_test.rs".to_string()],
                }],
            }],
        }
    }

    mod match_file_pattern_tests {
        use super::*;

        #[test]
        fn returns_matching_files() {
            let cfg = base_config();
            let cf = changed(&["src/main.rs", "README.md", "lib/foo.rs"]);
            let out = match_file_pattern(&cfg, &cf, "rust");
            assert_eq!(out.present, vec!["src/main.rs", "lib/foo.rs"]);
        }

        #[test]
        fn returns_empty_when_pattern_key_missing() {
            let cfg = base_config();
            let cf = changed(&["src/main.rs"]);
            let out = match_file_pattern(&cfg, &cf, "nonexistent-key");
            assert_eq!(out, Matches::default());
        }

        #[test]
        fn returns_empty_when_no_files_match() {
            let cfg = base_config();
            let cf = changed(&["README.md", "doc.txt"]);
            let out = match_file_pattern(&cfg, &cf, "rust");
            assert_eq!(out, Matches::default());
        }

        #[test]
        fn empty_changed_files_returns_empty() {
            let cfg = base_config();
            let cf = changed(&[]);
            let out = match_file_pattern(&cfg, &cf, "rust");
            assert_eq!(out, Matches::default());
        }
    }

    mod run_test_discovery_tests {
        use super::*;

        #[test]
        fn no_source_files_match_returns_no_sources() {
            let cfg = base_config();
            let cf = changed(&["README.md"]);
            let check = mk_check("cmd {files}", None, None, false);
            let out = run_test_discovery(
                &cfg,
                &cf,
                &PathBuf::from("/tmp"),
                &discovery_cfg(),
                &check,
                None,
            )
            .outcome;
            assert_eq!(out, DiscoveryOutcome::NoSources);
        }

        #[test]
        fn unknown_source_pattern_returns_no_sources() {
            let cfg = base_config();
            let cf = changed(&["src/foo.rs"]);
            let check = mk_check("cmd {files}", None, None, false);
            let disc = TestDiscoveryConfig {
                source_pattern: "nonexistent".to_string(),
                strategies: vec![],
            };
            let out =
                run_test_discovery(&cfg, &cf, &PathBuf::from("/tmp"), &disc, &check, None).outcome;
            assert_eq!(out, DiscoveryOutcome::NoSources);
        }

        #[test]
        fn no_tests_and_no_files_placeholder_returns_run_all() {
            let tmp = tempfile::TempDir::new().unwrap();
            let cfg = base_config();
            let cf = changed(&["src/foo.rs"]);
            let check = mk_check("run-all-tests", None, None, false);
            let out =
                run_test_discovery(&cfg, &cf, tmp.path(), &discovery_cfg(), &check, None).outcome;
            assert_eq!(out, DiscoveryOutcome::NoTestsRunAll);
        }

        #[test]
        fn no_tests_with_files_placeholder_returns_skip() {
            let tmp = tempfile::TempDir::new().unwrap();
            let cfg = base_config();
            let cf = changed(&["src/foo.rs"]);
            let check = mk_check("test {files}", None, None, false);
            let out =
                run_test_discovery(&cfg, &cf, tmp.path(), &discovery_cfg(), &check, None).outcome;
            assert_eq!(out, DiscoveryOutcome::NoTestsSkip);
        }

        #[test]
        fn tests_found_returns_paths() {
            let tmp = tempfile::TempDir::new().unwrap();
            let test_path = tmp.path().join("tests/foo_test.rs");
            std::fs::create_dir_all(test_path.parent().unwrap()).unwrap();
            std::fs::write(&test_path, "").unwrap();

            let cfg = base_config();
            let cf = changed(&["src/foo.rs"]);
            let check = mk_check("cmd {files}", None, None, false);
            let out =
                run_test_discovery(&cfg, &cf, tmp.path(), &discovery_cfg(), &check, None).outcome;
            assert_eq!(
                out,
                DiscoveryOutcome::TestsFound(vec!["tests/foo_test.rs".to_string()])
            );
        }
    }

    mod new_check_to_run_tests {
        use super::*;

        #[test]
        fn resolves_command_and_fix_from_files() {
            let def = mk_check("cargo test {files}", Some("cargo fmt {files}"), None, false);
            let out = new_check_to_run(
                "id",
                &def,
                "g",
                CheckFiles::Files(vec!["a.rs".into(), "b.rs".into()]),
            );
            assert_eq!(out.id, "id");
            assert_eq!(out.group, "g");
            assert_eq!(
                out.files,
                CheckFiles::Files(vec!["a.rs".to_string(), "b.rs".to_string()])
            );
            assert_eq!(out.resolved_command, "cargo test a.rs b.rs");
            assert_eq!(
                out.resolved_fix_command.as_deref(),
                Some("cargo fmt a.rs b.rs")
            );
            assert!(!out.is_on_demand());
            assert!(!out.is_skipped_no_files());
        }

        #[test]
        fn empty_files_strips_placeholder() {
            let def = mk_check("cargo check {files}", None, None, false);
            let out = new_check_to_run("id", &def, "g", CheckFiles::Files(vec![]));
            assert!(out.files.paths().is_empty());
            assert_eq!(out.resolved_command, "cargo check");
            assert!(out.resolved_fix_command.is_none());
        }

        #[test]
        fn flags_derived_from_variant() {
            let with_files = mk_check("cmd {files}", None, None, false);
            let without_files = mk_check("cmd", None, None, false);
            // (variant, on_demand, skipped_no_files for a `{files}` command)
            for (files, on_demand, skipped) in [
                (CheckFiles::Files(vec![]), false, false),
                (CheckFiles::RunAll, false, false),
                (CheckFiles::SkippedNoMatch, true, true),
                (CheckFiles::OnDemand, true, false),
            ] {
                let out = new_check_to_run("id", &with_files, "g", files.clone());
                assert_eq!(out.is_on_demand(), on_demand);
                assert_eq!(out.is_skipped_no_files(), skipped);

                // Without {files} the check is never skipped, only on-demand
                let out = new_check_to_run("id", &without_files, "g", files);
                assert_eq!(out.is_on_demand(), on_demand);
                assert!(!out.is_skipped_no_files());
            }
        }

        #[test]
        fn non_file_variants_resolve_with_empty_files() {
            let def = mk_check("cmd {files}", None, None, false);
            for files in [
                CheckFiles::SkippedNoMatch,
                CheckFiles::OnDemand,
                CheckFiles::RunAll,
            ] {
                let out = new_check_to_run("id", &def, "g", files);
                assert_eq!(out.resolved_command, "cmd");
            }
        }

        // Regression: paren-prefixed paths used to be dropped by a starts_with('(') guard
        #[test]
        fn paren_prefixed_path_is_kept() {
            let def = mk_check("run {files}", None, None, false);
            let out = new_check_to_run("id", &def, "g", CheckFiles::Files(vec!["(x).rs".into()]));
            assert_eq!(out.resolved_command, "run '(x).rs'");
        }
    }

    mod process_check_tests {
        use super::*;

        #[test]
        fn always_run_path_used_when_no_triggers() {
            let cfg = base_config();
            let def = mk_check("cargo bench", None, None, false);
            let cf = changed(&[]);
            let out = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def);
            let run = out.expect("always-run should produce CheckToRun");
            assert!(run.files.paths().is_empty());
            assert_eq!(run.resolved_command, "cargo bench");
        }

        #[test]
        fn always_run_resolves_fix_command_without_files() {
            let cfg = base_config();
            let def = mk_check(
                "cargo clippy",
                Some("cargo clippy --fix {files}"),
                None,
                false,
            );
            let run =
                process(&cfg, &changed(&[]), &PathBuf::from("/tmp"), "g", "id", &def).unwrap();
            assert_eq!(
                run.resolved_fix_command.as_deref(),
                Some("cargo clippy --fix")
            );
            assert!(!run.is_on_demand());
        }
    }

    mod process_check_triggered_tests {
        use super::*;

        fn triggers_file_pattern(key: &str) -> CheckTriggers {
            CheckTriggers {
                file_pattern: Some(key.to_string()),
                ..Default::default()
            }
        }

        /// An empty `triggers` block excludes the check, `on_demand` too
        #[rstest::rstest]
        #[case::auto(false)]
        #[case::on_demand(true)]
        fn returns_none_when_no_triggers_match(#[case] on_demand: bool) {
            let cfg = base_config();
            let def = mk_check("cmd", None, Some(CheckTriggers::default()), on_demand);
            let cf = changed(&["src/main.rs"]);
            let out = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def);
            assert!(out.is_none());
        }

        #[test]
        fn file_pattern_match_builds_check() {
            let cfg = base_config();
            let def = mk_check(
                "cargo check {files}",
                None,
                Some(triggers_file_pattern("rust")),
                false,
            );
            let cf = changed(&["src/main.rs", "README.md"]);
            let out = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def);
            let run = out.expect("file_pattern match should produce CheckToRun");
            assert_eq!(
                run.files,
                CheckFiles::Files(vec!["src/main.rs".to_string()])
            );
            assert_eq!(run.resolved_command, "cargo check src/main.rs");
            assert!(!run.is_on_demand());
        }

        #[test]
        fn file_pattern_no_match_builds_skipped() {
            let cfg = base_config();
            let def = mk_check(
                "cargo check {files}",
                None,
                Some(triggers_file_pattern("rust")),
                false,
            );
            let cf = changed(&["README.md"]);
            let out = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def);
            let run = out.expect("should produce skipped CheckToRun");
            assert!(run.is_on_demand());
            assert!(run.is_skipped_no_files());
            assert_eq!(run.files, CheckFiles::SkippedNoMatch);
        }

        #[test]
        fn file_pattern_no_match_without_placeholder_is_on_demand_not_skipped() {
            let cfg = base_config();
            let def = mk_check(
                "cargo test",
                None,
                Some(triggers_file_pattern("rust")),
                false,
            );
            let cf = changed(&["README.md"]);
            let run = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def).unwrap();
            assert_eq!(run.files, CheckFiles::SkippedNoMatch);
            assert!(run.is_on_demand());
            assert!(!run.is_skipped_no_files());
        }

        #[test]
        fn duplicates_are_deduplicated_preserving_order() {
            let cfg = base_config();
            let def = mk_check(
                "cmd {files}",
                None,
                Some(triggers_file_pattern("rust")),
                false,
            );
            let cf = changed(&["src/a.rs", "src/b.rs", "src/a.rs"]);
            let out = process(&cfg, &cf, &PathBuf::from("/tmp"), "g", "id", &def).unwrap();
            assert_eq!(
                out.files,
                CheckFiles::Files(vec!["src/a.rs".to_string(), "src/b.rs".to_string()])
            );
        }

        fn discovery() -> CheckTriggers {
            CheckTriggers {
                test_discovery: Some(discovery_cfg()),
                ..Default::default()
            }
        }

        fn filtered_file_pattern() -> CheckTriggers {
            CheckTriggers {
                files_filter: Some(Regex::new(r"_test\.rs$").unwrap()),
                ..triggers_file_pattern("rust")
            }
        }

        /// `on_demand: true` waits for `t` whatever its triggers matched
        /// (#267), even nothing; `t` runs the full command (`{files}` empty).
        /// `tests/foo_test.rs` exists, `src/bar.rs` has no test.
        #[rstest::rstest]
        #[case::no_triggers(None, &["src/foo.rs"])]
        #[case::file_pattern_matched(Some(triggers_file_pattern("rust")), &["src/foo.rs"])]
        #[case::file_pattern_unmatched(Some(triggers_file_pattern("rust")), &["README.md"])]
        #[case::files_filter_drops_every_match(Some(filtered_file_pattern()), &["src/foo.rs"])]
        #[case::discovery_tests_found(Some(discovery()), &["src/foo.rs"])]
        #[case::discovery_no_tests(Some(discovery()), &["src/bar.rs"])]
        #[case::discovery_no_sources(Some(discovery()), &["README.md"])]
        fn on_demand_check_is_manual_whatever_its_triggers_matched(
            #[case] triggers: Option<CheckTriggers>,
            #[case] files: &[&str],
        ) {
            let tmp = tempfile::TempDir::new().unwrap();
            std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
            std::fs::write(tmp.path().join("tests/foo_test.rs"), "").unwrap();
            let def = mk_check("slow {files}", None, triggers, /*on_demand=*/ true);

            let run = process(&base_config(), &changed(files), tmp.path(), "g", "id", &def)
                .expect("on-demand check is selected");

            assert_eq!(run.files, CheckFiles::OnDemand);
            assert_eq!(run.decision(), crate::checks::Decision::OnDemand);
            assert_eq!(run.resolved_command, "slow");
        }

        /// `changed(files)` plus deleted paths `deleted`
        fn with_deleted(files: &[&str], deleted: &[&str]) -> ChangedFiles {
            ChangedFiles {
                deleted: deleted.iter().map(|s| s.to_string()).collect(),
                ..changed(files)
            }
        }

        /// D1: a trigger only deletions fired takes the no-files fallback
        /// (like a match `files_filter` dropped): full command without
        /// `{files}`, else skipped
        #[rstest::rstest]
        #[case::run_all("cargo test", CheckFiles::RunAll, Decision::Run)]
        #[case::needs_files("cargo check {files}", CheckFiles::SkippedNoMatch, Decision::Skipped)]
        fn deletion_only_match_takes_the_no_files_fallback(
            #[case] command: &str,
            #[case] files: CheckFiles,
            #[case] decision: Decision,
        ) {
            let def = mk_check(command, None, Some(triggers_file_pattern("rust")), false);
            let cf = with_deleted(&["README.md"], &["src/gone.rs"]);
            let run = process(&base_config(), &cf, Path::new("/tmp"), "g", "id", &def).unwrap();
            assert_eq!(run.files, files);
            assert_eq!(run.decision(), decision);
        }

        #[test]
        fn deletions_fire_the_trigger_but_never_reach_files() {
            let def = mk_check(
                "cmd {files}",
                None,
                Some(triggers_file_pattern("rust")),
                false,
            );
            let cf = with_deleted(&["src/a.rs"], &["src/gone.rs"]);
            let eval = FilePatternEval::evaluate(&base_config(), &cf, "rust", None);
            assert_eq!(
                (eval.kept.clone(), eval.deleted.clone()),
                (vec!["src/a.rs"], vec!["src/gone.rs"])
            );

            let run = process(&base_config(), &cf, Path::new("/tmp"), "g", "id", &def).unwrap();
            assert_eq!(run.files, CheckFiles::Files(vec!["src/a.rs".to_string()]));
            assert_eq!(run.resolved_command, "cmd src/a.rs");
        }

        /// A deleted source discovers tests as an existing one does; none
        /// found: the no-tests fallback
        #[rstest::rstest]
        #[case::tests_found("src/foo.rs", "t {files}", CheckFiles::Files(vec!["tests/foo_test.rs".into()]))]
        #[case::no_tests_run_all("src/bar.rs", "t", CheckFiles::RunAll)]
        #[case::no_tests_skip("src/bar.rs", "t {files}", CheckFiles::SkippedNoMatch)]
        fn deleted_source_takes_part_in_discovery(
            #[case] deleted: &str,
            #[case] command: &str,
            #[case] files: CheckFiles,
        ) {
            let tmp = tempfile::TempDir::new().unwrap();
            std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
            std::fs::write(tmp.path().join("tests/foo_test.rs"), "").unwrap();
            let def = mk_check(command, None, Some(discovery()), false);
            let cf = with_deleted(&[], &[deleted]);
            let run = process(&base_config(), &cf, tmp.path(), "g", "id", &def).unwrap();
            assert_eq!(run.files, files);
        }
    }
}
