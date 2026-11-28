//! Finding related test files when source files change.
//!
//! This module implements test discovery strategies to automatically find which
//! test files should run when source files are modified. It supports path mapping
//! (e.g., `src/Foo.php` -> `tests/FooTest.php`) and regex content search.
//!
//! # Strategies
//!
//! - **Path Mapping**: Maps source paths to test paths using configurable rules
//! - **Grep Search**: Searches test directories for files containing references
//!   to the changed source files, in-process with the `regex` crate (no `grep`
//!   process): each placeholder value is inserted as an escaped literal group,
//!   all expanded patterns are checked in one walk per search dir, files are
//!   streamed in chunks and matched per line like `grep -r`, each dir bounded
//!   by [`SEARCH_TIMEOUT`]; failures become warnings. Patterns are validated
//!   at config load ([`validate_pattern`]).
//!
//! # Key Functions
//!
//! - [`find_related_tests`]: Main entry point for test discovery

use crate::config::{PathMappingRule, TestDiscoveryStrategy};
use ignore::WalkBuilder;
use regex::bytes::{RegexBuilder, RegexSet, RegexSetBuilder};
use regex::Regex;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Upper bound for searching one `grep_search` dir, so a huge tree or a stale
/// network mount can't stall check selection. Fixed, not configurable.
pub(crate) const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Expanded patterns per [`RegexSet`]: one set for typical changes, while a
/// large one (rebase) stays under the regex size limit.
const PATTERNS_PER_SET: usize = 64;

/// How a `grep_search` reads and matches; tests inject small or blocking
/// values ([`SearchOptions::DEFAULT`] in production).
#[derive(Clone, Copy)]
struct SearchOptions {
    /// Per search dir: discovery stops waiting for its walk after this
    timeout: Duration,
    /// Bytes per read; a line longer than this is still matched whole (the
    /// buffer grows to hold it)
    chunk_size: usize,
    /// Compiled size limit of each [`RegexSet`]
    size_limit: usize,
    /// Opens a regular file for reading
    open: fn(&Path) -> std::io::Result<Box<dyn Read>>,
}

impl SearchOptions {
    const DEFAULT: Self = Self {
        timeout: SEARCH_TIMEOUT,
        chunk_size: 64 * 1024,
        // The regex crate's default
        size_limit: 10 * (1 << 20),
        open: open_file,
    };
}

fn open_file(path: &Path) -> std::io::Result<Box<dyn Read>> {
    Ok(Box::new(std::fs::File::open(path)?))
}

/// Related tests found by [`find_related_tests`], plus non-fatal warnings
/// (e.g. a `grep_search` that failed or timed out).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveredTests {
    /// Test file paths, deduped and sorted
    pub tests: Vec<String>,
    /// Human-readable warnings: a dropped expanded pattern, a search dir
    /// with unreadable entries or one that timed out
    pub warnings: Vec<String>,
}

/// Find related test files for a list of source files using provided strategies
pub fn find_related_tests(
    strategies: &[TestDiscoveryStrategy],
    source_files: &[&str],
    project_root: &Path,
) -> DiscoveredTests {
    let mut all_tests: HashSet<String> = HashSet::new();
    let mut warnings = Vec::new();

    for strategy in strategies {
        let found = apply_strategy(strategy, source_files, project_root);
        all_tests.extend(found.tests);
        warnings.extend(found.warnings);
    }

    let mut tests: Vec<String> = all_tests.into_iter().collect();
    tests.sort();
    DiscoveredTests { tests, warnings }
}

/// Apply a single discovery strategy to source files
fn apply_strategy(
    strategy: &TestDiscoveryStrategy,
    source_files: &[&str],
    project_root: &Path,
) -> DiscoveredTests {
    match strategy {
        TestDiscoveryStrategy::PathMapping { rules } => DiscoveredTests {
            tests: source_files
                .iter()
                .flat_map(|f| apply_path_mapping(f, rules, project_root))
                .collect(),
            warnings: Vec::new(),
        },
        TestDiscoveryStrategy::GrepSearch {
            search_dirs,
            pattern,
        } => grep_search(
            source_files,
            search_dirs,
            pattern,
            project_root,
            &SearchOptions::DEFAULT,
        ),
    }
}

/// Apply path mapping rules to find test files
fn apply_path_mapping(
    source_file: &str,
    rules: &[PathMappingRule],
    project_root: &Path,
) -> Vec<String> {
    let mut found_tests = Vec::new();

    for rule in rules {
        let Some(path_capture) = extract_path_from_pattern(source_file, &rule.source) else {
            continue;
        };
        found_tests.extend(rule.tests.iter().filter_map(|test_pattern| {
            let test_path = test_pattern.replace("{path}", &path_capture);
            let full_path = project_root.join(&test_path);
            full_path.exists().then_some(test_path)
        }));
    }

    found_tests
}

/// Extract the {path} variable from a source file based on a pattern
/// e.g., "src/Platform/Service/Foo.php" with pattern "src/{path}.php" returns "Platform/Service/Foo"
fn extract_path_from_pattern(file: &str, pattern: &str) -> Option<String> {
    // Pattern like "src/{path}.php" - find prefix and suffix
    let parts: Vec<&str> = pattern.split("{path}").collect();
    if parts.len() != 2 {
        return None;
    }

    let prefix = parts[0];
    let suffix = parts[1];

    if file.starts_with(prefix) && file.ends_with(suffix) {
        let start = prefix.len();
        let end = file.len() - suffix.len();
        if start < end {
            return Some(file[start..end].to_string());
        }
    }

    None
}

/// Search test files for content matching a pattern with placeholders.
///
/// The distinct expanded patterns (one per source file) are compiled
/// together ([`Matcher::new`]). Each existing search dir is then walked
/// once, listing the files where any pattern matches some line. Missing dirs
/// are skipped silently.
fn grep_search(
    source_files: &[&str],
    search_dirs: &[String],
    pattern: &str,
    project_root: &Path,
    options: &SearchOptions,
) -> DiscoveredTests {
    let mut found = DiscoveredTests::default();
    let mut seen = HashSet::new();
    let expanded: Vec<(String, &str)> = source_files
        .iter()
        .map(|source| (expand_placeholders(pattern, source), *source))
        .filter(|(expanded, _)| seen.insert(expanded.clone()))
        .collect();
    let Some(matcher) = Matcher::new(pattern, &expanded, options.size_limit, &mut found.warnings)
    else {
        return found;
    };
    let matcher = Arc::new(matcher);

    for search_dir in search_dirs {
        let dir_path = project_root.join(search_dir);
        if !dir_path.exists() {
            continue;
        }
        let tree = search_tree(&matcher, dir_path, *options);
        let prefixed = tree.matches.iter().map(|rel| format!("{search_dir}/{rel}"));
        found.tests.extend(prefixed);
        found
            .warnings
            .extend(tree.warnings(search_dir, options.timeout));
    }
    found
}

/// Check a `grep_search` pattern at config load: it must compile with each
/// placeholder filled exactly as at run time (an escaped literal group, see
/// [`literal`]), so validity never depends on a file's values. Error: the
/// cause.
pub(crate) fn validate_pattern(pattern: &str) -> Result<(), String> {
    let sample = fill_placeholders(pattern, literal);
    RegexBuilder::new(&sample)
        .multi_line(true)
        .build()
        .map(drop)
        .map_err(|e| regex_cause(&e))
}

/// One-line cause of a regex error: a syntax error renders the pattern with
/// a caret over several lines, the last one names the problem.
fn regex_cause(error: &regex::Error) -> String {
    let message = error.to_string();
    let last = message.lines().map(str::trim).rfind(|l| !l.is_empty());
    let last = last.unwrap_or_default();
    last.strip_prefix("error: ").unwrap_or(last).to_string()
}

/// The expanded patterns of one `grep_search`, compiled into sets.
struct Matcher {
    sets: Vec<RegexSet>,
    /// Check a whole chunk before its lines: a line match is a chunk match
    /// too (multi-line), except for anchors that bind each line only when it
    /// is the haystack: `\A` / `\z`, and `^` / `$` with multi-line turned off
    /// inline (`(?-m)`). Off when the user's pattern text may hold one (a
    /// false hit only costs speed; values are escaped, they can't add one).
    prefilter: bool,
}

impl Matcher {
    /// Sets of the `expanded` patterns (with their source file). A set that
    /// fails to build (size limit) is rebuilt one pattern at a time; a
    /// pattern that fails alone is dropped with a warning. None when none is
    /// left.
    fn new(
        pattern: &str,
        expanded: &[(String, &str)],
        size_limit: usize,
        warnings: &mut Vec<String>,
    ) -> Option<Self> {
        let mut sets = Vec::new();
        for chunk in expanded.chunks(PATTERNS_PER_SET) {
            let patterns = chunk.iter().map(|(expanded, _)| expanded);
            match build_set(patterns, size_limit) {
                Ok(set) => sets.push(set),
                Err(_) => sets.extend(build_each(chunk, size_limit, warnings)),
            }
        }
        let prefilter = ![r"\A", r"\z", "-m"].iter().any(|s| pattern.contains(s));
        (!sets.is_empty()).then_some(Self { sets, prefilter })
    }

    fn is_match(&self, haystack: &[u8]) -> bool {
        self.sets.iter().any(|set| set.is_match(haystack))
    }

    /// Some line of `text` (whole lines, the last one maybe unterminated)
    /// matches, like grep: no text has no lines, each line is the haystack.
    fn matches_lines(&self, text: &[u8]) -> bool {
        if text.is_empty() || (self.prefilter && !self.is_match(text)) {
            return false;
        }
        let body = text.strip_suffix(b"\n").unwrap_or(text);
        body.split(|&b| b == b'\n').any(|line| self.is_match(line))
    }
}

/// A set per pattern of `chunk` (with its source file); one that fails
/// alone is dropped with a warning naming it
fn build_each(
    chunk: &[(String, &str)],
    size_limit: usize,
    warnings: &mut Vec<String>,
) -> Vec<RegexSet> {
    let mut sets = Vec::new();
    for (expanded, source) in chunk {
        match build_set([expanded], size_limit) {
            Ok(set) => sets.push(set),
            Err(e) => warnings.push(format!(
                "test discovery: pattern for `{source}` dropped: `{expanded}`: {}",
                regex_cause(&e)
            )),
        }
    }
    sets
}

fn build_set<I, S>(patterns: I, size_limit: usize) -> Result<RegexSet, regex::Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    RegexSetBuilder::new(patterns)
        .multi_line(true)
        .size_limit(size_limit)
        .build()
}

/// Some line read from `reader` matches: read in `chunk_size` pieces, the
/// complete lines matched as they arrive, a partial last line carried over
/// (so a line longer than a chunk is matched whole). Stops at the first match.
fn reader_matches(
    matcher: &Matcher,
    reader: &mut dyn Read,
    chunk_size: usize,
) -> std::io::Result<bool> {
    let mut chunk = vec![0; chunk_size];
    let mut pending = Vec::new();
    loop {
        let read = match reader.read(&mut chunk) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        if read == 0 {
            return Ok(matcher.matches_lines(&pending));
        }
        pending.extend_from_slice(&chunk[..read]);
        // Only the new bytes can hold the last newline
        let Some(newline) = chunk[..read].iter().rposition(|&b| b == b'\n') else {
            continue;
        };
        let end = pending.len() - read + newline + 1;
        if matcher.matches_lines(&pending[..end]) {
            return Ok(true);
        }
        pending.drain(..end);
    }
}

/// What one search dir's walk found.
#[derive(Default)]
struct TreeSearch {
    /// Matching files, paths relative to the search dir
    matches: Vec<String>,
    /// Unreadable entries (`path: cause`)
    errors: Vec<String>,
    timed_out: bool,
}

impl TreeSearch {
    /// One warning for unreadable entries, one for a timeout
    fn warnings(&self, search_dir: &str, timeout: Duration) -> Vec<String> {
        let warn =
            |cause: String| format!("test discovery: search in `{search_dir}` failed: {cause}");
        let mut warnings = Vec::new();
        if let Some(first) = self.errors.first() {
            let more = match self.errors.len() - 1 {
                0 => String::new(),
                n => format!(" (and {n} more)"),
            };
            warnings.push(warn(format!("{first}{more}")));
        }
        if self.timed_out {
            let after = crate::utils::time::format_from_duration(timeout);
            warnings.push(warn(format!("timed out after {after}")));
        }
        warnings
    }
}

/// A walk's finding, sent from its thread as it happens
enum Found {
    Match(String),
    Error(String),
}

/// Walk `root` ([`walk`]) on a worker thread, collecting its findings until
/// it ends or `options.timeout` passes: then the walk is told to stop and
/// abandoned (a read stuck on a stale mount can't be interrupted), keeping
/// what it found so far.
fn search_tree(matcher: &Arc<Matcher>, root: PathBuf, options: SearchOptions) -> TreeSearch {
    let deadline = Instant::now() + options.timeout;
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let (walk_matcher, walk_stop) = (Arc::clone(matcher), Arc::clone(&stop));
    std::thread::spawn(move || walk(&walk_matcher, &root, options, &walk_stop, &tx));

    let mut tree = TreeSearch::default();
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Found::Match(path)) => tree.matches.push(path),
            Ok(Found::Error(error)) => tree.errors.push(error),
            Err(RecvTimeoutError::Disconnected) => return tree,
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    stop.store(true, Ordering::Relaxed);
    tree.timed_out = true;
    tree
}

/// Walk `root` like `grep -r`: hidden files included, `.gitignore` not
/// honoured, symlinks below it not followed, only regular files read (a
/// FIFO would block). Sends each match / unreadable entry; stops once
/// `stop` is set.
fn walk(
    matcher: &Matcher,
    root: &Path,
    options: SearchOptions,
    stop: &AtomicBool,
    tx: &Sender<Found>,
) {
    let walker = WalkBuilder::new(root)
        .standard_filters(false)
        .follow_links(false)
        // Deterministic order: a test can tell which file is reached first
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    for entry in walker {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let found = match entry {
            Ok(entry) if entry.file_type().is_some_and(|t| t.is_file()) => {
                search_file(matcher, root, entry.path(), options)
            }
            Ok(_) => None,
            Err(e) => Some(Found::Error(e.to_string())),
        };
        if found.is_some_and(|found| tx.send(found).is_err()) {
            return;
        }
    }
}

/// Match one regular file; its path relative to `root`
fn search_file(
    matcher: &Matcher,
    root: &Path,
    path: &Path,
    options: SearchOptions,
) -> Option<Found> {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    let matched = (options.open)(path)
        .and_then(|mut reader| reader_matches(matcher, &mut *reader, options.chunk_size));
    match matched {
        Ok(true) => Some(Found::Match(rel.into_owned())),
        Ok(false) => None,
        Err(e) => Some(Found::Error(format!("{rel}: {e}"))),
    }
}

/// Replace each of the five placeholders in `pattern` by `value(name)`, in
/// one pass: a value is never expanded again. Other `{...}` stay as written.
fn fill_placeholders(pattern: &str, value: impl Fn(&str) -> String) -> String {
    static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| {
        Regex::new(r"\{(basename|filename|extension|dirname|path)\}").expect("valid regex")
    });
    placeholder
        .replace_all(pattern, |caps: &regex::Captures| value(&caps[1]))
        .into_owned()
}

/// `value` as a pattern atom matching it literally: escaped, and grouped so a
/// following quantifier repeats all of it and an empty value still compiles;
/// `x` off inside, so its spaces count even under `(?x)`.
fn literal(value: &str) -> String {
    format!("(?-x:{})", regex::escape(value))
}

/// Expand placeholders in pattern based on source file path, each value
/// inserted as a [`literal`]
///
/// Available placeholders:
/// - {basename}  - filename without extension (e.g., "UserService")
/// - {filename}  - filename with extension (e.g., "UserService.php")
/// - {extension} - file extension only (e.g., "php")
/// - {dirname}   - directory path (e.g., "src/Platform/Service")
/// - {path}      - full path without extension (e.g., "src/Platform/Service/UserService")
fn expand_placeholders(pattern: &str, source_file: &str) -> String {
    let path = Path::new(source_file);

    let basename = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let filename = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let dirname = path.parent().and_then(|p| p.to_str()).unwrap_or("");
    let full_path = path
        .with_extension("")
        .to_str()
        .map(|s| s.to_string())
        .unwrap_or_default();

    fill_placeholders(pattern, |name| {
        literal(match name {
            "basename" => basename,
            "filename" => filename,
            "extension" => extension,
            "dirname" => dirname,
            _ => &full_path,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    mod test_extract_path_from_pattern {
        use super::*;

        #[rstest]
        #[case(
            "src/Platform/Service/Foo.php",
            "src/{path}.php",
            Some("Platform/Service/Foo")
        )]
        #[case(
            "lib/src/Money/Currency.php",
            "lib/src/{path}.php",
            Some("Money/Currency")
        )]
        #[case("tests/something.php", "src/{path}.php", None)] // Wrong prefix
        #[case("src/Foo.ts", "src/{path}.php", None)] // Wrong suffix
        #[case("", "src/{path}.php", None)] // Empty file
        #[case("src/Foo.php", "", None)] // Empty pattern
        #[case("src/Foo.php", "no-placeholder", None)] // No {path} placeholder
        #[case("src/.php", "src/{path}.php", None)] // Empty path capture
        #[case("src/Foo/Foo.php", "src/{path}/{path}.php", None)]
        #[case("a/b/c.php", "{path}{path}", None)]
        fn test_extract_path(
            #[case] file: &str,
            #[case] pattern: &str,
            #[case] expected: Option<&str>,
        ) {
            let result = extract_path_from_pattern(file, pattern);
            assert_eq!(result, expected.map(String::from));
        }
    }

    mod test_expand_placeholders {
        use super::*;

        /// `value` (already escaped) as [`expand_placeholders`] inserts it
        fn lit(value: &str) -> String {
            format!("(?-x:{value})")
        }

        /// Values are regex-escaped and grouped; only the five names are
        /// placeholders, substituted in one pass (a value is never expanded
        /// again)
        #[rstest]
        #[case("{basename}", "src/Service/UserService.php", lit("UserService"))]
        #[case("{filename}", "src/Service/UserService.php", lit(r"UserService\.php"))]
        #[case("{extension}", "src/Service/UserService.php", lit("php"))]
        #[case("{dirname}", "src/Service/UserService.php", lit("src/Service"))]
        #[case(
            "{path}",
            "src/Service/UserService.php",
            lit("src/Service/UserService")
        )]
        #[case(
            "tests/{dirname}/{basename}Test",
            "src/Service/Foo.php",
            format!("tests/{}/{}Test", lit("src/Service"), lit("Foo"))
        )]
        #[case::no_extension("{basename}.{extension}", "Makefile", format!("{}.{}", lit("Makefile"), lit("")))]
        #[case::hidden_file("{basename}", ".gitignore", lit(r"\.gitignore"))]
        #[case::root_file("{dirname}/{basename}", "README.md", format!("{}/{}", lit(""), lit("README")))]
        #[case::bare_filename("{dirname}|{extension}", "Cargo.toml", format!("{}|{}", lit(""), lit("toml")))]
        #[case::empty_source("[{basename}]", "", format!("[{}]", lit("")))]
        #[case::brackets("{basename}", "pages/[id].tsx", lit(r"\[id\]"))]
        #[case::plus_dollar_parens("{path}", "app/(g)/+$id.ts", lit(r"app/\(g\)/\+\$id"))]
        #[case::value_looks_like_placeholder("{basename}", "src/{path}.php", lit(r"\{path\}"))]
        #[case::unknown_name_untouched("{name}{basename}", "src/Foo.php", format!("{{name}}{}", lit("Foo")))]
        fn expands_escaped_grouped_values(
            #[case] pattern: &str,
            #[case] source: &str,
            #[case] expected: String,
        ) {
            assert_eq!(expand_placeholders(pattern, source), expected);
        }
    }

    mod test_apply_path_mapping {
        use super::*;
        use tempfile::TempDir;

        #[test]
        fn test_finds_existing_test_file() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            // Create test file structure
            let test_path = temp_dir.path().join("tests/Unit/FooTest.php");
            std::fs::create_dir_all(test_path.parent().unwrap()).unwrap();
            std::fs::write(&test_path, "<?php").unwrap();

            let rules = vec![PathMappingRule {
                source: "src/{path}.php".to_string(),
                tests: vec!["tests/Unit/{path}Test.php".to_string()],
            }];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert_eq!(result, vec!["tests/Unit/FooTest.php"]);
        }

        #[test]
        fn test_returns_empty_when_test_not_exists() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            // Don't create any files

            let rules = vec![PathMappingRule {
                source: "src/{path}.php".to_string(),
                tests: vec!["tests/Unit/{path}Test.php".to_string()],
            }];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert!(result.is_empty());
        }

        #[test]
        fn test_empty_rules_returns_empty() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let rules = vec![];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert!(result.is_empty());
        }

        #[test]
        fn test_multiple_test_patterns() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            // Create multiple test files
            let test_path1 = temp_dir.path().join("tests/Unit/FooTest.php");
            std::fs::create_dir_all(test_path1.parent().unwrap()).unwrap();
            std::fs::write(&test_path1, "<?php").unwrap();

            let test_path2 = temp_dir.path().join("tests/Integration/FooTest.php");
            std::fs::create_dir_all(test_path2.parent().unwrap()).unwrap();
            std::fs::write(&test_path2, "<?php").unwrap();

            let rules = vec![PathMappingRule {
                source: "src/{path}.php".to_string(),
                tests: vec![
                    "tests/Unit/{path}Test.php".to_string(),
                    "tests/Integration/{path}Test.php".to_string(),
                ],
            }];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert_eq!(result.len(), 2);
            assert!(result.contains(&"tests/Unit/FooTest.php".to_string()));
            assert!(result.contains(&"tests/Integration/FooTest.php".to_string()));
        }

        #[test]
        fn test_multiple_rules_first_match_wins() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            // Create test file that matches first rule
            let test_path = temp_dir.path().join("tests/Unit/FooTest.php");
            std::fs::create_dir_all(test_path.parent().unwrap()).unwrap();
            std::fs::write(&test_path, "<?php").unwrap();

            let rules = vec![
                PathMappingRule {
                    source: "src/{path}.php".to_string(),
                    tests: vec!["tests/Unit/{path}Test.php".to_string()],
                },
                PathMappingRule {
                    source: "src/{path}.php".to_string(),
                    tests: vec!["tests/Feature/{path}Test.php".to_string()],
                },
            ];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            // Both rules match, so we get tests from both
            assert_eq!(result.len(), 1);
            assert_eq!(result[0], "tests/Unit/FooTest.php");
        }

        #[test]
        fn test_rule_with_empty_tests_returns_empty() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let rules = vec![PathMappingRule {
                source: "src/{path}.php".to_string(),
                tests: vec![],
            }];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert!(result.is_empty());
        }

        #[test]
        fn test_rule_matches_but_test_files_missing_returns_empty() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");
            let rules = vec![PathMappingRule {
                source: "src/{path}.php".to_string(),
                tests: vec!["tests/Unit/{path}Test.php".to_string()],
            }];

            let result = apply_path_mapping("src/Foo.php", &rules, temp_dir.path());
            assert!(result.is_empty());
        }
    }

    mod test_find_related_tests {
        use super::*;
        use crate::config::TestDiscoveryStrategy;
        use tempfile::TempDir;

        #[test]
        fn test_combines_multiple_strategies() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            // Create test file for path mapping
            let test_path1 = temp_dir.path().join("tests/Unit/FooTest.php");
            std::fs::create_dir_all(test_path1.parent().unwrap()).unwrap();
            std::fs::write(&test_path1, "<?php").unwrap();

            // Create test file for grep search
            let test_dir = temp_dir.path().join("tests/Integration");
            std::fs::create_dir_all(&test_dir).unwrap();
            let test_path2 = test_dir.join("FooIntegrationTest.php");
            std::fs::write(&test_path2, "#[CoversClass(Foo::class)]").unwrap();

            let strategies = vec![
                TestDiscoveryStrategy::PathMapping {
                    rules: vec![PathMappingRule {
                        source: "src/{path}.php".to_string(),
                        tests: vec!["tests/Unit/{path}Test.php".to_string()],
                    }],
                },
                TestDiscoveryStrategy::GrepSearch {
                    search_dirs: vec!["tests/Integration".to_string()],
                    pattern: r"CoversClass\({basename}::class\)".to_string(),
                },
            ];

            let result = find_related_tests(&strategies, &["src/Foo.php"], temp_dir.path()).tests;
            assert_eq!(result.len(), 2);
            assert!(result.contains(&"tests/Unit/FooTest.php".to_string()));
            assert!(result.contains(&"tests/Integration/FooIntegrationTest.php".to_string()));
        }

        #[test]
        fn test_deduplicates_across_strategies() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            // Create a single test file
            let test_path = temp_dir.path().join("tests/Unit/FooTest.php");
            std::fs::create_dir_all(test_path.parent().unwrap()).unwrap();
            std::fs::write(&test_path, "#[CoversClass(Foo::class)]").unwrap();

            let strategies = vec![
                TestDiscoveryStrategy::PathMapping {
                    rules: vec![PathMappingRule {
                        source: "src/{path}.php".to_string(),
                        tests: vec!["tests/Unit/{path}Test.php".to_string()],
                    }],
                },
                TestDiscoveryStrategy::GrepSearch {
                    search_dirs: vec!["tests/Unit".to_string()],
                    pattern: r"CoversClass\({basename}::class\)".to_string(),
                },
            ];

            let result = find_related_tests(&strategies, &["src/Foo.php"], temp_dir.path()).tests;
            // Should only have one entry even though both strategies found it
            assert_eq!(result.len(), 1);
            assert_eq!(result[0], "tests/Unit/FooTest.php");
        }

        #[test]
        fn test_sorts_results() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            // Create multiple test files with names that need sorting
            let test_paths = vec!["tests/ZTest.php", "tests/ATest.php", "tests/MTest.php"];

            for path in &test_paths {
                let full_path = temp_dir.path().join(path);
                std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
                std::fs::write(&full_path, "<?php").unwrap();
            }

            let strategies = vec![TestDiscoveryStrategy::PathMapping {
                rules: vec![PathMappingRule {
                    source: "src/{path}.php".to_string(),
                    tests: test_paths.iter().map(|s| s.to_string()).collect(),
                }],
            }];

            let result = find_related_tests(&strategies, &["src/Foo.php"], temp_dir.path()).tests;
            assert_eq!(result.len(), 3);
            // Results should be sorted alphabetically
            assert_eq!(result[0], "tests/ATest.php");
            assert_eq!(result[1], "tests/MTest.php");
            assert_eq!(result[2], "tests/ZTest.php");
        }

        #[test]
        fn test_empty_source_files() {
            let temp_dir = TempDir::new().expect("Failed to create temp dir");

            let strategies = vec![TestDiscoveryStrategy::PathMapping {
                rules: vec![PathMappingRule {
                    source: "src/{path}.php".to_string(),
                    tests: vec!["tests/Unit/{path}Test.php".to_string()],
                }],
            }];

            let result = find_related_tests(&strategies, &[], temp_dir.path()).tests;
            assert!(result.is_empty());
        }

        #[test]
        fn test_empty_strategies_returns_empty() {
            let strategies: Vec<TestDiscoveryStrategy> = vec![];
            let result = find_related_tests(&strategies, &["src/Foo.php"], Path::new("/")).tests;
            assert!(result.is_empty());
        }
    }

    mod grep_search_tests {
        use super::*;
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tempfile::TempDir;

        fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }

        /// `grep_search` of `sources` over `dirs` with `options`, tests
        /// sorted (walk order is not part of the contract)
        fn search_in(
            root: &Path,
            sources: &[&str],
            dirs: &[&str],
            pattern: &str,
            options: &SearchOptions,
        ) -> DiscoveredTests {
            let dirs: Vec<String> = dirs.iter().map(|d| d.to_string()).collect();
            let mut found = grep_search(sources, &dirs, pattern, root, options);
            found.tests.sort();
            found
        }

        /// [`search_in`] over `tests/` with the production options
        fn search(root: &Path, sources: &[&str], pattern: &str) -> DiscoveredTests {
            search_in(root, sources, &["tests"], pattern, &SearchOptions::DEFAULT)
        }

        /// `found` is exactly `tests`, without warnings
        fn assert_found(found: &DiscoveredTests, tests: &[&str]) {
            assert_eq!(found.tests, tests);
            assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        }

        const COVERS: &str = r"CoversClass\({basename}::class\)";

        #[test]
        fn finds_matching_files_in_nested_dirs() {
            let root = TempDir::new().unwrap();
            let r = root.path();
            write(
                r,
                "tests/Unit/AttachmentTest.php",
                "#[CoversClass(Attachment::class)]",
            );
            write(
                r,
                "tests/Unit/Domain/AttachmentIntegrationTest.php",
                "<?php\n#[CoversClass(Attachment::class)]\nclass AttachmentIntegrationTest {}",
            );
            write(
                r,
                "tests/Unit/OtherTest.php",
                "class OtherTest extends TestCase {}",
            );

            let options = &SearchOptions::DEFAULT;
            let found = search_in(
                r,
                &["src/Domain/Attachment.php"],
                &["tests/Unit"],
                COVERS,
                options,
            );
            assert_found(
                &found,
                &[
                    "tests/Unit/AttachmentTest.php",
                    "tests/Unit/Domain/AttachmentIntegrationTest.php",
                ],
            );
        }

        #[rstest]
        #[case::no_dirs(&[])]
        #[case::missing_dir(&["nonexistent/dir"])]
        #[case::empty_dir(&["tests/Empty"])]
        fn no_searchable_dir_finds_nothing(#[case] dirs: &[&str]) {
            let root = TempDir::new().unwrap();
            std::fs::create_dir_all(root.path().join("tests/Empty")).unwrap();
            write(root.path(), "other/FooTest.php", "CoversClass(Foo::class)");

            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                dirs,
                COVERS,
                &SearchOptions::DEFAULT,
            );
            assert_eq!(found, DiscoveredTests::default());
        }

        #[test]
        fn missing_dir_skipped_and_other_dirs_searched() {
            let root = TempDir::new().unwrap();
            write(root.path(), "b/FooTest.php", "Foo");

            let options = &SearchOptions::DEFAULT;
            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                &["a", "b"],
                "{basename}",
                options,
            );
            assert_found(&found, &["b/FooTest.php"]);
        }

        #[test]
        fn no_source_files_finds_nothing() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", "anything");

            assert_eq!(search(root.path(), &[], ""), DiscoveredTests::default());
        }

        #[test]
        fn multiple_sources_union_deduped_sorted_across_dirs() {
            let root = TempDir::new().unwrap();
            let r = root.path();
            write(r, "tests/A/FooTest.php", "CoversClass(Foo::class)");
            write(r, "tests/A/BarTest.php", "CoversClass(Bar::class)");
            write(
                r,
                "tests/A/BothTest.php",
                "CoversClass(Foo::class) CoversClass(Bar::class)",
            );
            write(r, "tests/A/OtherTest.php", "CoversClass(Other::class)");
            write(r, "tests/B/nested/BarTest.php", "CoversClass(Bar::class)");
            let strategies = vec![TestDiscoveryStrategy::GrepSearch {
                search_dirs: vec!["tests/A".to_string(), "tests/B".to_string()],
                pattern: COVERS.to_string(),
            }];

            let found = find_related_tests(&strategies, &["src/Foo.php", "src/Bar.php"], r);
            assert_found(
                &found,
                &[
                    "tests/A/BarTest.php",
                    "tests/A/BothTest.php",
                    "tests/A/FooTest.php",
                    "tests/B/nested/BarTest.php",
                ],
            );
        }

        #[test]
        fn dash_leading_pattern_matches_literally() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FlagTest.sh", "run --Foo now");
            write(root.path(), "tests/Other.sh", "nothing");

            let found = search(root.path(), &["src/Foo.sh"], "--{basename}");
            assert_found(&found, &["tests/FlagTest.sh"]);
        }

        #[rstest]
        #[case::docs_example(r"class\s+\w*{basename}Test")]
        #[case::plus(r"class +{basename}Test")]
        #[case::alternation(r"class (Foo|{basename})Test")]
        #[case::star(r"class\s*\w*{basename}Test")]
        fn rust_regex_syntax_discovers_test(#[case] pattern: &str) {
            let root = TempDir::new().unwrap();
            write(
                root.path(),
                "tests/UserServiceTest.php",
                "<?php\nclass UserServiceTest extends TestCase {}\n",
            );
            write(
                root.path(),
                "tests/OtherTest.php",
                "<?php\nclass OtherTest {}\n",
            );

            let found = search(root.path(), &["src/UserService.php"], pattern);
            assert_found(&found, &["tests/UserServiceTest.php"]);
        }

        #[test]
        fn bre_escapes_are_literal_characters() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", "class FooTest");
            write(
                root.path(),
                "tests/UserServiceTest.php",
                "class UserServiceTest",
            );
            write(
                root.path(),
                "tests/LiteralTest.php",
                "class (Foo|UserService)Test",
            );

            let found = search(
                root.path(),
                &["src/UserService.php"],
                r"class \(Foo\|{basename}\)Test",
            );
            assert_found(&found, &["tests/LiteralTest.php"]);
        }

        /// A test naming the changed file literally is found, a decoy the
        /// unescaped value would match (or the escaped one must not) is not.
        #[rstest]
        #[case::brackets(
            "pages/[id].tsx",
            "from '.*/{basename}'",
            "import P from '../pages/[id]'",
            "import d from '../lib/d'"
        )]
        #[case::spread(
            "pages/[...slug].tsx",
            "from '.*/{basename}'",
            "import S from '../pages/[...slug]'",
            "import d from '../lib/d'"
        )]
        #[case::dot("src/foo.bar.ts", "{basename}", "import 'foo.bar'", "import 'fooXbar'")]
        #[case::plus(
            "src/routes/+page.svelte",
            "{filename}",
            "render(+page.svelte)",
            "render(page.svelte)"
        )]
        #[case::dollar("app/routes/$id.tsx", "/{basename}'", "from './$id'", "from './id'")]
        #[case::parens(
            "app/(group)/layout.tsx",
            "{path}'",
            "from '../app/(group)/layout'",
            "from '../app/group/layout'"
        )]
        #[case::quantifier_repeats_whole_value(
            "src/Foo.php",
            "use {basename}?;",
            "use Foo;",
            "use Fo;"
        )]
        #[case::quantifier_allows_no_value("src/Foo.php", "use {basename}?;", "use ;", "use Fo;")]
        #[case::verbose_mode_keeps_value_spaces(
            "src/My Widget.ts",
            r"(?x) import \s+ {basename}",
            "import My Widget",
            "import MyWidget"
        )]
        fn placeholder_values_match_literally(
            #[case] source: &str,
            #[case] pattern: &str,
            #[case] target: &str,
            #[case] decoy: &str,
        ) {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/target.test.ts", target);
            write(root.path(), "tests/decoy.test.ts", decoy);

            let found = search(root.path(), &[source], pattern);
            assert_found(&found, &["tests/target.test.ts"]);
        }

        #[test]
        fn source_names_with_metacharacters_match_literally() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", "uses Foo");
            write(root.path(), "tests/PageTest.tsx", "renders [[...slug]]");
            write(root.path(), "tests/Other.tsx", "renders s");

            let found = search(
                root.path(),
                &["app/[[...slug]].tsx", "src/Foo.php"],
                "{basename}",
            );
            assert_found(&found, &["tests/FooTest.php", "tests/PageTest.tsx"]);
        }

        /// An empty value (`Makefile` has no extension and no dir) still
        /// compiles: a quantifier after it repeats the empty value
        #[rstest]
        #[case::repeated_empty_extension("{extension}+{basename}")]
        #[case::anchored_empty_dirname("^{dirname}{basename}")]
        fn empty_value_compiles(#[case] pattern: &str) {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/MakeTest.sh", "Makefile rules\n");

            let found = search(root.path(), &["Makefile"], pattern);
            assert_found(&found, &["tests/MakeTest.sh"]);
        }

        #[test]
        fn invalid_pattern_dropped_once_naming_source() {
            // Edge case: built without load-time validation
            let root = TempDir::new().unwrap();
            write(root.path(), "a/FooTest.php", "(Foo");
            write(root.path(), "b/FooTest.php", "(Foo");

            let options = &SearchOptions::DEFAULT;
            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                &["a", "b"],
                "({basename}",
                options,
            );
            assert!(found.tests.is_empty());
            assert_eq!(
                found.warnings,
                vec!["test discovery: pattern for `src/Foo.php` dropped: `((?-x:Foo)`: unclosed group"]
            );
        }

        #[test]
        fn pattern_too_big_alone_is_dropped_others_kept() {
            let root = TempDir::new().unwrap();
            let long = "L".repeat(10_000);
            let long_source = format!("src/{long}.php");
            write(root.path(), "tests/FooTest.php", "Foo");
            write(root.path(), "tests/LongTest.php", &long);
            let options = SearchOptions {
                size_limit: 20_000,
                ..SearchOptions::DEFAULT
            };

            let sources = ["src/Foo.php", long_source.as_str()];
            let found = search_in(root.path(), &sources, &["tests"], "{basename}", &options);
            assert_eq!(found.tests, vec!["tests/FooTest.php"]);
            assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
            let prefix = format!("test discovery: pattern for `{long_source}` dropped: ");
            assert!(
                found.warnings[0].starts_with(&prefix),
                "{}",
                found.warnings[0]
            );
        }

        #[test]
        fn hidden_and_gitignored_files_are_searched() {
            let root = TempDir::new().unwrap();
            let r = root.path();
            write(r, "tests/.gitignore", "*.php\n.hidden/\n");
            write(r, "tests/.FooTest.php", "Foo");
            write(r, "tests/.hidden/FooTest.php", "Foo");

            let found = search(r, &["src/Foo.php"], "{basename}");
            assert_found(&found, &["tests/.FooTest.php", "tests/.hidden/FooTest.php"]);
        }

        #[test]
        fn matching_binary_file_is_listed() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/blob.bin", b"\x00\xffFoo\x00\n");

            let found = search(root.path(), &["src/Foo.php"], "{basename}");
            assert_found(&found, &["tests/blob.bin"]);
        }

        /// Matching is per line, like grep: each line is the haystack, so
        /// `^` / `$` / `\A` / `\z` anchor each line and a match never spans
        /// a line break.
        #[rstest]
        #[case::caret_per_line(r"^use .*\\{basename};$", "<?php\nuse App\\Foo;\n", true)]
        #[case::caret_not_mid_line(r"^use .*\\{basename};", "<?php // use App\\Foo;\n", false)]
        #[case::start_of_text_per_line(r"\Ause {basename};", "<?php\n\nuse Foo;\n", true)]
        #[case::end_of_text_per_line(r"use {basename};\z", "<?php\nuse Foo;\n}\n", true)]
        #[case::multi_line_off_per_line(r"(?-m)^use {basename};", "<?php\n\nuse Foo;\n", true)]
        #[case::multi_line_off_with_flags(r"(?i-m)^USE {basename};$", "<?php\n\nuse Foo;\n", true)]
        #[case::no_match_across_lines(r"class\s*{basename}Test", "class\nFooTest\n", false)]
        #[case::empty_pattern_matches_a_line("", "x", true)]
        #[case::empty_pattern_skips_empty_file("", "", false)]
        fn matching_is_line_oriented(
            #[case] pattern: &str,
            #[case] content: &str,
            #[case] found: bool,
        ) {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", content);

            let expected: &[&str] = if found { &["tests/FooTest.php"] } else { &[] };
            assert_found(&search(root.path(), &["src/Foo.php"], pattern), expected);
        }

        static MAX_READ: AtomicUsize = AtomicUsize::new(0);

        /// A file whose reads record the largest buffer asked for
        fn open_recording(path: &Path) -> std::io::Result<Box<dyn Read>> {
            struct Recording(std::fs::File);
            impl Read for Recording {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    MAX_READ.fetch_max(buf.len(), Ordering::Relaxed);
                    self.0.read(buf)
                }
            }
            Ok(Box::new(Recording(std::fs::File::open(path)?)))
        }

        #[test]
        fn file_is_streamed_in_chunks_matching_lines_across_them() {
            let root = TempDir::new().unwrap();
            // `Foo` straddles the 8-byte chunk boundary (bytes 6..9); the
            // decoy's `Fo` / `o` are split by a newline, not a chunk
            write(
                root.path(),
                "tests/FooTest.php",
                "abc\nx Foo y\nzzzzzzzzzzzz\n",
            );
            write(
                root.path(),
                "tests/Other.php",
                "abc\nx Fo\no y\nzzzzzzzzzzzz\n",
            );
            let options = SearchOptions {
                chunk_size: 8,
                open: open_recording,
                ..SearchOptions::DEFAULT
            };

            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                &["tests"],
                "{basename}",
                &options,
            );
            assert_found(&found, &["tests/FooTest.php"]);
            let max = MAX_READ.load(Ordering::Relaxed);
            assert!((1..=8).contains(&max), "largest read: {max} bytes");
        }

        #[test]
        fn line_longer_than_chunk_is_matched_whole() {
            let root = TempDir::new().unwrap();
            let line = format!("{}Foo{}\n", "a".repeat(20), "b".repeat(20));
            write(root.path(), "tests/FooTest.php", &line);
            let options = SearchOptions {
                chunk_size: 8,
                ..SearchOptions::DEFAULT
            };

            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                &["tests"],
                "^a+Foob+$",
                &options,
            );
            assert_found(&found, &["tests/FooTest.php"]);
        }

        /// A read that never returns (stale network mount)
        fn open_stuck(path: &Path) -> std::io::Result<Box<dyn Read>> {
            if path.ends_with("Stuck.php") {
                std::thread::sleep(Duration::from_secs(3600));
            }
            Ok(Box::new(std::fs::File::open(path)?))
        }

        #[test]
        fn blocked_read_times_out_keeping_matches_so_far() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", "Foo");
            write(root.path(), "tests/Stuck.php", "Foo");
            let options = SearchOptions {
                timeout: Duration::from_millis(300),
                open: open_stuck,
                ..SearchOptions::DEFAULT
            };
            let started = Instant::now();

            let found = search_in(
                root.path(),
                &["src/Foo.php"],
                &["tests"],
                "{basename}",
                &options,
            );
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_eq!(found.tests, vec!["tests/FooTest.php"]);
            assert_eq!(
                found.warnings,
                vec!["test discovery: search in `tests` failed: timed out after 0s"]
            );
        }

        #[cfg(unix)]
        #[test]
        fn symlinks_below_search_dir_are_not_followed() {
            let root = TempDir::new().unwrap();
            let r = root.path();
            write(r, "outside/FooTest.php", "Foo");
            write(r, "tests/RealTest.php", "Foo");
            std::os::unix::fs::symlink(r.join("outside"), r.join("tests/linked_dir")).unwrap();
            std::os::unix::fs::symlink(r.join("outside/FooTest.php"), r.join("tests/Linked.php"))
                .unwrap();

            let found = search(r, &["src/Foo.php"], "{basename}");
            assert_found(&found, &["tests/RealTest.php"]);
        }

        #[cfg(unix)]
        #[test]
        fn fifo_in_search_dir_does_not_hang() {
            let root = TempDir::new().unwrap();
            write(root.path(), "tests/FooTest.php", "Foo");
            let status = std::process::Command::new("mkfifo")
                .arg(root.path().join("tests/pipe"))
                .status()
                .unwrap();
            assert!(status.success());
            let started = Instant::now();

            let found = search(root.path(), &["src/Foo.php"], "{basename}");
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_found(&found, &["tests/FooTest.php"]);
        }

        /// Unreadable entries keep the other matches, one warning per dir.
        /// Skipped as root (permissions don't apply).
        #[cfg(unix)]
        #[test]
        fn unreadable_entries_keep_matches_and_warn_once() {
            use std::os::unix::fs::PermissionsExt;
            let root = TempDir::new().unwrap();
            let r = root.path();
            write(r, "tests/FooTest.php", "Foo");
            write(r, "tests/locked/BarTest.php", "Foo");
            write(r, "tests/Secret.php", "Foo");
            let lock = |path: &str, mode| {
                let perms = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(r.join(path), perms).unwrap();
            };
            lock("tests/locked", 0o000);
            lock("tests/Secret.php", 0o000);
            if std::fs::read(r.join("tests/Secret.php")).is_ok() {
                lock("tests/locked", 0o755);
                return;
            }

            let found = search(r, &["src/Foo.php"], "{basename}");
            lock("tests/locked", 0o755);
            assert_eq!(found.tests, vec!["tests/FooTest.php"]);
            assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
            let warning = &found.warnings[0];
            assert!(
                warning.starts_with("test discovery: search in `tests` failed: "),
                "{warning}"
            );
            assert!(warning.contains("Permission denied"), "{warning}");
            assert!(warning.ends_with(" (and 1 more)"), "{warning}");
        }

        #[rstest]
        #[case::docs_example(r"class\s+\w*{basename}Test")]
        #[case::repetition_after_placeholder("{basename}{2}")]
        #[case::quantifier_after_empty_capable_value("{extension}+")]
        #[case::empty("")]
        #[case::unknown_braces_literal_after_escape(r"\{name\}{path}")]
        fn validate_pattern_accepts(#[case] pattern: &str) {
            validate_pattern(pattern).unwrap();
        }

        #[rstest]
        #[case::unclosed_group("class (Foo|{basename}Test", "unclosed group")]
        #[case::bare_repetition("+{basename}", "repetition operator missing expression")]
        #[case::escaped_placeholder_brace(r"\{basename}", "unopened group")]
        fn validate_pattern_rejects_with_cause(#[case] pattern: &str, #[case] cause: &str) {
            assert_eq!(validate_pattern(pattern).unwrap_err(), cause);
        }
    }
}
