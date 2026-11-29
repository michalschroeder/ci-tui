//! Shared test fixtures and builders for CI configuration
//!
//! This module provides reusable configuration builders and fixtures for tests,
//! eliminating the need for 40+ lines of inline YAML config per test.
//!
//! # When to use what
//!
//! - **Fixtures**: Use predefined fixtures like `minimal_config()`, `php_project_config()`,
//!   or `rust_project_config()` for common test scenarios
//! - **Builder**: Use `ConfigBuilder::new().with_*().build()` when you need custom
//!   configuration with specific patterns, checks, or settings
//! - **Inline**: Keep truly unique edge-case configs inline with `// Edge case: ...` comment
//!
//! # Basic usage examples
//!
//! ```rust
//! use crate::common::configs::{minimal_config, ConfigBuilder, CheckBuilder};
//!
//! // Use a fixture for common scenarios
//! let config = rust_project_config();
//!
//! // Build custom config with builder pattern
//! let config = ConfigBuilder::new()
//!     .with_file_pattern("php", r"\.php$", Some("yellow"))
//!     .with_check("lint", "phpcs", CheckBuilder::new("PHP CodeSniffer", "phpcs")
//!         .with_file_pattern_trigger("php")
//!         .build())
//!     .build();
//! ```

use ci_tui::config::{
    CheckDefinition, CheckTriggers, CiConfig, ComposeConfig, DockerConfig, DockerMode, FilePattern,
    GitConfig, GroupConfig, ImageConfig, OnFailure, PathMappingRule, PreCommand,
    TestDiscoveryConfig, TestDiscoveryStrategy,
};
use indexmap::IndexMap;
use std::collections::HashMap;
use std::num::NonZeroUsize;

/// Builder for creating `CiConfig` instances in tests
///
/// Starts with minimal valid defaults and allows customization through fluent API.
pub struct ConfigBuilder {
    version: u32,
    docker_project_dir: String,
    docker_service: String,
    docker_shell: String,
    docker_env: HashMap<String, String>,
    docker_image: Option<String>,
    docker_work_dir: Option<String>,
    docker_volume_mount: Option<String>,
    git_base: String,
    git_fallback: String,
    file_patterns: HashMap<String, FilePattern>,
    checks: IndexMap<String, GroupConfig>,
    ignore_patterns: Vec<String>,
    max_parallel: Option<NonZeroUsize>,
}

impl ConfigBuilder {
    /// Create a new builder with minimal valid configuration
    pub fn new() -> Self {
        Self {
            version: 2,
            docker_project_dir: "./test".to_string(),
            docker_service: "app".to_string(),
            docker_shell: "bash".to_string(),
            docker_env: HashMap::new(),
            docker_image: None,
            docker_work_dir: None,
            docker_volume_mount: None,
            git_base: "main".to_string(),
            git_fallback: "HEAD~1".to_string(),
            file_patterns: HashMap::new(),
            checks: IndexMap::new(),
            ignore_patterns: Vec::new(),
            max_parallel: None,
        }
    }

    /// Set top-level `max_parallel` (cap on concurrent checks per parallel group)
    #[allow(dead_code)]
    pub fn with_max_parallel(mut self, n: usize) -> Self {
        self.max_parallel = Some(NonZeroUsize::new(n).expect("max_parallel >= 1"));
        self
    }

    /// Set a group's `max_parallel` (creates a parallel group if it doesn't exist)
    #[allow(dead_code)]
    pub fn with_group_max_parallel(mut self, group_id: &str, n: usize) -> Self {
        self = self.with_parallel_group(group_id);
        self.checks[group_id].max_parallel = Some(NonZeroUsize::new(n).expect("max_parallel >= 1"));
        self
    }

    /// Set Docker configuration
    pub fn with_docker(mut self, project_dir: &str, service: &str) -> Self {
        self.docker_project_dir = project_dir.to_string();
        self.docker_service = service.to_string();
        self
    }

    /// Set `docker.image` (plain-image mode: every command is a `docker run`
    /// of it; `project_dir` / `service` unused)
    #[allow(dead_code)]
    pub fn with_image(mut self, image: &str) -> Self {
        self.docker_image = Some(image.to_string());
        self
    }

    /// Set `docker.work_dir` (plain-image mode: container path the repo is mounted at)
    #[allow(dead_code)]
    pub fn with_work_dir(mut self, work_dir: &str) -> Self {
        self.docker_work_dir = Some(work_dir.to_string());
        self
    }

    /// Set `docker.volume_mount` (plain-image mode: repo mount for `docker run`)
    #[allow(dead_code)]
    pub fn with_volume_mount(mut self, mount: &str) -> Self {
        self.docker_volume_mount = Some(mount.to_string());
        self
    }

    /// Add a `docker.env` entry
    #[allow(dead_code)]
    pub fn with_docker_env(mut self, key: &str, value: &str) -> Self {
        self.docker_env.insert(key.to_string(), value.to_string());
        self
    }

    /// Set git branch configuration
    pub fn with_git_branches(mut self, base: &str, fallback: &str) -> Self {
        self.git_base = base.to_string();
        self.git_fallback = fallback.to_string();
        self
    }

    /// Add a file pattern
    pub fn with_file_pattern(mut self, name: &str, pattern: &str, color: Option<&str>) -> Self {
        self.file_patterns.insert(
            name.to_string(),
            FilePattern {
                pattern: pattern.to_string(),
                color: color.map(String::from),
            },
        );
        self
    }

    /// Add a check to a group (creates group if it doesn't exist)
    pub fn with_check(mut self, group_id: &str, check_id: &str, check: CheckDefinition) -> Self {
        self.checks
            .entry(group_id.to_string())
            .or_insert_with(|| GroupConfig {
                name: None,
                parallel: false,
                stop_on_failure: false,
                pre_commands: Vec::new(),
                max_parallel: None,
                checks: IndexMap::new(),
            })
            .checks
            .insert(check_id.to_string(), check);
        self
    }

    /// Create or update a group to run checks in parallel
    pub fn with_parallel_group(mut self, group_id: &str) -> Self {
        self.checks
            .entry(group_id.to_string())
            .or_insert_with(|| GroupConfig {
                name: None,
                parallel: true,
                stop_on_failure: false,
                pre_commands: Vec::new(),
                max_parallel: None,
                checks: IndexMap::new(),
            })
            .parallel = true;
        self
    }

    /// Set the display name for a group
    pub fn with_group_name(mut self, group_id: &str, name: &str) -> Self {
        self.checks
            .entry(group_id.to_string())
            .or_insert_with(|| GroupConfig {
                name: None,
                parallel: false,
                stop_on_failure: false,
                pre_commands: Vec::new(),
                max_parallel: None,
                checks: IndexMap::new(),
            })
            .name = Some(name.to_string());
        self
    }

    /// Set ignore patterns for file filtering
    pub fn with_ignore_patterns(mut self, patterns: Vec<&str>) -> Self {
        self.ignore_patterns = patterns.into_iter().map(String::from).collect();
        self
    }

    /// Add a pre-command to a group (creates group if it doesn't exist)
    #[allow(dead_code)]
    pub fn with_pre_command(mut self, group_id: &str, name: &str, command: &str) -> Self {
        self.checks
            .entry(group_id.to_string())
            .or_insert_with(|| GroupConfig {
                name: None,
                parallel: false,
                stop_on_failure: false,
                pre_commands: Vec::new(),
                max_parallel: None,
                checks: IndexMap::new(),
            })
            .pre_commands
            .push(PreCommand {
                name: name.to_string(),
                command: command.to_string(),
                service: None,
                host: false,
                env: std::collections::HashMap::new(),
                timeout: None,
                on_failure: Default::default(),
            });
        self
    }

    /// Add a host pre-command to a group (creates group if it doesn't exist).
    /// Same as `with_pre_command` but sets `host: true` so the command runs
    /// directly on the host instead of being wrapped in `docker exec`/`docker run`.
    #[allow(dead_code)]
    pub fn with_host_pre_command(mut self, group_id: &str, name: &str, command: &str) -> Self {
        self.checks
            .entry(group_id.to_string())
            .or_insert_with(|| GroupConfig {
                name: None,
                parallel: false,
                stop_on_failure: false,
                pre_commands: Vec::new(),
                max_parallel: None,
                checks: IndexMap::new(),
            })
            .pre_commands
            .push(PreCommand {
                name: name.to_string(),
                command: command.to_string(),
                service: None,
                host: true,
                env: std::collections::HashMap::new(),
                timeout: None,
                on_failure: Default::default(),
            });
        self
    }

    /// Set compose `service` on the last pre-command added to `group_id`
    /// (panics if it has none)
    #[allow(dead_code)]
    pub fn with_pre_command_service(mut self, group_id: &str, service: &str) -> Self {
        let pre = self.checks[group_id].pre_commands.last_mut();
        pre.expect("group has a pre-command").service = Some(service.to_string());
        self
    }

    /// Add an `env` entry to the last pre-command added to `group_id`
    /// (panics if it has none)
    #[allow(dead_code)]
    pub fn with_pre_command_env(mut self, group_id: &str, key: &str, value: &str) -> Self {
        let pre = self.checks[group_id].pre_commands.last_mut();
        let pre = pre.expect("group has a pre-command");
        pre.env.insert(key.to_string(), value.to_string());
        self
    }

    /// Build the final CiConfig
    pub fn build(self) -> CiConfig {
        let mut config = CiConfig::new(
            self.version,
            DockerConfig {
                mode: match self.docker_image {
                    Some(image) => DockerMode::Image(ImageConfig {
                        image,
                        volume_mount: self.docker_volume_mount,
                        work_dir: self.docker_work_dir,
                        user: None,
                    }),
                    None => DockerMode::Compose(ComposeConfig {
                        project_dir: self.docker_project_dir,
                        service: self.docker_service,
                    }),
                },
                shell: self.docker_shell,
                env: self.docker_env,
            },
            GitConfig {
                base_branch: self.git_base,
                fallback_branch: self.git_fallback,
            },
            self.file_patterns,
            self.checks,
            self.ignore_patterns,
        );
        config.max_parallel = self.max_parallel;
        config
    }
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for creating `CheckDefinition` instances in tests
///
/// Provides fluent API for constructing check definitions with optional fields.
pub struct CheckBuilder {
    name: String,
    command: String,
    service: Option<String>,
    fix_command: Option<String>,
    triggers: Option<CheckTriggers>,
    on_demand: bool,
    allow_failure: bool,
    env: HashMap<String, String>,
}

impl CheckBuilder {
    /// Create a new check builder with required fields
    pub fn new(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            command: command.to_string(),
            service: None,
            fix_command: None,
            triggers: None,
            on_demand: false,
            allow_failure: false,
            env: HashMap::new(),
        }
    }

    /// Set the Docker service for this check
    pub fn with_service(mut self, service: &str) -> Self {
        self.service = Some(service.to_string());
        self
    }

    /// Add a fix command
    pub fn with_fix_command(mut self, fix_cmd: &str) -> Self {
        self.fix_command = Some(fix_cmd.to_string());
        self
    }

    /// Set file pattern trigger
    pub fn with_file_pattern_trigger(mut self, pattern_name: &str) -> Self {
        let triggers = self.triggers.get_or_insert_with(CheckTriggers::default);
        triggers.file_pattern = Some(pattern_name.to_string());
        self
    }

    /// Set test discovery configuration
    #[allow(dead_code)]
    pub fn with_test_discovery(mut self, config: TestDiscoveryConfig) -> Self {
        let triggers = self.triggers.get_or_insert_with(CheckTriggers::default);
        triggers.test_discovery = Some(config);
        self
    }

    /// Set `triggers.files_filter` (inline regex kept paths must match)
    #[allow(dead_code)]
    pub fn with_files_filter(mut self, pattern: &str) -> Self {
        let triggers = self.triggers.get_or_insert_with(CheckTriggers::default);
        triggers.files_filter = Some(regex::Regex::new(pattern).expect("valid files_filter"));
        self
    }

    /// Mark this check as on-demand
    pub fn on_demand(mut self) -> Self {
        self.on_demand = true;
        self
    }

    /// Mark this check `allow_failure` (a failure is a warning)
    #[allow(dead_code)]
    pub fn allow_failure(mut self) -> Self {
        self.allow_failure = true;
        self
    }

    /// Build the final CheckDefinition
    pub fn build(self) -> CheckDefinition {
        CheckDefinition {
            name: self.name,
            command: self.command,
            service: self.service,
            fix_command: self.fix_command,
            triggers: self.triggers,
            on_demand: self.on_demand,
            allow_failure: self.allow_failure,
            env: self.env,
            timeout: None,
            error_pattern: None,
        }
    }
}

/// Why [`on_failure_groups`]' checks did not run after `p1` failed: the
/// rest of `g1`, and later groups after an `abort`
#[allow(dead_code)]
pub const G1_FAILED: &str = "Not run: pre-command `p1` of group `g1` failed";
#[allow(dead_code)]
pub const G1_ABORTED: &str = "Not run: run aborted by failed pre-command `p1` of group `g1`";

/// File pattern `never` (in [`on_failure_groups`]): no changed file
/// matches it, so checks it triggers are selected on-demand
#[allow(dead_code)]
pub const NEVER_PATTERN: &str = r"\.never$";

/// `command`, first appending `name` to `log` in the working dir with `log`
#[allow(dead_code)]
pub fn logged(name: &str, command: &str, log: bool) -> String {
    match log {
        true => format!("echo {name} >> log; {command}"),
        false => command.to_string(),
    }
}

/// Two local-mode (`sh`) groups for pre-command `on_failure` tests: `g1`
/// runs pre-commands `p1` (`p1_cmd`, with `policy`) and `p2`, then check
/// `c1` (plus `od`, on-demand: triggered by [`NEVER_PATTERN`]); `g2` runs
/// pre-command `p3`, then check `c2`. Commands pass; with `log` each one
/// logs its name first (see [`logged`]).
#[allow(dead_code)]
pub fn on_failure_groups(p1_cmd: &str, policy: OnFailure, log: bool) -> CiConfig {
    let check = |id: &str| CheckBuilder::new(id, &logged(id, "true", log));
    let mut config = ConfigBuilder::new()
        .with_file_pattern("never", NEVER_PATTERN, None)
        .with_pre_command("g1", "p1", &logged("p1", p1_cmd, log))
        .with_pre_command("g1", "p2", &logged("p2", "true", log))
        .with_check("g1", "c1", check("c1").build())
        .with_check(
            "g1",
            "od",
            check("od").with_file_pattern_trigger("never").build(),
        )
        .with_pre_command("g2", "p3", &logged("p3", "true", log))
        .with_check("g2", "c2", check("c2").build())
        .build();
    config.checks["g1"].pre_commands[0].on_failure = policy;
    config.runner = super::local_sh();
    config
}

/// Why later groups did not run after check `c1` of `stop_on_failure`
/// group `g1` failed ([`stop_on_failure_groups`])
#[allow(dead_code)]
pub const G1_STOPPED: &str =
    "Not run: run stopped by failed check `c1` of group `g1` (stop_on_failure)";

/// [`on_failure_groups`] (pre-commands pass) with `g1` set to
/// `stop_on_failure: true` and its check `c1` running `c1_cmd`
#[allow(dead_code)]
pub fn stop_on_failure_groups(c1_cmd: &str, log: bool) -> CiConfig {
    let mut config = on_failure_groups("true", OnFailure::Abort, log);
    let g1 = &mut config.checks["g1"];
    g1.stop_on_failure = true;
    g1.checks["c1"].command = logged("c1", c1_cmd, log);
    config
}

/// Minimal valid config with docker, git, no checks
pub fn minimal_config() -> CiConfig {
    ConfigBuilder::new().build()
}

/// PHP project with lint check and common patterns (matches original minimal_config_yaml from config.rs tests)
pub fn php_project_config() -> CiConfig {
    ConfigBuilder::new()
        .with_docker("./infrastructure", "php")
        .with_git_branches("development", "HEAD~1")
        .with_file_pattern("php", r"\.php$", None)
        .with_file_pattern("php_src", r"^src/", Some("blue"))
        .with_file_pattern("tests", r"tests/.*\.php$", Some("green"))
        .with_ignore_patterns(vec![r"\.md$", r"\.github/"])
        .with_check(
            "fast",
            "php-lint",
            CheckBuilder::new("PHP syntax check", "php-lint {files}")
                .with_file_pattern_trigger("php")
                .build(),
        )
        .with_group_name("fast", "Fast Checks")
        .with_parallel_group("fast")
        .with_check(
            "tests",
            "phpunit",
            CheckBuilder::new("PHPUnit Tests", "phpunit {files}")
                .with_service("custom-service")
                .with_file_pattern_trigger("tests")
                .build(),
        )
        .build()
}

/// Rust project with clippy, fmt, and test checks
pub fn rust_project_config() -> CiConfig {
    ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", Some("yellow"))
        .with_file_pattern("toml", r"\.toml$", Some("cyan"))
        .with_parallel_group("lint")
        .with_check(
            "lint",
            "clippy",
            CheckBuilder::new("Clippy", "cargo clippy")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .with_check(
            "lint",
            "fmt",
            CheckBuilder::new("Format Check", "cargo fmt --check")
                .with_fix_command("cargo fmt")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .with_check(
            "test",
            "unit",
            CheckBuilder::new("Unit Tests", "cargo test")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .build()
}

/// Group `lint` (pre-command `init-db`) with two fixable checks on `.rs`
/// files: `fmt` (`cargo fmt --check`) and `fmt2` (`rustfmt --check`)
#[allow(dead_code)]
pub fn fixable_group_with_setup_config() -> CiConfig {
    let fixable = |name, check: &str, fix: &str| {
        CheckBuilder::new(name, &format!("{check} {{files}}"))
            .with_fix_command(&format!("{fix} {{files}}"))
            .with_file_pattern_trigger("rust")
            .build()
    };
    ConfigBuilder::new()
        .with_file_pattern("rust", r"\.rs$", None)
        .with_pre_command("lint", "db", "init-db")
        .with_check(
            "lint",
            "fmt",
            fixable("Format", "cargo fmt --check", "cargo fmt"),
        )
        .with_check(
            "lint",
            "fmt2",
            fixable("Format 2", "rustfmt --check", "rustfmt"),
        )
        .build()
}

/// Config with common ignore patterns (\.md$, \.github/) - matches test expectations
pub fn config_with_ignore_patterns() -> CiConfig {
    ConfigBuilder::new()
        .with_ignore_patterns(vec![r"\.md$", r"\.github/"])
        .build()
}

/// Config with custom ignore patterns for filtering tests
pub fn config_with_custom_ignore_patterns(patterns: Vec<&str>) -> CiConfig {
    ConfigBuilder::new().with_ignore_patterns(patterns).build()
}

/// Config with a check that always runs (no triggers)
pub fn config_with_always_run_check() -> CiConfig {
    ConfigBuilder::new()
        .with_check(
            "always",
            "always-run",
            CheckBuilder::new("Always Run Check", "echo 'always runs'").build(),
        )
        .build()
}

/// Config for widget tests with Rust lint and test groups
///
/// Provides a Rust project config matching the original widget_test_config_yaml():
/// - lint group (parallel): clippy, fmt (with fix_command)
/// - test group: unit tests
pub fn widget_test_config() -> CiConfig {
    ConfigBuilder::new()
        .with_docker("./test", "app")
        .with_git_branches("main", "HEAD~1")
        .with_file_pattern("rust", r"\.rs$", Some("yellow"))
        .with_file_pattern("toml", r"\.toml$", Some("cyan"))
        .with_parallel_group("lint")
        .with_group_name("lint", "Lint")
        .with_check(
            "lint",
            "clippy",
            CheckBuilder::new("Clippy", "cargo clippy")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .with_check(
            "lint",
            "fmt",
            CheckBuilder::new("Format Check", "cargo fmt --check")
                .with_fix_command("cargo fmt")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .with_group_name("test", "Tests")
        .with_check(
            "test",
            "unit",
            CheckBuilder::new("Unit Tests", "cargo test")
                .with_file_pattern_trigger("rust")
                .build(),
        )
        .build()
}

/// Test discovery mapping `src/{path}.rs` -> `tests/{path}_test.rs` (source pattern `rust_src`)
#[allow(dead_code)]
pub fn rust_discovery() -> TestDiscoveryConfig {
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

/// [`rust_discovery`] plus a `grep_search` strategy over `tests/` with `pattern`
#[allow(dead_code)]
pub fn rust_discovery_with_grep(pattern: &str) -> TestDiscoveryConfig {
    let mut discovery = rust_discovery();
    discovery
        .strategies
        .push(TestDiscoveryStrategy::GrepSearch {
            search_dirs: vec!["tests".to_string()],
            pattern: pattern.to_string(),
        });
    discovery
}

/// Two `{files}` checks `a` and `b` (group `tests`) sharing
/// [`rust_discovery_with_grep`]`(pattern)` — source pattern `rust_src`
#[allow(dead_code)]
pub fn rust_grep_discovery_config(pattern: &str) -> CiConfig {
    let check = |name| {
        CheckBuilder::new(name, "t {files}")
            .with_test_discovery(rust_discovery_with_grep(pattern))
            .build()
    };
    ConfigBuilder::new()
        .with_file_pattern("rust_src", r"^src/.*\.rs$", None)
        .with_check("tests", "a", check("A"))
        .with_check("tests", "b", check("B"))
        .build()
}

/// One `{files}` check `c` (group `g`) discovering tests only by a
/// `grep_search` over `tests/` with `pattern`, for changes matching
/// `source_regex` (file pattern key `src`)
#[allow(dead_code)]
pub fn grep_only_discovery_config(source_regex: &str, pattern: &str) -> CiConfig {
    let discovery = TestDiscoveryConfig {
        source_pattern: "src".to_string(),
        strategies: vec![TestDiscoveryStrategy::GrepSearch {
            search_dirs: vec!["tests".to_string()],
            pattern: pattern.to_string(),
        }],
    };
    ConfigBuilder::new()
        .with_file_pattern("src", source_regex, None)
        .with_check(
            "g",
            "c",
            CheckBuilder::new("C", "t {files}")
                .with_test_discovery(discovery)
                .build(),
        )
        .build()
}

/// YAML twin of [`grep_only_discovery_config`] (local runner, source pattern
/// `^src/`) for tests that run the binary; `pattern` goes in single quotes
#[allow(dead_code)]
pub fn grep_only_discovery_yaml(pattern: &str) -> String {
    let triggers =
        "        triggers:\n          test_discovery:\n            source_pattern: src\n";
    let strategy = format!(
        "            strategies:\n              - {{type: grep_search, search_dirs: [tests], pattern: '{pattern}'}}\n"
    );
    format!(
        "{YAML_HEAD}runner: local\n{}{triggers}{strategy}",
        yaml_check("'t {files}'")
    )
    .replace(
        "file_patterns: {}",
        "file_patterns: {src: {pattern: '^src/'}}",
    )
}

/// Config with test-discovery checks in group `tests`:
/// - unit: `{files}` command
/// - slow: `{files}` command, on_demand
/// - suite: full command (no `{files}`)
/// - mixed: `{files}` command plus `file_pattern: rust_src`
#[allow(dead_code)]
pub fn rust_discovery_config() -> CiConfig {
    ConfigBuilder::new()
        .with_file_pattern("rust_src", r"^src/.*\.rs$", None)
        .with_check(
            "tests",
            "unit",
            CheckBuilder::new("Unit", "cargo test {files}")
                .with_test_discovery(rust_discovery())
                .build(),
        )
        .with_check(
            "tests",
            "slow",
            CheckBuilder::new("Slow", "slow {files}")
                .with_test_discovery(rust_discovery())
                .on_demand()
                .build(),
        )
        .with_check(
            "tests",
            "suite",
            CheckBuilder::new("Suite", "cargo test")
                .with_test_discovery(rust_discovery())
                .build(),
        )
        .with_check(
            "tests",
            "mixed",
            CheckBuilder::new("Mixed", "mixed {files}")
                .with_file_pattern_trigger("rust_src")
                .with_test_discovery(rust_discovery())
                .build(),
        )
        .build()
}

/// Test file for [`php_files_filter_config`]
#[allow(dead_code)]
pub const FOO_TEST: &str = "tools/linter/tests/Rule/FooRuleTest.php";
/// Fixtures for [`php_files_filter_config`]: match `linter_tests`, not `files_filter`
#[allow(dead_code)]
pub const FOO_FIXTURES: [&str; 2] = [
    "tools/linter/tests/Rule/Fixtures/FooRule/valid_case.php",
    "tools/linter/tests/Rule/Fixtures/FooRule/invalid_case.php",
];

/// PHP linter layout (#210): tests and their fixtures both live under
/// `tools/linter/tests/`; every check has `files_filter: Test\.php$`.
/// Discovery greps `tools/linter/tests` for `{basename}` of changed
/// `linter_src` files (so it finds fixtures too). Checks in group `tests`:
/// - unit: `phpunit {files}`, `file_pattern: linter_tests` + discovery
/// - slow: `slow {files}`, discovery only, on_demand
/// - suite: `phpunit` (no `{files}`), discovery only
#[allow(dead_code)]
pub fn php_files_filter_config() -> CiConfig {
    let discovery = || TestDiscoveryConfig {
        source_pattern: "linter_src".to_string(),
        strategies: vec![TestDiscoveryStrategy::GrepSearch {
            search_dirs: vec!["tools/linter/tests".to_string()],
            pattern: "{basename}".to_string(),
        }],
    };
    let check = |name, command| {
        CheckBuilder::new(name, command)
            .with_file_pattern_trigger("linter_tests")
            .with_test_discovery(discovery())
            .with_files_filter(r"Test\.php$")
    };
    ConfigBuilder::new()
        .with_file_pattern("linter_src", r"^tools/linter/src/.*\.php$", None)
        .with_file_pattern("linter_tests", r"^tools/linter/tests/.*\.php$", None)
        .with_check("tests", "unit", check("Unit", "phpunit {files}").build())
        .with_check(
            "tests",
            "slow",
            check("Slow", "slow {files}").on_demand().build(),
        )
        .with_check("tests", "suite", check("Suite", "phpunit").build())
        .build()
}

/// Config for checks.rs tests with warmup, fast, analysis, and test groups
///
/// Provides a PHP project config matching the original test_config_yaml() structure:
/// - warmup group: cache-warmup (always run, no triggers)
/// - fast group (parallel): php-lint, yaml-lint (with file pattern triggers)
/// - analysis group: phpstan (with fix_command)
/// - tests group: phpunit (with tests pattern trigger)
///
/// Kept `#[allow(dead_code)]`: `common` is compiled into every integration test
/// binary, but this fixture is consumed only by `characterization_tests.rs` and
/// `list_tests.rs`, so the other binaries would otherwise flag it as unused
/// under `-D warnings`.
#[allow(dead_code)]
pub fn checks_test_config() -> CiConfig {
    ConfigBuilder::new()
        .with_docker("./infrastructure", "php")
        .with_git_branches("development", "HEAD~1")
        .with_file_pattern("php", r"\.php$", None)
        .with_file_pattern("php_src", r"^src/.*\.php$", None)
        .with_file_pattern("tests", r"tests/.*\.php$", None)
        .with_file_pattern("yaml", r"\.ya?ml$", None)
        // warmup group - always runs (no triggers)
        .with_check(
            "warmup",
            "cache-warmup",
            CheckBuilder::new("Cache warmup", "bin/console cache:warmup").build(),
        )
        .with_group_name("warmup", "Cache Warmup")
        // fast group - parallel execution
        .with_parallel_group("fast")
        .with_group_name("fast", "Fast Checks")
        .with_check(
            "fast",
            "php-lint",
            CheckBuilder::new("PHP syntax check", "parallel-lint {files}")
                .with_file_pattern_trigger("php")
                .build(),
        )
        .with_check(
            "fast",
            "yaml-lint",
            CheckBuilder::new("YAML syntax check", "yaml-lint {files}")
                .with_file_pattern_trigger("yaml")
                .build(),
        )
        // analysis group - has fix command
        .with_check(
            "analysis",
            "phpstan",
            CheckBuilder::new("PHPStan", "phpstan analyse {files}")
                .with_fix_command("phpstan fix {files}")
                .with_file_pattern_trigger("php")
                .build(),
        )
        // tests group
        .with_check(
            "tests",
            "phpunit",
            CheckBuilder::new("PHPUnit", "phpunit {files}")
                .with_file_pattern_trigger("tests")
                .build(),
        )
        .build()
}

// Raw YAML for tests that run the binary (it reads config files from disk).
// `#[allow(dead_code)]`: only some integration test binaries use these.

/// Config head shared by the YAML fixtures below
#[allow(dead_code)]
pub const YAML_HEAD: &str = "version: 2
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
";

/// YAML `checks:` with one always-run check `c` running `command`
#[allow(dead_code)]
pub fn yaml_check(command: &str) -> String {
    format!("checks:\n  g:\n    checks:\n      c:\n        name: C\n        command: {command}\n")
}

/// Local-mode YAML config with one always-run check running `command`
#[allow(dead_code)]
pub fn local_yaml(command: &str) -> String {
    format!("{YAML_HEAD}runner: local\n{}", yaml_check(command))
}

/// Docker-mode YAML config; `extra` adds fields to check `c`. Fine for tests
/// that run no command in docker (no daemon needed).
#[allow(dead_code)]
pub fn docker_yaml(extra: &str) -> String {
    format!(
        "{YAML_HEAD}docker:\n  project_dir: .\n  service: app\n  shell: sh\n{}{extra}",
        yaml_check("'true'")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compose settings of a builder config (default: compose mode)
    fn compose(config: &CiConfig) -> &ComposeConfig {
        match config.docker().map(|d| &d.mode) {
            Some(DockerMode::Compose(compose)) => compose,
            other => panic!("expected compose mode, got {other:?}"),
        }
    }

    #[test]
    fn test_fixtures_are_valid() {
        let _ = minimal_config();
        let _ = php_project_config();
        let _ = rust_project_config();
        let _ = config_with_ignore_patterns();
        let _ = config_with_custom_ignore_patterns(vec![r"\.md$"]);
        let _ = config_with_always_run_check();
    }

    #[test]
    fn test_minimal_config_has_required_fields() {
        let config = minimal_config();
        assert_eq!(config.version, 2);
        let compose = compose(&config);
        assert_eq!(compose.project_dir, "./test");
        assert_eq!(compose.service, "app");
        assert_eq!(config.git.base_branch, "main");
        assert_eq!(config.git.fallback_branch, "HEAD~1");
        assert!(config.checks.is_empty());
    }

    #[test]
    fn test_rust_project_has_expected_checks() {
        let config = rust_project_config();
        assert_eq!(config.checks.len(), 2); // lint and test groups
        assert!(config.checks.contains_key("lint"));
        assert!(config.checks.contains_key("test"));

        let lint_group = &config.checks["lint"];
        assert!(lint_group.parallel);
        assert_eq!(lint_group.checks.len(), 2); // clippy and fmt
    }

    #[test]
    fn test_builder_allows_customization() {
        let config = ConfigBuilder::new()
            .with_docker("./custom", "web")
            .with_git_branches("develop", "HEAD~5")
            .with_file_pattern("custom", r"\.custom$", Some("green"))
            .build();

        let compose = compose(&config);
        assert_eq!(compose.project_dir, "./custom");
        assert_eq!(compose.service, "web");
        assert_eq!(config.git.base_branch, "develop");
        assert_eq!(config.git.fallback_branch, "HEAD~5");
        assert!(config.file_patterns.contains_key("custom"));
    }

    #[test]
    fn test_check_builder_creates_valid_definition() {
        let check = CheckBuilder::new("Test Check", "test command")
            .with_service("test-service")
            .with_fix_command("fix command")
            .with_file_pattern_trigger("test_pattern")
            .on_demand()
            .build();

        assert_eq!(check.name, "Test Check");
        assert_eq!(check.command, "test command");
        assert_eq!(check.service, Some("test-service".to_string()));
        assert_eq!(check.fix_command, Some("fix command".to_string()));
        assert!(check.on_demand);
        assert!(check.triggers.is_some());
    }
}
