//! Configuration loading and parsing from YAML files.
//!
//! This module handles all configuration-related types and loading logic for CI-TUI.
//! The configuration defines Docker settings, git base branches, file patterns for
//! triggering checks, and the checks themselves organized into execution groups.
//!
//! # Key Types
//!
//! - [`CiConfig`]: Root configuration type containing all settings
//! - [`GroupConfig`]: Configuration for a group of checks
//! - [`CheckDefinition`]: Definition of a single CI check
//! - [`TestDiscoveryConfig`]: Settings for automatic test file discovery
//!
//! # Example
//!
//! ```ignore
//! let config = load_config(Path::new("ci-tui.yaml"))?;
//! for (group_name, group) in config.groups() {
//!     println!("Group: {}", group.display_name(group_name));
//! }
//! ```

use crate::exit::ConfigError;
use anyhow::{bail, ensure, Context, Result};
use indexmap::IndexMap;
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

/// Root configuration type for CI-TUI.
///
/// Contains all settings needed to run CI checks including Docker configuration,
/// git settings, file patterns, and check definitions organized into groups.
/// Deserialized via [`RawCiConfig`] so the runner mode is resolved at parse time.
#[derive(Debug, Deserialize)]
#[serde(try_from = "RawCiConfig")]
pub struct CiConfig {
    pub version: u32,
    /// Where checks execute (`runner:` + its `docker` / `local` section)
    pub runner: ExecTarget,
    pub git: GitConfig,
    pub file_patterns: HashMap<String, FilePattern>,
    /// Check groups in execution order (YAML key order preserved)
    pub checks: IndexMap<String, GroupConfig>,
    pub ignore_patterns: Vec<String>,
    /// Max lines kept per stdout/stderr stream on a `CheckResult` (last N lines
    /// kept; older lines dropped with a "... X lines truncated" marker). Bounds
    /// memory for runaway commands. Defaults to [`DEFAULT_MAX_OUTPUT_LINES`].
    pub max_output_lines: usize,
    /// Cap on concurrent checks per `parallel: true` group (`--jobs` overrides
    /// in main). `None` = CPU count; see [`parallel_limit`].
    pub max_parallel: Option<NonZeroUsize>,
    /// TUI end-of-run bell + desktop notification (or `--notify`); see
    /// [`crate::ui::notify`]
    pub notify: bool,
    /// Hash of the config file text and local overrides, set by
    /// [`load_config`] (0 otherwise); a result cache key input, see
    /// [`crate::cache`] and [`source_hash`]
    pub(crate) source_hash: u64,
    /// Compiled ignore patterns. Populated eagerly in `load_config`; lazy fallback for
    /// test-built/cloned configs panics on invalid patterns.
    pub(crate) compiled_ignore_patterns: OnceLock<Vec<Regex>>,
    /// Compiled file_patterns regexes keyed by pattern name. Populated eagerly in `load_config`.
    pub(crate) compiled_file_patterns: OnceLock<HashMap<String, Regex>>,
}

/// Default cap on stored lines per stdout/stderr stream when `max_output_lines`
/// is omitted from the config. Generous enough for normal CI logs while still
/// bounding a runaway command.
pub const DEFAULT_MAX_OUTPUT_LINES: usize = 10_000;

/// On-disk YAML shape of [`CiConfig`]: flat `runner` flag + optional sections.
/// Converted to [`CiConfig`] (with a typed [`ExecTarget`]) right after parsing.
/// Also the root of the config JSON Schema (`ci-tui schema`); the `if`/`else`
/// mirrors the parse-time "docker section required unless `runner: local`" rule.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    title = "ci-tui config",
    description = "ci-tui.yaml: CI checks to run for changed files",
    extend(
        "if" = {"properties": {"runner": {"const": "local"}}, "required": ["runner"]},
        "else" = {"required": ["docker"], "properties": {"docker": {"type": "object"}}}
    )
)]
pub(crate) struct RawCiConfig {
    /// Config format version (must be 2)
    #[schemars(extend("const" = SUPPORTED_VERSION))]
    version: u32,
    /// Where checks run: `docker` (default) or `local` (on the host)
    #[serde(default)]
    runner: RunnerMode,
    /// Required when runner is docker (the default)
    #[serde(default)]
    docker: Option<RawDockerConfig>,
    /// Settings for runner: local
    #[serde(default)]
    local: LocalConfig,
    git: GitConfig,
    file_patterns: HashMap<String, FilePattern>,
    checks: IndexMap<String, GroupConfig>,
    #[serde(default, deserialize_with = "strict::vec")]
    ignore_patterns: Vec<String>,
    /// Default timeout for checks and pre-commands that set none
    #[serde(default, deserialize_with = "deserialize_timeout")]
    #[schemars(schema_with = "timeout_schema", description = TIMEOUT_DESCRIPTION)]
    timeout: Option<Duration>,
    /// Max lines kept per stdout/stderr stream (default 10000)
    #[serde(default)]
    max_output_lines: Option<usize>,
    /// Max checks running at once in a `parallel: true` group (>= 1; default:
    /// CPU count; `--jobs` overrides)
    #[serde(default)]
    max_parallel: Option<NonZeroUsize>,
    /// TUI: ring the bell and send a desktop notification (OSC 9) when a full
    /// run finishes (default false; `--notify` also enables it)
    #[serde(default)]
    notify: bool,
}

impl TryFrom<RawCiConfig> for CiConfig {
    type Error = String;

    fn try_from(raw: RawCiConfig) -> std::result::Result<Self, Self::Error> {
        // Before the docker section: a wrong version explains its other errors
        check_version(raw.version)?;
        let runner = match (raw.runner, raw.docker) {
            (RunnerMode::Docker, Some(docker)) => ExecTarget::Docker(docker.try_into()?),
            (RunnerMode::Docker, None) => {
                return Err(
                    "`docker` section is required when runner is `docker` (the default). \
                     Set `runner: local` to run checks on the host instead."
                        .to_string(),
                )
            }
            // A `docker` section in local mode is ignored, but must be valid
            // (mode rules too, as the schema requires)
            (RunnerMode::Local, docker) => {
                docker.map(DockerConfig::try_from).transpose()?;
                ExecTarget::Local(raw.local)
            }
        };
        let mut checks = raw.checks;
        if let Some(default) = raw.timeout {
            apply_default_timeout(&mut checks, default);
        }
        Ok(Self {
            version: raw.version,
            runner,
            git: raw.git,
            file_patterns: raw.file_patterns,
            checks,
            ignore_patterns: raw.ignore_patterns,
            max_output_lines: raw.max_output_lines.unwrap_or(DEFAULT_MAX_OUTPUT_LINES),
            max_parallel: raw.max_parallel,
            notify: raw.notify,
            source_hash: 0,
            compiled_ignore_patterns: OnceLock::new(),
            compiled_file_patterns: OnceLock::new(),
        })
    }
}

/// Fill `timeout` on every check and pre-command that has none with the
/// top-level `timeout:`. Resolved once at parse time so runners only read the
/// item's own field (retry paths never see `CiConfig`).
fn apply_default_timeout(checks: &mut IndexMap<String, GroupConfig>, default: Duration) {
    for group in checks.values_mut() {
        let pre = group.pre_commands.iter_mut().map(|p| &mut p.timeout);
        let chk = group.checks.values_mut().map(|c| &mut c.timeout);
        for timeout in pre.chain(chk) {
            timeout.get_or_insert(default);
        }
    }
}

/// String config values (#338): only a YAML string is accepted, not the text
/// of a number, bool or null, so loading agrees with the schema (`type:
/// string`) and the value never depends on how a scalar re-serializes
/// (`1.10` → `1.1`, #311). Every string field and env value goes through
/// here (`deserialize_with` helpers, [`EnvEntries`]); a schema test checks
/// each one. Map keys are left as they are (#311, #318).
///
/// "String" is what serde_yaml hands over as one, so a few scalars other
/// YAML tools type differently load as their text: `010` and `1e400`
/// (serde_yaml's int / finite-float rules) and explicitly tagged ones such
/// as `!!binary` / `!!timestamp` (a visitor never sees the tag); custom
/// `!tags` fail. Docs say to quote such values.
//
// Alternatives: a lenient exception for env values (`CI: 1`); rejected, the
// schema says string. A second YAML parser to see scalar styles and tags
// (rejecting `010`, `!!binary`); rejected, a whole parser for values nobody
// writes unquoted by mistake, and the text loaded is the text written.
mod strict {
    use serde::de::{self, Deserialize, Deserializer, Visitor};
    use std::fmt;

    /// A string-only config value
    pub(super) struct Str(pub(super) String);

    impl<'de> Deserialize<'de> for Str {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let text = deserializer.deserialize_any(StrVisitor { nullable: false })?;
            text.map(Str).ok_or_else(null_found)
        }
    }

    /// Error for a null where a string is required
    fn null_found<E: de::Error>() -> E {
        E::custom("expected a string, found null: quote the value (\"\" for an empty one)")
    }

    /// A string, or `None` for a null in any form (`~`, empty, `!!null
    /// "null"`) if `nullable`; anything else fails with a hint to quote
    /// (not the value to write: YAML already rewrote `0o17` to `15`).
    /// Errors are raised here, inside the value, so serde_yaml names its
    /// path (`docker.service`), not its parent's.
    struct StrVisitor {
        nullable: bool,
    }

    /// Error for a non-string scalar, `found` describing it
    fn not_text<E: de::Error>(found: fmt::Arguments) -> E {
        E::custom(format_args!(
            "expected a string, found {found}: quote the value as written"
        ))
    }

    impl Visitor<'_> for StrVisitor {
        type Value = Option<String>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            self.nullable.then_some(None).ok_or_else(null_found)
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Err(not_text(format_args!("boolean `{v}`")))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Err(not_text(format_args!("integer `{v}`")))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Err(not_text(format_args!("integer `{v}`")))
        }

        // serde_yaml: integers past the 64-bit range
        fn visit_i128<E: de::Error>(self, v: i128) -> Result<Self::Value, E> {
            Err(not_text(format_args!("integer `{v}`")))
        }

        fn visit_u128<E: de::Error>(self, v: u128) -> Result<Self::Value, E> {
            Err(not_text(format_args!("integer `{v}`")))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Err(not_text(format_args!("number `{v}`")))
        }
    }

    /// A string field
    pub(super) fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Str::deserialize(d).map(|s| s.0)
    }

    /// An optional string field: a null is `None`. Resolved by the visitor,
    /// not `Option`: serde_yaml's `deserialize_option` goes by the scalar's
    /// style, so `!!null "null"` would reach it as `Some`.
    pub(super) fn option<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        d.deserialize_any(StrVisitor { nullable: true })
    }

    /// A key that may be left out (`None`, with `#[serde(default)]`); a
    /// value is `Some`, a null rejected like any non-string
    pub(super) fn some<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        string(d).map(Some)
    }

    /// A list of strings
    pub(super) fn vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        Ok(Vec::<Str>::deserialize(d)?
            .into_iter()
            .map(|s| s.0)
            .collect())
    }
}

/// Deserialize an optional `timeout:` duration string (`30s`, `10m`, `1h`).
/// serde_yaml prefixes the error with the parent path (e.g. `checks.g.checks.c`), so the
/// message names the field itself: `checks.g.checks.c: `timeout`: invalid duration ...`.
/// Not [`strict`]: any scalar's text is parsed, so `timeout: 30` says the
/// unit is missing instead of asking to quote it.
fn deserialize_timeout<'de, D>(deserializer: D) -> std::result::Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|raw| {
            crate::utils::time::parse_duration(&raw)
                .map_err(|e| serde::de::Error::custom(format!("`timeout`: {e}")))
        })
        .transpose()
}

/// Deserialize an optional `field:` regex, compiled at load so a bad pattern
/// fails startup (serde_yaml prefixes the check's path, as for `timeout`).
fn deserialize_regex<'de, D>(
    deserializer: D,
    field: &str,
) -> std::result::Result<Option<Regex>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    strict::option(deserializer)?
        .map(|raw| {
            Regex::new(&raw).map_err(|e| {
                serde::de::Error::custom(format!("`{field}`: invalid regex '{raw}': {e}"))
            })
        })
        .transpose()
}

/// [`deserialize_regex`] for a check's `error_pattern:`
fn deserialize_error_pattern<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Regex>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_regex(deserializer, "error_pattern")
}

/// [`deserialize_regex`] for `triggers.files_filter:`
fn deserialize_files_filter<'de, D>(deserializer: D) -> std::result::Result<Option<Regex>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_regex(deserializer, "files_filter")
}

/// Deserialize an `env:` map, rejecting entries that can never be in a
/// process environment ([`env_entry_error`]); serde_yaml adds the path and
/// line, as for `timeout`
fn deserialize_env<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let EnvEntries(entries) = EnvEntries::deserialize(deserializer)?;
    check_env(&entries).map_err(serde::de::Error::custom)?;
    Ok(entries.into_iter().collect())
}

/// Schema of every `env:` map (`$defs/Env`): what [`deserialize_env`]
/// accepts, bar keys given twice (`1` and `"1"`), which a schema cannot see
struct EnvSchema;

impl JsonSchema for EnvSchema {
    fn schema_name() -> Cow<'static, str> {
        "Env".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "Environment variables: any key that is non-empty, \
                without `=` or NUL; any string value without NUL",
            "type": "object",
            "propertyNames": {"minLength": 1, "pattern": "^[^=\\x00]*$"},
            "additionalProperties": {"type": "string", "pattern": "^[^\\x00]*$"}
        })
    }
}

/// [`deserialize_env`] for the optional `env:` maps of [`LocalOverrides`]
fn deserialize_env_override<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<IndexMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(EnvEntries(entries)) = Option::<EnvEntries>::deserialize(deserializer)? else {
        return Ok(None);
    };
    check_env(&entries).map_err(serde::de::Error::custom)?;
    Ok(Some(entries.into_iter().collect()))
}

/// Entries of an `env:` map in file order, keys converted to strings: `1`
/// and `"1"` stay two entries for [`check_env`] (a map would keep the last).
/// Values are [`strict`]: a number / bool / null is rejected.
struct EnvEntries(Vec<(String, String)>);

impl<'de> Deserialize<'de> for EnvEntries {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(EnvEntriesVisitor)
    }
}

/// Visitor collecting [`EnvEntries`]
struct EnvEntriesVisitor;

impl<'de> serde::de::Visitor<'de> for EnvEntriesVisitor {
    type Value = EnvEntries;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a map of environment variables")
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<EnvEntries, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut entries = Vec::new();
        while let Some((key, strict::Str(value))) = map.next_entry()? {
            entries.push((key, value));
        }
        Ok(EnvEntries(entries))
    }
}

/// Error for the first (by key) entry of `entries` that
/// [`env_entry_error`] rejects, else for the first key given twice
fn check_env(entries: &[(String, String)]) -> std::result::Result<(), String> {
    let invalid = entries.iter().filter_map(env_entry_error).min();
    let error = invalid.map(|(_, error)| error).or_else(|| {
        let key = duplicate_key(entries)?;
        Some(format!(
            "duplicate entry with key {key:?} (keys compare as strings: `1` and `\"1\"` are one)"
        ))
    });
    match error {
        Some(error) => Err(format!("`env`: {error}")),
        None => Ok(()),
    }
}

/// First key of `entries` that an earlier entry has too
fn duplicate_key(entries: &[(String, String)]) -> Option<&String> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .map(|(key, _)| key)
        .find(|key| !seen.insert(*key))
}

/// `(key, error)` if `key: value` can never be a process env entry: a key
/// that is empty or contains `=` (ends the name) or NUL (ends the C
/// string), or a value containing NUL. Anything else reaches commands, the
/// whole `'K=V'` quoted ([`crate::runner`] `env_assignments`), so keys like
/// `A.B` or `-A` are fine.
fn env_entry_error((key, value): &(String, String)) -> Option<(&String, String)> {
    let error = if key.is_empty() || key.contains(['=', '\0']) {
        format!("invalid key {key:?} (keys must be non-empty, without `=` or NUL)")
    } else if value.contains('\0') {
        format!("value of key {key:?} contains NUL")
    } else {
        return None;
    };
    Some((key, error))
}

/// Built-in error-line regex for checks without `error_pattern`. Matches error
/// indicators, not paths or counts: `error:` / `Error[E0308]:` (so `src/Error.php`
/// and `0 error(s)` stay unmarked), whole-word `ERROR` / `FAIL` / `FAILED` /
/// `panicked` / `Traceback`, and `*Exception` followed by `:`, space or end of
/// line (not `FooException.php`). Case-sensitive.
const DEFAULT_ERROR_PATTERN: &str =
    r"\b[Ee]rror(?:\[\w+\])?:|\b(?:ERROR|FAIL|FAILED|panicked|Traceback)\b|\w*Exception(?::|\s|$)";

/// Compiled [`DEFAULT_ERROR_PATTERN`] (built once)
pub fn default_error_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(DEFAULT_ERROR_PATTERN).expect("valid default error pattern"))
}

/// Schema description shared by every `timeout:` field.
const TIMEOUT_DESCRIPTION: &str =
    "Max runtime: <n>s, <n>m or <n>h (e.g. 30s, 10m); expired commands are killed. A check's \
     timeout also bounds its fix_command. Unset = no limit (top-level `timeout` is the \
     default for checks, their fix commands and pre-commands)";

/// Schema for `timeout:` fields: what [`deserialize_timeout`] accepts
/// (`<n>s|m|h`, n > 0) or null.
fn timeout_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["string", "null"],
        "pattern": "^0*[1-9][0-9]*[smh]$"
    })
}

/// Where check commands execute, resolved from `runner:` at parse time.
///
/// Design: one enum instead of a `runner` flag + `Option<DockerConfig>` so
/// "docker mode without a docker section" is unrepresentable after parsing and
/// every consumer matches exhaustively (no panicking accessor). Enum rather than
/// a trait: the set of backends is closed (no others planned), and exhaustive
/// `match` keeps docker/local differences visible at each call site.
/// Command building lives in `runner.rs` (`impl ExecTarget`).
#[derive(Debug, Clone)]
pub enum ExecTarget {
    /// Run inside Docker: compose services or a plain image (see [`DockerConfig`])
    Docker(DockerConfig),
    /// Run directly on the host via `local.shell -c` from the repo root
    Local(LocalConfig),
}

/// File pattern definition with optional color for UI display
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilePattern {
    /// Regex pattern for matching files
    #[serde(deserialize_with = "strict::string")]
    pub pattern: String,
    /// Optional color for files matching this pattern (e.g., "blue", "green")
    #[serde(default, deserialize_with = "strict::option")]
    pub color: Option<String>,
}

impl Clone for CiConfig {
    fn clone(&self) -> Self {
        Self {
            version: self.version,
            runner: self.runner.clone(),
            git: self.git.clone(),
            file_patterns: self.file_patterns.clone(),
            checks: self.checks.clone(),
            ignore_patterns: self.ignore_patterns.clone(),
            max_output_lines: self.max_output_lines,
            max_parallel: self.max_parallel,
            notify: self.notify,
            source_hash: self.source_hash,
            // Reset caches on clone — repopulated via load_config or lazy fallback
            compiled_ignore_patterns: OnceLock::new(),
            compiled_file_patterns: OnceLock::new(),
        }
    }
}

/// Raw `runner:` value; resolved into [`ExecTarget`] during parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum RunnerMode {
    #[default]
    Docker,
    Local,
}

/// Configuration for local (host) execution when `runner: local`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    /// Shell used to run check commands (default: "bash")
    #[serde(default = "default_local_shell", deserialize_with = "strict::string")]
    pub shell: String,
    /// Environment variables for all local check commands
    #[serde(default, deserialize_with = "deserialize_env")]
    #[schemars(with = "EnvSchema")]
    pub env: HashMap<String, String>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            shell: default_local_shell(),
            env: HashMap::new(),
        }
    }
}

fn default_local_shell() -> String {
    "bash".to_string()
}

/// Docker configuration for running checks in containers.
///
/// Two modes, picked by `image`:
/// - compose (no `image`): a command runs in its compose service (`service`,
///   overridable per check / pre-command): `docker exec` into the service's
///   running container, else `docker compose run`
/// - plain image (`image` set): every command runs in `docker run <image>`
///   with `volume_mount` / `work_dir` / `user`; no compose calls
//
// On-disk shape (both modes' keys side by side); converted to the typed
// [`DockerConfig`] right after parsing, which rejects the other mode's keys.
#[derive(Deserialize, JsonSchema)]
#[serde(rename = "DockerConfig", deny_unknown_fields)]
#[schemars(extend(
    "if" = {"required": ["image"]},
    "then" = {
        "not": {"anyOf": [
            {"required": ["project_dir"]},
            {"required": ["service"]}
        ]}
    },
    "else" = {
        "required": ["project_dir"],
        "not": {"anyOf": [
            {"required": ["volume_mount"]},
            {"required": ["work_dir"]},
            {"required": ["user"]}
        ]}
    }
))]
pub(crate) struct RawDockerConfig {
    /// Compose mode (required without `image`): directory for `docker compose
    /// --project-directory`
    #[serde(default, deserialize_with = "strict::option")]
    project_dir: Option<String>,
    /// Compose mode: default service commands run in (default "app")
    #[serde(default, deserialize_with = "strict::some")]
    #[schemars(with = "String", extend("default" = DEFAULT_SERVICE))]
    service: Option<String>,
    /// Plain-image mode: every command runs in `docker run` of this image
    /// (e.g. "rust:latest"); no compose
    #[serde(default, deserialize_with = "strict::option")]
    image: Option<String>,
    /// Plain-image mode: repo mount for `docker run -v` (e.g. ".:/build";
    /// `${VAR}` expanded)
    #[serde(default, deserialize_with = "strict::option")]
    volume_mount: Option<String>,
    /// Plain-image mode: working directory inside the container (default "/app")
    #[serde(default, deserialize_with = "strict::option")]
    work_dir: Option<String>,
    /// Plain-image mode: `docker run --user` (e.g. "1000:1000"); "host" = uid:gid
    /// of the ci-tui process, so files checks write are owned like its own.
    /// Default: the image's user
    #[serde(default, deserialize_with = "strict::option")]
    user: Option<String>,
    /// Shell to use inside container (e.g., "bash" or "/bin/sh" for Alpine)
    #[serde(deserialize_with = "strict::string")]
    shell: String,
    /// Environment variables passed to every docker command
    #[serde(default, deserialize_with = "deserialize_env")]
    #[schemars(with = "EnvSchema")]
    env: HashMap<String, String>,
}

impl TryFrom<RawDockerConfig> for DockerConfig {
    type Error = String;

    /// Pick the mode by `image`; error on a key of the other mode (or a
    /// compose mode without `project_dir`)
    fn try_from(mut raw: RawDockerConfig) -> std::result::Result<Self, Self::Error> {
        let mode = match raw.image.take() {
            Some(image) => raw.image_mode(image)?,
            None => raw.compose_mode()?,
        };
        Ok(Self {
            mode,
            shell: raw.shell,
            env: raw.env,
        })
    }
}

impl RawDockerConfig {
    /// Plain-image mode of `image` (takes its keys); error on a compose key
    fn image_mode(&mut self, image: String) -> std::result::Result<DockerMode, String> {
        let compose_keys = [
            ("project_dir", &self.project_dir),
            ("service", &self.service),
        ];
        reject_set_keys(&compose_keys, |key| {
            format!(
                "`docker.{key}` is not allowed with `docker.image`: \
                 plain-image mode runs every command in that image, without compose"
            )
        })?;
        Ok(DockerMode::Image(ImageConfig {
            image,
            volume_mount: self.volume_mount.take(),
            work_dir: self.work_dir.take(),
            user: self.user.take(),
        }))
    }

    /// Compose mode (takes its keys); error on a plain-image key or without
    /// `project_dir`
    fn compose_mode(&mut self) -> std::result::Result<DockerMode, String> {
        let image_keys = [
            ("volume_mount", &self.volume_mount),
            ("work_dir", &self.work_dir),
            ("user", &self.user),
        ];
        reject_set_keys(&image_keys, |key| {
            format!(
                "`docker.{key}` needs `docker.image`: compose services take volumes, \
                 working_dir and user from the compose file"
            )
        })?;
        let project_dir = self.project_dir.take().ok_or(
            "`docker.project_dir` is required without `docker.image` (compose mode: \
             the directory `docker compose --project-directory` uses)",
        )?;
        Ok(DockerMode::Compose(ComposeConfig {
            project_dir,
            service: self
                .service
                .take()
                .unwrap_or_else(|| DEFAULT_SERVICE.to_string()),
        }))
    }
}

/// `error(key)` for the first set `docker.<key>` of `keys` (wrong-mode keys)
fn reject_set_keys(
    keys: &[(&str, &Option<String>)],
    error: impl Fn(&str) -> String,
) -> std::result::Result<(), String> {
    match keys.iter().find(|(_, value)| value.is_some()) {
        Some((key, _)) => Err(error(key)),
        None => Ok(()),
    }
}

/// Docker settings of `runner: docker` (from [`RawDockerConfig`]): the mode
/// plus what both modes share.
///
/// Design: the mode is an enum chosen once at parse time instead of
/// `Option` fields of both modes side by side, so wrong-mode keys are
/// rejected in one place ([`TryFrom<RawDockerConfig>`]) and every consumer
/// `match`es the mode (see [`crate::runner::resolve_service`]).
#[derive(Debug, Clone)]
pub struct DockerConfig {
    /// Compose services or a plain image
    pub mode: DockerMode,
    /// Shell to use inside container (e.g., "bash" or "/bin/sh" for Alpine)
    pub shell: String,
    /// Environment variables passed to every docker command
    pub env: HashMap<String, String>,
}

/// How docker-mode commands get a container
#[derive(Debug, Clone)]
pub enum DockerMode {
    /// Compose services (`docker exec` / `docker compose run`)
    Compose(ComposeConfig),
    /// `docker run` of one image (`docker.image`)
    Image(ImageConfig),
}

/// Compose mode (no `docker.image`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeConfig {
    /// Directory for `docker compose --project-directory`
    pub project_dir: String,
    /// Service a command without its own `service` runs in (default "app");
    /// applied by [`crate::runner::resolve_service`]
    pub service: String,
}

#[cfg(test)]
impl DockerConfig {
    /// Compose mode of `project_dir` / `service`, `bash`, no env
    pub(crate) fn compose_for_test(project_dir: &str, service: &str) -> Self {
        Self {
            mode: DockerMode::Compose(ComposeConfig {
                project_dir: project_dir.to_string(),
                service: service.to_string(),
            }),
            shell: "bash".to_string(),
            env: HashMap::new(),
        }
    }
}

impl ComposeConfig {
    /// Service a command runs in: its own `service`, else `docker.service`
    pub fn service_for<'a>(&'a self, service: Option<&'a str>) -> &'a str {
        service.unwrap_or(&self.service)
    }
}

/// Plain-image mode (`docker.image`): every command is a `docker run`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageConfig {
    /// Image every command runs in (e.g. "rust:latest")
    pub image: String,
    /// Repo mount for `docker run -v` (`${VAR}` expanded)
    pub volume_mount: Option<String>,
    /// Working directory inside the container (default "/app")
    pub work_dir: Option<String>,
    /// `docker run --user`; "host" = uid:gid of the ci-tui process
    pub user: Option<String>,
}

impl ImageConfig {
    /// `volume_mount` as `docker run -v` gets it (one argument): `${VAR}`s
    /// expanded ([`expand_env_vars`]), nothing else; None if unset
    pub fn expanded_mount(&self) -> Option<String> {
        self.volume_mount.as_deref().map(expand_env_vars)
    }

    /// `docker run --user` value: `user`, "host" resolved to this process's
    /// `uid:gid`; None if unset (image's user)
    pub fn run_user(&self) -> Option<String> {
        self.user.as_deref().map(|user| match user {
            "host" => crate::utils::docker::host_user(),
            spec => spec.to_owned(),
        })
    }

    /// Get the working directory inside container
    /// Returns work_dir if set, otherwise "/app"
    pub fn working_dir(&self) -> &str {
        self.work_dir.as_deref().unwrap_or("/app")
    }

    /// Unset or empty `${VAR}`s of the `volume_mount` sections (`src:dst:opts`)
    /// they leave empty, each once, in order of first use. `docker run`
    /// rejects an empty section (`invalid spec: :/app`) before any command
    /// starts; a blank var next to text (`/app${OPTS}`) is harmless.
    pub fn blank_mount_vars(&self) -> Vec<BlankVar> {
        let mount = self.volume_mount.as_deref().unwrap_or_default();
        unique_vars(mount.split(':').flat_map(emptying_vars))
    }

    /// `${VAR}`s of `volume_mount` set to a value that is not valid UTF-8,
    /// each once, in order of first use: commands are text, so
    /// [`Self::expanded_mount`] would mount a different (lossy) path.
    pub fn non_utf8_mount_vars(&self) -> Vec<String> {
        let mount = self.volume_mount.as_deref().unwrap_or_default();
        let mut names: Vec<String> = env_var_re()
            .captures_iter(mount)
            .map(|cap| cap[1].to_string())
            .filter(|name| std::env::var_os(name).is_some_and(|v| v.to_str().is_none()))
            .collect();
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(name.clone()));
        names
    }
}

/// `vars` without repeats, in order of first appearance
fn unique_vars(vars: impl Iterator<Item = BlankVar>) -> Vec<BlankVar> {
    let mut seen: Vec<BlankVar> = Vec::new();
    for var in vars {
        if !seen.contains(&var) {
            seen.push(var);
        }
    }
    seen
}

/// A `${NAME}` reference whose value is missing
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlankVar {
    /// Not in the environment
    Unset(String),
    /// Set to the empty string
    Empty(String),
}

impl BlankVar {
    /// Variable name (without `${}`)
    pub fn name(&self) -> &str {
        match self {
            Self::Unset(name) | Self::Empty(name) => name,
        }
    }

    /// What is wrong with it: "not set" / "empty"
    pub fn problem(&self) -> &'static str {
        match self {
            Self::Unset(_) => "not set",
            Self::Empty(_) => "empty",
        }
    }
}

/// Default compose service (`docker.service` unset)
const DEFAULT_SERVICE: &str = "app";

/// `${NAME}` references [`expand_env_vars`] expands. Names only: other shell
/// syntax (`${VAR:-default}`, `$VAR`) stays literal, as the value reaches
/// `docker run` quoted (#313).
fn env_var_re() -> &'static Regex {
    static ENV_VAR_RE: OnceLock<Regex> = OnceLock::new();
    ENV_VAR_RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("static regex"))
}

/// The unset / empty `${NAME}`s of `section` (in order, repeats kept) when
/// they leave it empty: no other text and no set var. Else none. An unset
/// one [`expand_env_vars`] expands to nothing, so it counts as blank too.
fn emptying_vars(section: &str) -> Vec<BlankVar> {
    let mut blank = Vec::new();
    // Each `${NAME}` classified once: blank → recorded and removed, set → kept
    let rest = env_var_re().replace_all(section, |cap: &regex::Captures| {
        let name = cap[1].to_string();
        match std::env::var_os(&name) {
            None => blank.push(BlankVar::Unset(name)),
            Some(value) if value.is_empty() => blank.push(BlankVar::Empty(name)),
            Some(_) => return cap[0].to_string(),
        }
        String::new()
    });
    match rest.is_empty() {
        true => blank,
        false => Vec::new(),
    }
}

/// `input` with each `${NAME}` replaced by its env value in one pass (a
/// value holding `${OTHER}` stays as is). Unset → empty, what the host
/// shell made of it before the value was quoted (#313); a non-UTF-8 value
/// is converted lossily (commands are strings; preflight rejects one in
/// `volume_mount` first, [`ImageConfig::non_utf8_mount_vars`]).
fn expand_env_vars(input: &str) -> String {
    env_var_re()
        .replace_all(input, |cap: &regex::Captures| {
            std::env::var_os(&cap[1])
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .into_owned()
}

/// Git configuration for change detection.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    #[serde(deserialize_with = "strict::string")]
    pub base_branch: String,
    #[serde(deserialize_with = "strict::string")]
    pub fallback_branch: String,
}

/// Configuration for an execution group
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// Optional display name for the group (uses key name if not set)
    #[serde(default, deserialize_with = "strict::option")]
    pub name: Option<String>,
    /// Run checks in this group in parallel
    #[serde(default)]
    pub parallel: bool,
    /// Stop the run when a check of this group that ran fails as an error
    /// (not `allow_failure`, not cancelled): the group finishes, later
    /// groups' checks fail as not run. Full runs only, not single re-runs.
    #[serde(default)]
    pub stop_on_failure: bool,
    /// Commands to run before checks in this group (e.g., DB init)
    #[serde(default)]
    pub pre_commands: Vec<PreCommand>,
    /// Max checks running at once when `parallel: true` (>= 1; capped by the
    /// top-level `max_parallel` / `--jobs`)
    #[serde(default)]
    pub max_parallel: Option<NonZeroUsize>,
    /// Checks in this group (key is check ID)
    pub checks: IndexMap<String, CheckDefinition>,
}

/// Definition of a single CI check.
///
/// Contains the command to run, optional fix command, triggers for when
/// to run, and other configuration options.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckDefinition {
    #[serde(deserialize_with = "strict::string")]
    pub name: String,
    #[serde(deserialize_with = "strict::string")]
    pub command: String,
    /// Compose service to run this check in (default `docker.service`; not
    /// allowed with `docker.image` or `runner: local`)
    #[serde(default, deserialize_with = "strict::option")]
    pub service: Option<String>,
    #[serde(default, deserialize_with = "strict::option")]
    pub fix_command: Option<String>,
    #[serde(default)]
    pub triggers: Option<CheckTriggers>,
    /// If true, the check never runs automatically (nor in `--simple`):
    /// whatever its triggers match, it waits for a manual trigger (`t` in
    /// the TUI), which runs the full command (`{files}` empty)
    #[serde(default)]
    pub on_demand: bool,
    /// If true, a failure or timeout of this check is a warning: shown in
    /// yellow, counted apart, and does not fail the run or the exit code
    #[serde(default)]
    pub allow_failure: bool,
    /// Additional environment variables for the check and its fix_command (merged with global env)
    #[serde(default, deserialize_with = "deserialize_env")]
    #[schemars(with = "EnvSchema")]
    pub env: std::collections::HashMap<String, String>,
    /// Max runtime (`30s`, `10m`, `1h`); on expiry the process is killed and the
    /// check reports `TimedOut`. `None` = unbounded. Top-level `timeout:` fills it.
    #[serde(default, deserialize_with = "deserialize_timeout")]
    #[schemars(schema_with = "timeout_schema", description = TIMEOUT_DESCRIPTION)]
    pub timeout: Option<Duration>,
    /// Regex marking error lines in a failed check's output (TUI highlights
    /// them and opens the check scrolled to the first). Unset = built-in
    /// default (error:, Error[code]:, ERROR, FAIL, FAILED, panicked,
    /// Traceback, *Exception followed by `:`/space/end of line).
    #[serde(default, deserialize_with = "deserialize_error_pattern")]
    #[schemars(with = "Option<String>")]
    pub error_pattern: Option<Regex>,
}

/// Triggers that determine when a check should run.
#[derive(Debug, Clone, Deserialize, Default, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckTriggers {
    #[serde(default, deserialize_with = "strict::option")]
    pub file_pattern: Option<String>,
    #[serde(default)]
    pub test_discovery: Option<TestDiscoveryConfig>,
    /// Inline regex every `{files}` path must match: file_pattern matches and
    /// discovered tests that don't are dropped (e.g. `Test\.php$` keeps test
    /// fixtures away from the test runner). All dropped: no-tests fallback
    /// (full command without `{files}` / skip). Needs `file_pattern` or
    /// `test_discovery`.
    #[serde(default, deserialize_with = "deserialize_files_filter")]
    #[schemars(with = "Option<String>")]
    pub files_filter: Option<Regex>,
}

impl CheckTriggers {
    /// `files_filter` without `file_pattern` / `test_discovery` to filter
    fn files_filter_alone(&self) -> bool {
        self.files_filter.is_some() && self.file_pattern.is_none() && self.test_discovery.is_none()
    }
}

/// Inline test discovery configuration for a check
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestDiscoveryConfig {
    /// Source file pattern key that triggers discovery (references file_patterns)
    #[serde(deserialize_with = "strict::string")]
    pub source_pattern: String,
    /// Strategies to find related tests
    pub strategies: Vec<TestDiscoveryStrategy>,
}

/// Strategy for discovering related test files
//
// The schema is derived from this enum (tagged by `type`); loading goes
// through [`RawStrategy`].
#[derive(Debug, Clone, JsonSchema)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum TestDiscoveryStrategy {
    /// Map source paths to test paths by pattern
    #[serde(rename = "path_mapping")]
    PathMapping { rules: Vec<PathMappingRule> },
    /// Search test files for content matching a pattern
    #[serde(rename = "grep_search")]
    GrepSearch {
        /// Directories to search in
        search_dirs: Vec<String>,
        /// Rust regex matched per line (`^` / `$` per line), with placeholders
        /// {basename}, {filename}, {extension}, {dirname}, {path}; each value is
        /// inserted as an escaped literal group `(?-x:...)`. Validated at load.
        pattern: String,
    },
}

impl<'de> Deserialize<'de> for TestDiscoveryStrategy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(StrategyVisitor)
    }
}

/// Reads a strategy's mapping as a [`RawStrategy`] and checks it by `type`,
/// all inside the visit: serde_yaml puts the strategy's path and line
/// (`strategies[1]`) only on errors raised there
struct StrategyVisitor;

impl<'de> serde::de::Visitor<'de> for StrategyVisitor {
    type Value = TestDiscoveryStrategy;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a test discovery strategy")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        let map = serde::de::value::MapAccessDeserializer::new(map);
        RawStrategy::deserialize(map)?.into_strategy()
    }
}

impl RawStrategy {
    /// The strategy `type` names; error on a key of the other type or a
    /// missing one (serde's wording, as the derived enum had)
    fn into_strategy<E: serde::de::Error>(self) -> Result<TestDiscoveryStrategy, E> {
        match self.kind {
            StrategyKind::PathMapping => {
                let stray = [
                    ("search_dirs", self.search_dirs.is_some()),
                    ("pattern", self.pattern.is_some()),
                ];
                reject_stray(&stray, &["type", "rules"])?;
                Ok(TestDiscoveryStrategy::PathMapping {
                    rules: required(self.rules, "rules")?,
                })
            }
            StrategyKind::GrepSearch => {
                let stray = [("rules", self.rules.is_some())];
                reject_stray(&stray, &["type", "search_dirs", "pattern"])?;
                Ok(TestDiscoveryStrategy::GrepSearch {
                    search_dirs: required(self.search_dirs, "search_dirs")?,
                    pattern: required(self.pattern, "pattern")?,
                })
            }
        }
    }
}

/// Unknown-field error for the first of `keys` that is set
fn reject_stray<E: serde::de::Error>(
    keys: &[(&'static str, bool)],
    allowed: &'static [&'static str],
) -> Result<(), E> {
    match keys.iter().find(|(_, set)| *set) {
        Some((key, _)) => Err(E::unknown_field(key, allowed)),
        None => Ok(()),
    }
}

/// `value`, or a missing-field error for `field`
fn required<T, E: serde::de::Error>(value: Option<T>, field: &'static str) -> Result<T, E> {
    value.ok_or_else(|| E::missing_field(field))
}

/// On-disk shape of a [`TestDiscoveryStrategy`]: every key of both types,
/// checked against `type` after parsing. A plain struct, so serde_yaml keeps
/// the path and line of an error inside it (`strategies[1].rules[0].tests[1]`)
//
// Alternative: derive `Deserialize` on the tagged enum; rejected, serde
// buffers an internally tagged enum, so errors inside lose their location
// (serde_yaml reports the `strategies` list, or the first strategy's line).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStrategy {
    #[serde(rename = "type")]
    kind: StrategyKind,
    #[serde(default)]
    rules: Option<Vec<PathMappingRule>>,
    #[serde(default, deserialize_with = "some_strings")]
    search_dirs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "strict::some")]
    pattern: Option<String>,
}

/// `type:` of a [`RawStrategy`]
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StrategyKind {
    PathMapping,
    GrepSearch,
}

/// [`strict::vec`] for a key that may be left out
fn some_strings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    strict::vec(deserializer).map(Some)
}

/// Rule for mapping source paths to test paths
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathMappingRule {
    /// Source file pattern with {path} placeholder (e.g., "src/{path}.php")
    #[serde(deserialize_with = "strict::string")]
    pub source: String,
    /// Test file patterns with {path} placeholder (e.g., "tests/{path}Test.php")
    #[serde(deserialize_with = "strict::vec")]
    pub tests: Vec<String>,
}

/// A command to run before checks in a group (e.g., database initialization).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreCommand {
    /// Display name for the command
    #[serde(deserialize_with = "strict::string")]
    pub name: String,
    /// The command to execute
    #[serde(deserialize_with = "strict::string")]
    pub command: String,
    /// Compose service to run in (default `docker.service`; not allowed with
    /// `docker.image` or `runner: local`)
    #[serde(default, deserialize_with = "strict::option")]
    pub service: Option<String>,
    /// If true, run command directly on the host (`sh -c`) instead of inside
    /// Docker, with `docker.env` and this pre-command's `env`. No effect with
    /// `runner: local` (load warning)
    #[serde(default)]
    pub host: bool,
    /// Additional environment variables for this command (merged with global env)
    #[serde(default, deserialize_with = "deserialize_env")]
    #[schemars(with = "EnvSchema")]
    pub env: std::collections::HashMap<String, String>,
    /// Max runtime; expiry fails the pre-command (handled per `on_failure`).
    /// `None` = unbounded.
    #[serde(default, deserialize_with = "deserialize_timeout")]
    #[schemars(schema_with = "timeout_schema", description = TIMEOUT_DESCRIPTION)]
    pub timeout: Option<Duration>,
    /// What a failure or timeout does: `abort` (default) stops the run,
    /// `skip_group` skips the rest of this group, `continue` ignores it
    #[serde(default)]
    pub on_failure: OnFailure,
}

/// What a failed (or timed-out) pre-command does to the run
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    /// Stop the run: the group's remaining pre-commands and checks and all
    /// later groups do not run
    #[default]
    Abort,
    /// Skip the group: its remaining pre-commands and checks do not run;
    /// later groups run normally
    SkipGroup,
    /// Ignore the failure: the group's next pre-commands and checks run as
    /// if it passed
    Continue,
}

/// Config schema version this build understands.
pub const SUPPORTED_VERSION: u32 = 2;

/// Compile every entry in `file_patterns` into a Regex, erroring on the first invalid pattern.
fn compile_file_patterns(
    patterns: &HashMap<String, FilePattern>,
) -> Result<HashMap<String, Regex>> {
    patterns
        .iter()
        .map(|(key, fp)| {
            let re = Regex::new(&fp.pattern).with_context(|| {
                format!("invalid regex for file_patterns.{key}: '{}'", fp.pattern)
            })?;
            Ok((key.clone(), re))
        })
        .collect()
}

fn compile_ignore_patterns(patterns: &[String]) -> Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|p| Regex::new(p).with_context(|| format!("invalid regex in ignore_patterns: '{p}'")))
        .collect()
}

/// `grep_search` patterns of `check`'s test discovery, with their strategy index
fn grep_patterns(check: &CheckDefinition) -> impl Iterator<Item = (usize, &str)> {
    let discovery = check
        .triggers
        .iter()
        .filter_map(|t| t.test_discovery.as_ref());
    discovery
        .flat_map(|d| d.strategies.iter().enumerate())
        .filter_map(|(i, strategy)| match strategy {
            TestDiscoveryStrategy::GrepSearch { pattern, .. } => Some((i, pattern.as_str())),
            TestDiscoveryStrategy::PathMapping { .. } => None,
        })
}

/// First pattern key referenced by `triggers` that is missing from `patterns`,
/// as `(field, key)`.
fn dangling_pattern_ref<'a>(
    triggers: &'a CheckTriggers,
    patterns: &HashMap<String, FilePattern>,
) -> Option<(&'static str, &'a str)> {
    let discovery = triggers
        .test_discovery
        .as_ref()
        .map(|d| d.source_pattern.as_str());
    [
        ("file_pattern", triggers.file_pattern.as_deref()),
        ("test_discovery.source_pattern", discovery),
    ]
    .into_iter()
    .find_map(|(field, key)| {
        key.filter(|k| !patterns.contains_key(*k))
            .map(|k| (field, k))
    })
}

/// Error if a check or pre-command sets `service`, which `mode` (`runner:
/// local`, `docker.image`) does not allow: services only exist in compose mode.
fn reject_services(
    checks: &IndexMap<String, GroupConfig>,
    mode: &str,
) -> std::result::Result<(), String> {
    for (g, group) in checks {
        if let Some(i) = group.pre_commands.iter().position(|p| p.service.is_some()) {
            return Err(format!(
                "`{g}.pre_commands[{i}]` sets `service`, which is not allowed with {mode}"
            ));
        }
        if let Some((c, _)) = group
            .checks
            .iter()
            .find(|(_, check)| check.service.is_some())
        {
            return Err(format!(
                "`{g}.{c}` sets `service`, which is not allowed with {mode}"
            ));
        }
    }
    Ok(())
}

/// Warning for pre-command `i` of group `g` setting `host: true` under
/// `runner: local`, see [`CiConfig::host_pre_command_warnings`]
fn host_ignored_warning(g: &str, i: usize) -> String {
    format!("`{g}.pre_commands[{i}]` sets `host: true`, which has no effect with `runner: local`")
}

/// Error unless `version` is [`SUPPORTED_VERSION`]
fn check_version(version: u32) -> std::result::Result<(), String> {
    if version == SUPPORTED_VERSION {
        Ok(())
    } else {
        Err(format!(
            "unsupported config version {version} (expected {SUPPORTED_VERSION})"
        ))
    }
}

/// Personal overrides file, read from the config file's directory
/// (gitignored by the user); see [`LocalOverrides`]
pub const LOCAL_CONFIG_FILE: &str = "ci-tui.local.yaml";

/// Allowed shape of [`LOCAL_CONFIG_FILE`]: personal settings only, same
/// paths as in the config. The [`applicable_overrides`] are applied onto the
/// config parsed from its text as written ([`Self::apply_to`]); their YAML
/// merged into the config's ([`validate_merged`]) is parsed only so the mode
/// rules of `RawDockerConfig` still apply. `notify` is set on the config.
/// String values here (`docker.service`, env values) are [`strict`] like
/// the config's: these types are outside the schema, so the schema-walk test
/// does not see them; `non_string_values_rejected_naming_local_file` covers
/// each one.
//
// Alternative: use the config parsed from the merged YAML; rejected, the
// merge goes through a `Value`, which rewrites plain scalars of the config
// (`1.10` → `1.1`, #311).
#[derive(Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    docker: Option<DockerOverrides>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<EnvOverrides>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_parallel: Option<NonZeroUsize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notify: Option<bool>,
}

impl LocalOverrides {
    /// Apply onto `config`: `max_parallel`, and its runner's section,
    /// `docker.service` / `docker.env` or `local.env` (env: local wins per
    /// key). The other runner's section is ignored, as in the config.
    fn apply_to(&self, config: &mut CiConfig) {
        config.max_parallel = self.max_parallel.or(config.max_parallel);
        match &mut config.runner {
            ExecTarget::Docker(docker) => self.docker.iter().for_each(|d| d.apply_to(docker)),
            ExecTarget::Local(local) => {
                let env = self.local.as_ref().and_then(|l| l.env.as_ref());
                local.env.extend(env.into_iter().flatten().map(clone_entry));
            }
        }
    }
}

/// Owned copy of an env entry
fn clone_entry((key, value): (&String, &String)) -> (String, String) {
    (key.clone(), value.clone())
}

/// `docker:` keys of [`LocalOverrides`]
#[derive(PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DockerOverrides {
    #[serde(
        default,
        deserialize_with = "strict::option",
        skip_serializing_if = "Option::is_none"
    )]
    service: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_env_override",
        skip_serializing_if = "Option::is_none"
    )]
    env: Option<IndexMap<String, String>>,
}

impl DockerOverrides {
    /// Apply onto `docker`; `service` only in compose mode (with
    /// `docker.image` it is rejected by [`validate_merged`])
    fn apply_to(&self, docker: &mut DockerConfig) {
        if let (Some(service), DockerMode::Compose(compose)) = (&self.service, &mut docker.mode) {
            compose.service.clone_from(service);
        }
        docker
            .env
            .extend(self.env.iter().flatten().map(clone_entry));
    }
}

/// `local:` keys of [`LocalOverrides`]
#[derive(PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EnvOverrides {
    #[serde(
        default,
        deserialize_with = "deserialize_env_override",
        skip_serializing_if = "Option::is_none"
    )]
    env: Option<IndexMap<String, String>>,
}

/// [`LocalOverrides`] at `path`; `None` if the file is missing or empty
fn read_overrides(path: &Path) -> Result<Option<LocalOverrides>> {
    let content = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        content => content
            .with_context(|| format!("Failed to read local config file: {}", path.display()))?,
    };
    let overrides: Option<LocalOverrides> = parse_unique(&content).with_context(|| {
        format!(
            "Invalid local config file: {} (allowed: docker.service, docker.env, \
                 local.env, max_parallel, notify)",
            path.display()
        )
    })?;
    Ok(overrides)
}

/// `content` parsed as `T`, with duplicate mapping keys anywhere rejected
/// (`T`'s maps would keep the last entry). The duplicates come from a
/// [`serde_yaml::Value`] parse, whose `Mapping` rejects them (error: the
/// map's path, the key and the line where that map starts); the value is
/// then dropped, so `T` still comes from the text as written.
//
// Alternative: build `T` from that value; rejected, the round trip rewrites
// plain-scalar map keys (`1.10:` → `1.1`, #311; values are strings, see
// [`strict`], so they keep their text). Duplicate keys stay one whole-document
// check here rather than a `deserialize_with` per map (`checks`,
// `file_patterns`, each `env`): nothing would flag a new map missing it.
// String values do use per-field `strict` helpers; the schema-walk test
// guards those.
fn parse_unique<T: serde::de::DeserializeOwned>(content: &str) -> Result<T> {
    let parsed = serde_yaml::from_str(content)?;
    serde_yaml::from_str::<serde_yaml::Value>(content)?;
    Ok(parsed)
}

/// Merge `local` into `base`: mappings key by key (`env` maps: local wins
/// per key), other values replaced
fn merge_yaml(base: &mut serde_yaml::Value, local: serde_yaml::Value) {
    use serde_yaml::Value;
    match (base, local) {
        (Value::Mapping(base), Value::Mapping(local)) => {
            for (key, value) in local {
                merge_yaml(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, local) => *base = local,
    }
}

/// The part of `local` that changes the config parsed from `content`: all
/// but the UI-only `notify`, `docker` overrides only when there is a
/// `docker:` section for them to adjust (a `runner: local` config may have
/// none). Also what the cache hash covers of `local`.
fn applicable_overrides(content: &str, local: LocalOverrides) -> Result<LocalOverrides> {
    let base: serde_yaml::Value = serde_yaml::from_str(content)?;
    Ok(LocalOverrides {
        docker: local.docker.filter(|_| base.get("docker").is_some()),
        notify: None,
        ..local
    })
}

/// Check that `content` merged with `overrides` parses (the mode rules,
/// e.g. `docker.service` with `docker.image`); the result is dropped, see
/// [`LocalOverrides`]. Parsed from the text, not the value: `from_value`
/// rejects plain-scalar map keys like a check id `1:`.
fn validate_merged(content: &str, overrides: &LocalOverrides) -> Result<()> {
    let mut merged: serde_yaml::Value = serde_yaml::from_str(content)?;
    merge_yaml(&mut merged, serde_yaml::to_value(overrides)?);
    serde_yaml::from_str::<CiConfig>(&serde_yaml::to_string(&merged)?)?;
    Ok(())
}

/// Load configuration from a YAML file, merged with the
/// [`LOCAL_CONFIG_FILE`] next to it if present.
///
/// # Errors
///
/// Returns an error if either file cannot be read, parsed, or contains invalid regexes.
pub fn load_config(path: &Path) -> Result<CiConfig> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))
        .map_err(ConfigError)?;

    // Parsed alone first: its errors keep their line numbers
    let mut config: CiConfig = parse_unique(&content)
        .with_context(|| format!("Failed to parse config file: {}", path.display()))
        .map_err(ConfigError)?;
    let local_path = path.with_file_name(LOCAL_CONFIG_FILE);
    let local = read_overrides(&local_path)
        .map_err(ConfigError)?
        .unwrap_or_default();
    let notify = local.notify;
    let overrides = applicable_overrides(&content, local).map_err(ConfigError)?;
    // Only when something applies: a file with nothing applicable hashes
    // like none
    if overrides != LocalOverrides::default() {
        validate_merged(&content, &overrides)
            .with_context(|| {
                format!(
                    "Failed to parse config file: {} with overrides from {}",
                    path.display(),
                    local_path.display()
                )
            })
            .map_err(ConfigError)?;
        overrides.apply_to(&mut config);
    }
    config.notify = notify.unwrap_or(config.notify);
    config
        .validate_and_compile()
        .with_context(|| format!("Invalid config file: {}", path.display()))
        .map_err(ConfigError)?;
    config.source_hash = source_hash(&content, &overrides).map_err(ConfigError)?;
    Ok(config)
}

/// Result cache key input for the config: [`cache_text`] of the config
/// file plus the YAML of the [`applicable_overrides`] (unset keys are left
/// out, so a file setting none of them hashes like no file).
//
// Alternative: hash the merged YAML re-serialized from a `Value`; rejected,
// it normalizes plain scalars (`1.10` and `1.1` hashed alike, #312).
fn source_hash(content: &str, overrides: &LocalOverrides) -> Result<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let local = serde_yaml::to_string(overrides)?;
    let mut hasher = DefaultHasher::new();
    (&*cache_text(content), &local).hash(&mut hasher);
    Ok(hasher.finish())
}

/// Config text the result cache key covers: `content` as written, without
/// its top-level `notify:` entry (UI-only: toggling it keeps cached passes),
/// so any other edit counts, a comment or formatting one too. The entry is
/// cut by line ([`without_notify_lines`]), then checked: the rest must
/// parse as the config minus `notify`. If not (flow style, an odd layout,
/// anchors), the full text counts.
fn cache_text(content: &str) -> Cow<'_, str> {
    let stripped = without_notify_lines(content);
    if stripped.len() == content.len() || !only_notify_removed(content, &stripped) {
        return Cow::Borrowed(content);
    }
    Cow::Owned(stripped)
}

/// `content` without its top-level `notify` entries: the key line
/// ([`is_notify_key`]) and the indented lines after it. Blank and comment
/// lines inside an entry are kept (a comment edit counts); any other line
/// ends it.
fn without_notify_lines(content: &str) -> String {
    let mut in_notify = false;
    let mut kept = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let blank_or_comment = trimmed.is_empty() || trimmed.starts_with('#');
        if is_notify_key(line) {
            in_notify = true;
        } else if blank_or_comment {
            kept.push_str(line);
        } else if !(in_notify && line.starts_with(' ')) {
            in_notify = false;
            kept.push_str(line);
        }
    }
    kept
}

/// Whether `line` starts a top-level `notify` entry: the key at column 0,
/// plain or quoted, optional spaces, then `:` and a space or the line end
fn is_notify_key(line: &str) -> bool {
    ["notify", "\"notify\"", "'notify'"].iter().any(|key| {
        line.strip_prefix(key)
            .and_then(|rest| rest.trim_start_matches(' ').strip_prefix(':'))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

/// Whether `stripped` parses as the mapping `content` parses to, minus
/// `notify`
fn only_notify_removed(content: &str, stripped: &str) -> bool {
    use serde_yaml::Value;
    let parse = |text| serde_yaml::from_str::<Value>(text).ok();
    match (parse(content), parse(stripped)) {
        (Some(Value::Mapping(mut original)), Some(Value::Mapping(stripped))) => {
            original.shift_remove("notify");
            original == stripped
        }
        _ => false,
    }
}

impl CiConfig {
    /// Create a new CiConfig (primarily for tests)
    ///
    /// This constructor allows creating CiConfig instances programmatically
    /// without going through YAML deserialization.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        version: u32,
        docker: DockerConfig,
        git: GitConfig,
        file_patterns: HashMap<String, FilePattern>,
        checks: IndexMap<String, GroupConfig>,
        ignore_patterns: Vec<String>,
    ) -> Self {
        Self {
            version,
            runner: ExecTarget::Docker(docker),
            git,
            file_patterns,
            checks,
            ignore_patterns,
            max_output_lines: DEFAULT_MAX_OUTPUT_LINES,
            max_parallel: None,
            notify: false,
            source_hash: 0,
            compiled_ignore_patterns: OnceLock::new(),
            compiled_file_patterns: OnceLock::new(),
        }
    }

    /// Docker config; `None` in local mode.
    pub fn docker(&self) -> Option<&DockerConfig> {
        match &self.runner {
            ExecTarget::Docker(docker) => Some(docker),
            ExecTarget::Local(_) => None,
        }
    }

    /// One non-fatal warning per pre-command setting `host: true` under
    /// `runner: local`, where every command already runs on the host
    /// (`local.shell` + `local.env`), so `host` has no effect; none in
    /// docker mode. `main` takes them before `--only` / `--group` narrowing.
    pub fn host_pre_command_warnings(&self) -> Vec<String> {
        if self.docker().is_some() {
            return Vec::new();
        }
        let warnings = self.groups().flat_map(|(g, group)| {
            group
                .pre_commands
                .iter()
                .enumerate()
                .filter(|(_, p)| p.host)
                .map(move |(i, _)| host_ignored_warning(g, i))
        });
        warnings.collect()
    }

    /// Check the schema version, then compile and cache every regex in
    /// `file_patterns` and `ignore_patterns`.
    ///
    /// Called from [`load_config`] so that invalid regexes surface at startup instead
    /// of being silently dropped on first use.
    ///
    /// First call wins: the `OnceLock::set` results are deliberately discarded, so a
    /// second call never replaces already-cached patterns (even if `file_patterns`
    /// was mutated in between). Call at most once per config instance.
    pub fn validate_and_compile(&self) -> Result<()> {
        check_version(self.version).map_err(anyhow::Error::msg)?;
        // Docker section and mode keys are checked at parse time (RawCiConfig)
        self.check_services().map_err(anyhow::Error::msg)?;
        if let ExecTarget::Local(local) = &self.runner {
            ensure!(
                !local.shell.trim().is_empty(),
                "`local.shell` must not be empty when runner is `local`"
            );
        }
        self.check_pattern_references()?;
        self.check_files_filter_scope()?;
        self.check_unique_ids()?;
        self.check_discovery_patterns()?;
        let _ = self
            .compiled_file_patterns
            .set(compile_file_patterns(&self.file_patterns)?);
        let _ = self
            .compiled_ignore_patterns
            .set(compile_ignore_patterns(&self.ignore_patterns)?);
        Ok(())
    }

    /// Check / pre-command `service` only in compose mode (services exist
    /// there only)
    fn check_services(&self) -> std::result::Result<(), String> {
        let mode = match &self.runner {
            ExecTarget::Docker(DockerConfig {
                mode: DockerMode::Compose(_),
                ..
            }) => return Ok(()),
            ExecTarget::Docker(_) => "`docker.image` (every command runs in that image)",
            ExecTarget::Local(_) => "`runner: local`",
        };
        reject_services(&self.checks, mode)
    }

    /// Every `triggers.file_pattern` / `test_discovery.source_pattern` must name a
    /// key in `file_patterns`; otherwise the check would be silently skipped.
    fn check_pattern_references(&self) -> Result<()> {
        let dangling = self.iter_checks().find_map(|(g, c, check)| {
            let (field, key) = dangling_pattern_ref(check.triggers.as_ref()?, &self.file_patterns)?;
            Some(format!(
                "checks.{g}.checks.{c}.triggers.{field}: unknown file pattern '{key}'"
            ))
        });
        match dangling {
            Some(msg) => bail!(msg),
            None => Ok(()),
        }
    }

    /// Every `grep_search` pattern must compile with its placeholders filled
    /// ([`crate::test_discovery::validate_pattern`]): a typo fails the load
    /// instead of warning on every run.
    fn check_discovery_patterns(&self) -> Result<()> {
        let invalid = self
            .iter_checks()
            .flat_map(|(g, c, check)| grep_patterns(check).map(move |(i, p)| (g, c, i, p)))
            .find_map(|(g, c, i, pattern)| {
                let cause = crate::test_discovery::validate_pattern(pattern).err()?;
                Some(format!(
                    "checks.{g}.checks.{c}.triggers.test_discovery.strategies[{i}].pattern: invalid regex '{pattern}': {cause}"
                ))
            });
        match invalid {
            Some(msg) => bail!(msg),
            None => Ok(()),
        }
    }

    /// `files_filter` filters `file_pattern` / `test_discovery` files: alone it
    /// would silently drop the check (empty triggers block).
    fn check_files_filter_scope(&self) -> Result<()> {
        let orphan = self.iter_checks().find(|(_, _, check)| {
            (check.triggers.as_ref()).is_some_and(CheckTriggers::files_filter_alone)
        });
        match orphan {
            Some((g, c, _)) => bail!(
                "checks.{g}.checks.{c}.triggers.files_filter: needs `file_pattern` or `test_discovery` (it filters their files)"
            ),
            None => Ok(()),
        }
    }

    /// Check ids must be unique across groups: results, `--only` and the
    /// result cache are keyed by id alone.
    fn check_unique_ids(&self) -> Result<()> {
        let mut groups: HashMap<&str, &str> = HashMap::new();
        let duplicate = self
            .iter_checks()
            .find_map(|(g, c, _)| Some((c, groups.insert(c, g)?, g)));
        match duplicate {
            Some((c, first, g)) => {
                bail!("check id `{c}` is defined in groups `{first}` and `{g}`: ids must be unique")
            }
            None => Ok(()),
        }
    }

    /// Get the raw regex string for a file pattern key
    pub fn get_file_pattern(&self, key: &str) -> Option<&str> {
        self.file_patterns.get(key).map(|fp| fp.pattern.as_str())
    }

    /// Get the compiled regex for a file pattern key.
    ///
    /// Uses the eagerly populated cache from `load_config`. For configs built via
    /// `CiConfig::new` or cloned (caches reset on clone), lazily compiles on first
    /// access and PANICS on an invalid pattern — production configs are validated
    /// at load time, so a panic here indicates a broken test fixture.
    pub fn get_compiled_file_pattern(&self, key: &str) -> Option<&Regex> {
        let map = self.compiled_file_patterns.get_or_init(|| {
            compile_file_patterns(&self.file_patterns)
                .expect("invalid regex in file_patterns (validate_and_compile not called)")
        });
        map.get(key)
    }

    /// Get the compiled ignore regexes.
    ///
    /// Eagerly populated in `load_config`; lazy fallback for test/cloned configs
    /// PANICS on invalid patterns instead of silently dropping them.
    pub fn compiled_ignore_patterns(&self) -> &[Regex] {
        self.compiled_ignore_patterns.get_or_init(|| {
            compile_ignore_patterns(&self.ignore_patterns)
                .expect("invalid regex in ignore_patterns (validate_and_compile not called)")
        })
    }

    /// Check if a file should be ignored based on ignore_patterns
    pub fn should_ignore_file(&self, path: &str) -> bool {
        self.compiled_ignore_patterns()
            .iter()
            .any(|re| re.is_match(path))
    }

    /// Get color name for a file based on file_patterns
    pub fn get_file_color(&self, path: &str) -> &str {
        self.file_patterns
            .iter()
            .filter_map(|(key, fp)| {
                let color = fp.color.as_ref()?;
                let re = self.get_compiled_file_pattern(key)?;
                re.is_match(path).then_some(color.as_str())
            })
            .next()
            .unwrap_or("white")
    }

    /// Get group config by name
    pub fn get_group(&self, group_name: &str) -> Option<&GroupConfig> {
        self.checks.get(group_name)
    }

    /// Pre-commands of `group` (none for an unknown group)
    pub fn pre_commands(&self, group: &str) -> &[PreCommand] {
        self.get_group(group).map_or(&[], |g| &g.pre_commands)
    }

    /// Iterate over groups in execution order
    pub fn groups(&self) -> impl Iterator<Item = (&str, &GroupConfig)> {
        self.checks.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Every check as `(group, id, check)`, in config order
    pub fn iter_checks(&self) -> impl Iterator<Item = (&str, &str, &CheckDefinition)> {
        self.groups().flat_map(|(g, group)| {
            group
                .checks
                .iter()
                .map(move |(c, check)| (g, c.as_str(), check))
        })
    }

    /// Max concurrent checks in parallel `group` (see [`parallel_limit`])
    pub fn group_parallel_limit(&self, group: Option<&GroupConfig>) -> usize {
        parallel_limit(self.max_parallel, group.and_then(|g| g.max_parallel)).get()
    }
}

/// Effective cap for a `parallel: true` group: `global` (`--jobs` / top-level
/// `max_parallel`, else CPU count, else 1), lowered by the group's own
/// `max_parallel` (a group cannot raise the global cap). Applies to checks
/// started by a group run only: TUI retries (`r`), on-demand triggers (`t`) and
/// run-all-files (`A`) are not limited. Clamped to the semaphore's
/// [`MAX_PERMITS`](tokio::sync::Semaphore::MAX_PERMITS) (larger values panic).
fn parallel_limit(global: Option<NonZeroUsize>, group: Option<NonZeroUsize>) -> NonZeroUsize {
    let global = global
        .or_else(|| std::thread::available_parallelism().ok())
        .unwrap_or(NonZeroUsize::MIN);
    let max = NonZeroUsize::new(tokio::sync::Semaphore::MAX_PERMITS).unwrap_or(NonZeroUsize::MIN);
    group.map_or(global, |group| group.min(global)).min(max)
}

impl GroupConfig {
    /// Get display name (uses provided name or falls back to key)
    pub fn display_name<'a>(&'a self, key: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or(key)
    }
}

impl CheckDefinition {
    /// Check if this check should always run (no triggers defined)
    pub fn always_run(&self) -> bool {
        self.triggers.is_none()
    }

    /// Regex marking error lines: `error_pattern` or the built-in default
    pub fn error_regex(&self) -> &Regex {
        self.error_pattern
            .as_ref()
            .unwrap_or_else(|| default_error_regex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    // Import builder types from the main config module
    use super::{
        CheckDefinition, CheckTriggers, CiConfig, ComposeConfig, DockerConfig, DockerMode,
        FilePattern, GitConfig, GroupConfig, DEFAULT_MAX_OUTPUT_LINES,
    };
    use indexmap::IndexMap;
    use std::collections::HashMap;
    use std::sync::OnceLock;

    /// Compose settings of a docker-mode `config` (panics otherwise)
    fn compose(config: &CiConfig) -> &ComposeConfig {
        match config.docker().map(|d| &d.mode) {
            Some(DockerMode::Compose(compose)) => compose,
            other => panic!("expected compose mode, got {other:?}"),
        }
    }

    /// Plain-image settings of a docker-mode `config` (panics otherwise)
    fn image(config: &CiConfig) -> &ImageConfig {
        match config.docker().map(|d| &d.mode) {
            Some(DockerMode::Image(image)) => image,
            other => panic!("expected plain-image mode, got {other:?}"),
        }
    }

    // Inline ConfigBuilder for tests (simplified version of tests/common/configs.rs)
    struct ConfigBuilder {
        docker_project_dir: String,
        docker_service: String,
        git_base: String,
        git_fallback: String,
        file_patterns: HashMap<String, FilePattern>,
        checks: IndexMap<String, GroupConfig>,
        ignore_patterns: Vec<String>,
        max_output_lines: usize,
    }

    impl ConfigBuilder {
        fn new() -> Self {
            Self {
                docker_project_dir: "./test".to_string(),
                docker_service: "app".to_string(),
                max_output_lines: DEFAULT_MAX_OUTPUT_LINES,
                git_base: "main".to_string(),
                git_fallback: "HEAD~1".to_string(),
                file_patterns: HashMap::new(),
                checks: IndexMap::new(),
                ignore_patterns: Vec::new(),
            }
        }

        fn with_docker(mut self, project_dir: &str, service: &str) -> Self {
            self.docker_project_dir = project_dir.to_string();
            self.docker_service = service.to_string();
            self
        }

        fn with_git_branches(mut self, base: &str, fallback: &str) -> Self {
            self.git_base = base.to_string();
            self.git_fallback = fallback.to_string();
            self
        }

        fn with_file_pattern(mut self, name: &str, pattern: &str, color: Option<&str>) -> Self {
            self.file_patterns.insert(
                name.to_string(),
                FilePattern {
                    pattern: pattern.to_string(),
                    color: color.map(String::from),
                },
            );
            self
        }

        fn with_check(mut self, group_id: &str, check_id: &str, check: CheckDefinition) -> Self {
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

        fn with_parallel_group(mut self, group_id: &str) -> Self {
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

        fn with_group_name(mut self, group_id: &str, name: &str) -> Self {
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

        fn with_ignore_patterns(mut self, patterns: Vec<&str>) -> Self {
            self.ignore_patterns = patterns.into_iter().map(String::from).collect();
            self
        }

        fn with_max_output_lines(mut self, max_output_lines: usize) -> Self {
            self.max_output_lines = max_output_lines;
            self
        }

        fn build(self) -> CiConfig {
            CiConfig {
                version: 2,
                runner: ExecTarget::Docker(DockerConfig::compose_for_test(
                    &self.docker_project_dir,
                    &self.docker_service,
                )),
                git: GitConfig {
                    base_branch: self.git_base,
                    fallback_branch: self.git_fallback,
                },
                file_patterns: self.file_patterns,
                checks: self.checks,
                ignore_patterns: self.ignore_patterns,
                max_output_lines: self.max_output_lines,
                max_parallel: None,
                notify: false,
                source_hash: 0,
                compiled_ignore_patterns: OnceLock::new(),
                compiled_file_patterns: OnceLock::new(),
            }
        }
    }

    struct CheckBuilder {
        name: String,
        command: String,
        service: Option<String>,
        fix_command: Option<String>,
        triggers: Option<CheckTriggers>,
    }

    impl CheckBuilder {
        fn new(name: &str, command: &str) -> Self {
            Self {
                name: name.to_string(),
                command: command.to_string(),
                service: None,
                fix_command: None,
                triggers: None,
            }
        }

        fn with_service(mut self, service: &str) -> Self {
            self.service = Some(service.to_string());
            self
        }

        fn with_file_pattern_trigger(mut self, pattern_name: &str) -> Self {
            let triggers = self.triggers.get_or_insert_with(CheckTriggers::default);
            triggers.file_pattern = Some(pattern_name.to_string());
            self
        }

        fn build(self) -> CheckDefinition {
            CheckDefinition {
                name: self.name,
                command: self.command,
                service: self.service,
                fix_command: self.fix_command,
                triggers: self.triggers,
                on_demand: false,
                allow_failure: false,
                env: HashMap::new(),
                timeout: None,
                error_pattern: None,
            }
        }
    }

    // Helper fixtures
    fn php_project_config() -> CiConfig {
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

    fn config_with_ignore_patterns() -> CiConfig {
        ConfigBuilder::new()
            .with_ignore_patterns(vec![r"\.md$", r"\.github/"])
            .build()
    }

    #[test]
    fn test_config_builder_with_max_output_lines() {
        let config = ConfigBuilder::new().with_max_output_lines(50).build();
        assert_eq!(config.max_output_lines, 50);
    }

    #[test]
    fn test_get_file_pattern() {
        let config = php_project_config();

        assert_eq!(config.get_file_pattern("php"), Some(r"\.php$"));
        assert_eq!(config.get_file_pattern("php_src"), Some("^src/"));
        assert_eq!(config.get_file_pattern("nonexistent"), None);
    }

    #[test]
    fn test_should_ignore_file() {
        let config = config_with_ignore_patterns();

        // Should ignore markdown files
        assert!(config.should_ignore_file("README.md"));
        assert!(config.should_ignore_file("docs/CONTRIBUTING.md"));

        // Should ignore .github directory
        assert!(config.should_ignore_file(".github/workflows/ci.yml"));

        // Should not ignore other files
        assert!(!config.should_ignore_file("src/Service/Foo.php"));
        assert!(!config.should_ignore_file("tests/FooTest.php"));
    }

    #[test]
    fn test_get_file_color() {
        let config = php_project_config();

        // Files matching patterns with colors
        assert_eq!(config.get_file_color("src/Service/Foo.php"), "blue");
        assert_eq!(config.get_file_color("tests/Unit/FooTest.php"), "green");

        // Files not matching any color pattern
        assert_eq!(config.get_file_color("composer.json"), "white");
    }

    #[test]
    fn test_compose_service() {
        let config = ConfigBuilder::new()
            .with_docker("./infrastructure", "php")
            .build();
        assert_eq!(compose(&config).service, "php");
        assert_eq!(compose(&config).service_for(None), "php");
        assert_eq!(compose(&config).service_for(Some("db")), "db");
    }

    #[test]
    fn test_get_group() {
        let config = php_project_config();

        let fast = config.get_group("fast");
        assert!(fast.is_some());
        assert_eq!(fast.unwrap().name, Some("Fast Checks".to_string()));

        let tests = config.get_group("tests");
        assert!(tests.is_some());
        assert_eq!(tests.unwrap().name, None);

        assert!(config.get_group("nonexistent").is_none());
    }

    #[test]
    fn test_groups_preserves_order() {
        let config = php_project_config();

        let group_names: Vec<&str> = config.groups().map(|(name, _)| name).collect();
        assert_eq!(group_names, vec!["fast", "tests"]);
    }

    #[test]
    fn test_group_display_name() {
        let config = php_project_config();

        let fast = config.get_group("fast").unwrap();
        assert_eq!(fast.display_name("fast"), "Fast Checks");

        let tests = config.get_group("tests").unwrap();
        assert_eq!(tests.display_name("tests"), "tests"); // Falls back to key
    }

    #[test]
    fn test_check_service() {
        let config = php_project_config();

        let fast = config.get_group("fast").unwrap();
        let php_lint = fast.checks.get("php-lint").unwrap();
        assert_eq!(php_lint.service, None);

        let tests = config.get_group("tests").unwrap();
        let phpunit = tests.checks.get("phpunit").unwrap();
        assert_eq!(phpunit.service.as_deref(), Some("custom-service"));
    }

    #[test]
    fn test_check_always_run() {
        let config = php_project_config();

        let fast = config.get_group("fast").unwrap();
        let php_lint = fast.checks.get("php-lint").unwrap();
        assert!(!php_lint.always_run()); // Has triggers

        // Create a check without triggers to test always_run = true
        let config = ConfigBuilder::new()
            .with_check(
                "warmup",
                "cache-warmup",
                CheckBuilder::new("Cache warmup", "bin/console cache:warmup").build(),
            )
            .build();
        let warmup = config.get_group("warmup").unwrap();
        let cache = warmup.checks.get("cache-warmup").unwrap();
        assert!(cache.always_run()); // No triggers
    }

    #[test]
    fn test_parallel_and_stop_on_failure() {
        let config = php_project_config();

        let fast = config.get_group("fast").unwrap();
        assert!(fast.parallel);
        assert!(!fast.stop_on_failure);

        let tests = config.get_group("tests").unwrap();
        assert!(!tests.parallel);
    }

    // Edge case: Tests YAML parsing rejection of unknown fields at top level - requires raw YAML to verify serde deny_unknown_fields behavior
    #[test]
    fn test_unknown_field_rejected_top_level() {
        let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
typo_field: oops
"#;
        let result: Result<CiConfig, _> = serde_yaml::from_str(yaml);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("typo_field") || err.contains("unknown field"),
            "Error should mention unknown field: {}",
            err
        );
    }

    // Edge case: Tests YAML parsing rejection of unknown nested fields - requires raw YAML to verify nested struct deny_unknown_fields
    #[test]
    fn test_unknown_field_rejected_nested() {
        let yaml = r#"
version: 2
docker:
  project_dir: .
  service: app
  shell: bash
  unknown_docker_field: invalid
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
        let result: Result<CiConfig, _> = serde_yaml::from_str(yaml);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("unknown_docker_field") || err.contains("unknown field"),
            "Error should mention unknown field in docker config: {}",
            err
        );
    }

    // Edge case: Tests error message quality for field name typos - requires raw YAML with intentional typo to verify error reporting
    #[test]
    fn test_typo_produces_helpful_error() {
        let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branc: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
        let result: Result<CiConfig, _> = serde_yaml::from_str(yaml);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should mention the typo field or that base_branch is missing
        assert!(
            err.contains("base_branc")
                || err.contains("unknown field")
                || err.contains("base_branch"),
            "Error should mention typo field or missing required field: {}",
            err
        );
    }

    mod test_file_patterns {
        use super::*;

        #[rstest]
        #[case("php", Some(r"\.php$"))]
        #[case("php_src", Some("^src/"))]
        #[case("tests", Some(r"tests/.*\.php$"))]
        #[case("nonexistent", None)]
        #[case("", None)] // Empty key
        fn test_get_file_pattern(#[case] key: &str, #[case] expected: Option<&str>) {
            let config = php_project_config();
            assert_eq!(config.get_file_pattern(key), expected);
        }
    }

    mod test_should_ignore_file {
        use super::*;

        #[rstest]
        #[case("README.md", true)] // Matches \.md$
        #[case("docs/CONTRIBUTING.md", true)]
        #[case(".github/workflows/ci.yml", true)] // Matches \.github/
        #[case("src/Service/Foo.php", false)]
        #[case("tests/FooTest.php", false)]
        #[case("", false)] // Empty path
        fn test_should_ignore_file(#[case] path: &str, #[case] should_ignore: bool) {
            let config = php_project_config();
            assert_eq!(config.should_ignore_file(path), should_ignore);
        }
    }

    mod test_get_file_color {
        use super::*;

        #[rstest]
        #[case("src/Service/Foo.php", "blue")] // Matches php_src with blue
        #[case("tests/Unit/FooTest.php", "green")] // Matches tests with green
        #[case("composer.json", "white")] // No color defined
        #[case("", "white")] // Empty path
        fn test_get_file_color(#[case] path: &str, #[case] expected_color: &str) {
            let config = php_project_config();
            assert_eq!(config.get_file_color(path), expected_color);
        }
    }

    mod test_docker_config {
        use super::*;

        /// Load-validated config with `docker` section body `docker` and
        /// group `g` body `group`; the validation error text on failure
        fn validated(docker: &str, group: &str) -> std::result::Result<CiConfig, String> {
            let yaml = format!(
                "version: 2\ndocker:\n{docker}git:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks:\n  g:\n{group}"
            );
            let config: CiConfig = serde_yaml::from_str(&yaml).map_err(|e| e.to_string())?;
            config.validate_and_compile().map_err(|e| e.to_string())?;
            Ok(config)
        }

        const COMPOSE: &str = "  project_dir: .\n  shell: bash\n";
        const IMAGE: &str = "  image: img\n  shell: bash\n";
        const NO_CHECKS: &str = "    checks: {}\n";

        #[test]
        fn test_compose_mode_requires_project_dir() {
            let err = validated("  shell: bash\n", NO_CHECKS).unwrap_err();
            assert!(err.contains("`docker.project_dir` is required"), "{err}");
            assert!(err.contains("docker.image"), "{err}");
        }

        #[test]
        fn test_image_mode_needs_no_project_dir_or_service() {
            let config = validated(IMAGE, NO_CHECKS).unwrap();
            assert_eq!(image(&config).image, "img");
        }

        #[rstest]
        #[case::volume_mount("volume_mount: .:/app")]
        #[case::work_dir("work_dir: /app")]
        #[case::user("user: host")]
        fn test_compose_mode_rejects_image_only_keys(#[case] line: &str) {
            let key = line.split(':').next().unwrap();
            let err = validated(&format!("{COMPOSE}  {line}\n"), NO_CHECKS).unwrap_err();
            assert!(
                err.contains(&format!("`docker.{key}` needs `docker.image`")),
                "{err}"
            );
        }

        #[rstest]
        #[case::project_dir("project_dir: .")]
        #[case::service("service: app")]
        fn test_image_mode_rejects_compose_keys(#[case] line: &str) {
            let key = line.split(':').next().unwrap();
            let err = validated(&format!("{IMAGE}  {line}\n"), NO_CHECKS).unwrap_err();
            assert!(
                err.contains(&format!(
                    "`docker.{key}` is not allowed with `docker.image`"
                )),
                "{err}"
            );
        }

        // `service: ~` is not unset: the schema has no null there (string only)
        #[rstest]
        fn test_null_service_rejected(#[values(IMAGE, COMPOSE)] docker: &str) {
            let err = validated(&format!("{docker}  service: ~\n"), NO_CHECKS).unwrap_err();
            assert!(
                err.contains("docker.service: expected a string, found null"),
                "{err}"
            );
        }

        #[rstest]
        #[case::volume_mount("volume_mount: .:/app")]
        #[case::work_dir("work_dir: /app")]
        #[case::user("user: host")]
        fn test_image_mode_allows_image_only_keys(#[case] line: &str) {
            validated(&format!("{IMAGE}  {line}\n"), NO_CHECKS).unwrap();
        }

        #[rstest]
        #[case::check(
            "    checks:\n      lint:\n        name: Lint\n        command: x\n        service: worker\n",
            "`g.lint` sets `service`"
        )]
        #[case::pre_command(
            "    pre_commands:\n      - name: init\n        command: x\n        service: db\n    checks: {}\n",
            "`g.pre_commands[0]` sets `service`"
        )]
        fn test_image_mode_rejects_service(#[case] group: &str, #[case] expected: &str) {
            let err = validated(IMAGE, group).unwrap_err();
            assert!(err.contains(expected), "{err}");
            assert!(err.contains("docker.image"), "{err}");
            validated(COMPOSE, group).expect("compose mode allows `service`");
        }

        // Configs built without YAML (`CiConfig::new`) get the check too
        #[test]
        fn test_validate_rejects_service_in_built_image_config() {
            let group = "    checks:\n      lint:\n        name: Lint\n        command: x\n        service: worker\n";
            let mut config = validated(COMPOSE, group).unwrap();
            config.runner = ExecTarget::Docker(DockerConfig {
                mode: DockerMode::Image(image(&validated(IMAGE, NO_CHECKS).unwrap()).clone()),
                shell: "bash".to_string(),
                env: HashMap::new(),
            });
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(err.contains("`g.lint` sets `service`"), "{err}");
        }

        #[rstest]
        #[case::docker("  project_dir: .\n  shell: bash\n  container: c\n", NO_CHECKS)]
        #[case::check(
            COMPOSE,
            "    checks:\n      lint:\n        name: Lint\n        command: x\n        container: c\n"
        )]
        #[case::pre_command(
            COMPOSE,
            "    pre_commands:\n      - name: init\n        command: x\n        container: c\n    checks: {}\n"
        )]
        fn test_container_field_removed(#[case] docker: &str, #[case] group: &str) {
            let err = validated(docker, group).unwrap_err();
            assert!(err.contains("unknown field `container`"), "{err}");
        }

        #[test]
        fn test_pre_command_exec_field_removed() {
            let group = "    pre_commands:\n      - name: init\n        command: x\n        exec: true\n    checks: {}\n";
            let err = validated(COMPOSE, group).unwrap_err();
            assert!(err.contains("unknown field `exec`"), "{err}");
        }

        // Edge case: Tests Docker volume mount configuration - requires raw YAML to verify volume_mount field parsing
        #[test]
        fn test_expanded_mount() {
            let yaml = r#"
version: 2
docker:
  image: img
  shell: bash
  volume_mount: ".:/build"
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(image(&config).expanded_mount().as_deref(), Some(".:/build"));
        }

        // Edge case: Tests default working directory when work_dir not specified - requires raw YAML to verify /app default
        #[test]
        fn test_working_dir_default() {
            let yaml = r#"
version: 2
docker:
  image: img
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(image(&config).working_dir(), "/app");
        }

        // Edge case: Tests custom working directory configuration - requires raw YAML to verify work_dir field parsing
        #[test]
        fn test_working_dir_custom() {
            let yaml = r#"
version: 2
docker:
  image: img
  shell: bash
  work_dir: "/custom/path"
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(image(&config).working_dir(), "/custom/path");
        }

        // Edge case: Tests that shell field is required - requires raw YAML missing shell to verify error handling
        #[test]
        fn test_shell_required() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  service: app
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let result: Result<CiConfig, _> = serde_yaml::from_str(yaml);
            assert!(result.is_err());
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("shell") || err.contains("missing field"),
                "Error should mention missing shell field: {}",
                err
            );
        }

        // Edge case: Tests custom shell configuration (e.g., /bin/sh for Alpine) - requires raw YAML to verify shell field parsing
        #[test]
        fn test_shell_custom() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  service: app
  shell: /bin/sh
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.docker().unwrap().shell, "/bin/sh");
        }

        // expanded_mount() returns None when no volume_mount is configured
        #[test]
        fn test_expanded_mount_none_without_mount() {
            let yaml = r#"
version: 2
docker:
  image: img
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(image(&config).expanded_mount(), None);
        }

        // expanded_mount() expands env vars when present
        #[test]
        fn test_expanded_mount_expands_env_vars() {
            std::env::set_var("CI_TUI_TEST_VOL", "/tmp/ci-tui-vol");
            let yaml = r#"
version: 2
docker:
  image: img
  shell: bash
  volume_mount: "${CI_TUI_TEST_VOL}:/build"
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(
                image(&config).expanded_mount().as_deref(),
                Some("/tmp/ci-tui-vol:/build")
            );
            std::env::remove_var("CI_TUI_TEST_VOL");
        }

        /// Plain-image settings mounting `mount`
        fn mounting(mount: Option<&str>) -> ImageConfig {
            ImageConfig {
                image: "img".to_string(),
                volume_mount: mount.map(String::from),
                work_dir: None,
                user: None,
            }
        }

        #[test]
        fn test_blank_mount_vars_names_unset_and_empty_once_in_order() {
            std::env::remove_var("CI_TUI_TEST_BLANK_UNSET");
            std::env::set_var("CI_TUI_TEST_BLANK_EMPTY", "");
            std::env::remove_var("CI_TUI_TEST_BLANK_DST");
            let mount = "${CI_TUI_TEST_BLANK_EMPTY}${CI_TUI_TEST_BLANK_UNSET}:\
                         ${CI_TUI_TEST_BLANK_EMPTY}${CI_TUI_TEST_BLANK_DST}";

            let blank = mounting(Some(mount)).blank_mount_vars();

            assert_eq!(
                blank,
                [
                    BlankVar::Empty("CI_TUI_TEST_BLANK_EMPTY".to_string()),
                    BlankVar::Unset("CI_TUI_TEST_BLANK_UNSET".to_string()),
                    BlankVar::Unset("CI_TUI_TEST_BLANK_DST".to_string()),
                ]
            );
        }

        // Only a section (source / destination / options) the blank vars
        // leave empty breaks `docker run`; a blank var next to text is fine
        #[test]
        fn test_blank_mount_vars_only_for_emptied_sections() {
            std::env::remove_var("CI_TUI_TEST_SECT_UNSET");
            std::env::set_var("CI_TUI_TEST_SECT_EMPTY", "");
            std::env::set_var("CI_TUI_TEST_SECT_SET", "/src");
            let unset = || BlankVar::Unset("CI_TUI_TEST_SECT_UNSET".to_string());
            let cases = [
                (
                    "${CI_TUI_TEST_SECT_SET}:/app${CI_TUI_TEST_SECT_UNSET}",
                    vec![],
                ),
                ("/src${CI_TUI_TEST_SECT_UNSET}:/app", vec![]),
                (
                    "${CI_TUI_TEST_SECT_EMPTY}${CI_TUI_TEST_SECT_SET}:/app",
                    vec![],
                ),
                ("${CI_TUI_TEST_SECT_UNSET}:/app", vec![unset()]),
                ("/src:${CI_TUI_TEST_SECT_UNSET}", vec![unset()]),
                ("/src:/app:${CI_TUI_TEST_SECT_UNSET}", vec![unset()]),
            ];
            for (mount, expected) in cases {
                assert_eq!(
                    mounting(Some(mount)).blank_mount_vars(),
                    expected,
                    "{mount}"
                );
            }
        }

        #[test]
        fn test_blank_mount_vars_none_without_vars_or_mount() {
            std::env::set_var("CI_TUI_TEST_BLANK_FINE", "/src");
            for mount in [None, Some(".:/app"), Some("${CI_TUI_TEST_BLANK_FINE}:/app")] {
                assert_eq!(mounting(mount).blank_mount_vars(), [], "{mount:?}");
            }
        }

        // Shell defaults (`${VAR:-x}`) are not our expansion: no blank var,
        // the text reaches `docker run` verbatim (quoted, #313)
        #[test]
        fn test_blank_mount_vars_ignores_shell_parameter_expansion() {
            std::env::remove_var("CI_TUI_TEST_BLANK_DEFAULT");
            let mount = mounting(Some("${CI_TUI_TEST_BLANK_DEFAULT:-.}:/app"));

            assert_eq!(mount.blank_mount_vars(), []);
            assert_eq!(
                mount.expanded_mount().as_deref(),
                Some("${CI_TUI_TEST_BLANK_DEFAULT:-.}:/app")
            );
        }
    }

    mod test_yaml_parsing_errors {
        use super::*;

        // Edge case: Parameterized tests for unknown field rejection - requires raw YAML fragments to test multiple error scenarios
        #[rstest]
        #[case("typo_field: oops", "typo_field")] // Unknown top-level field
        #[case("docker:\n  unknown_field: x", "unknown")] // Unknown nested field
        #[case("docker:\n  project_dir: .\n  shell: bash", "git")] // Missing required git section
        fn test_unknown_fields_rejected(#[case] extra_yaml: &str, #[case] error_contains: &str) {
            let yaml = format!(
                r#"
version: 2
{}
file_patterns: {{}}
checks: {{}}
"#,
                extra_yaml
            );
            let result: Result<CiConfig, _> = serde_yaml::from_str(&yaml);
            assert!(result.is_err());
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains(error_contains),
                "Error should contain '{}', got: {}",
                error_contains,
                err
            );
        }
    }

    mod test_invalid_regex {
        use super::*;

        // Invalid regex in file_patterns must fail validate_and_compile (surfaces at load_config)
        #[test]
        fn test_invalid_regex_in_file_pattern_rejected() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  bad:
    pattern: '[unclosed'
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                err.contains("file_patterns.bad") && err.contains("[unclosed"),
                "error should name the offending key and pattern: {err}"
            );
        }

        // Invalid regex in ignore_patterns must fail validate_and_compile
        #[test]
        fn test_invalid_regex_in_ignore_patterns_rejected() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
ignore_patterns:
  - '\.md$'
  - '[unclosed'
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                err.contains("ignore_patterns") && err.contains("[unclosed"),
                "error should name ignore_patterns and the bad pattern: {err}"
            );
        }

        // After validate_and_compile, compiled patterns are accessible for all valid keys
        #[test]
        fn test_compiled_patterns_accessible_after_validation() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rust:
    pattern: '\.rs$'
  toml:
    pattern: '\.toml$'
ignore_patterns:
  - '\.md$'
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            config.validate_and_compile().unwrap();

            let rust_re = config.get_compiled_file_pattern("rust").unwrap();
            assert!(rust_re.is_match("src/main.rs"));
            assert!(!rust_re.is_match("Cargo.toml"));

            let toml_re = config.get_compiled_file_pattern("toml").unwrap();
            assert!(toml_re.is_match("Cargo.toml"));

            assert!(config.get_compiled_file_pattern("missing").is_none());
            assert!(config.should_ignore_file("README.md"));
        }

        // load_config end-to-end: invalid file_patterns regex fails with a clear message
        #[test]
        fn test_load_config_rejects_invalid_file_pattern() {
            use std::io::Write;
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  foo:
    pattern: '[invalid'
checks: {}
"#;
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml.as_bytes()).unwrap();
            let err = load_config(tmp.path()).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("file_patterns.foo") && msg.contains("[invalid"),
                "error chain should mention offending key + pattern: {msg}"
            );
        }

        // Unsupported schema version is rejected at load
        #[rstest]
        #[case(1)]
        #[case(99)]
        fn test_validate_rejects_unsupported_version(#[case] version: u32) {
            let yaml = format!(
                "version: {version}\ndocker:\n  project_dir: .\n  shell: bash\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks: {{}}\n"
            );
            let msg = serde_yaml::from_str::<CiConfig>(&yaml)
                .unwrap_err()
                .to_string();
            assert!(msg.contains("unsupported config version"), "got: {msg}");
        }

        // Version is checked before the docker section: its mode errors are
        // likely a schema mismatch, not the real cause
        #[test]
        fn test_version_error_before_docker_mode_error() {
            let yaml = "version: 1\ndocker:\n  image: img\n  service: app\n  shell: bash\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";
            let msg = serde_yaml::from_str::<CiConfig>(yaml)
                .unwrap_err()
                .to_string();
            assert!(msg.contains("unsupported config version 1"), "got: {msg}");
        }

        // `CiConfig::new` (no YAML) still gets the version check
        #[test]
        fn test_validate_checks_version_of_built_config() {
            let mut config = ConfigBuilder::new().build();
            config.version = 1;
            let msg = config.validate_and_compile().unwrap_err().to_string();
            assert!(msg.contains("unsupported config version"), "got: {msg}");
        }

        // Trigger referencing an undefined file_patterns key is rejected at load
        #[rstest]
        #[case::file_pattern("file_pattern: sorce", "triggers.file_pattern")]
        #[case::source_pattern(
            "test_discovery: {source_pattern: sorce, strategies: []}",
            "triggers.test_discovery.source_pattern"
        )]
        fn test_validate_rejects_unknown_pattern_ref(#[case] trigger: &str, #[case] field: &str) {
            let yaml = format!(
                "version: 2\ndocker:\n  project_dir: .\n  shell: bash\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns:\n  source:\n    pattern: 'x'\nchecks:\n  g:\n    checks:\n      lint:\n        name: Lint\n        command: 'true'\n        triggers:\n          {trigger}\n"
            );
            let config: CiConfig = serde_yaml::from_str(&yaml).unwrap();
            let msg = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                msg.contains(&format!("checks.g.checks.lint.{field}")) && msg.contains("'sorce'"),
                "got: {msg}"
            );
        }

        // Edge case: the same check id in two groups is rejected at load
        #[test]
        fn test_validate_rejects_duplicate_check_id() {
            let yaml = "version: 2\ndocker:\n  project_dir: .\n  shell: bash\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks:\n  php:\n    checks:\n      lint: {name: A, command: 'true'}\n  js:\n    checks:\n      lint: {name: B, command: 'true'}\n";
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let msg = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                msg.contains("`lint`") && msg.contains("`php` and `js`"),
                "got: {msg}"
            );
        }

        // load_config end-to-end: invalid ignore_patterns regex fails
        #[test]
        fn test_load_config_rejects_invalid_ignore_pattern() {
            use std::io::Write;
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
ignore_patterns:
  - '[invalid'
checks: {}
"#;
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml.as_bytes()).unwrap();
            let err = load_config(tmp.path()).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("ignore_patterns") && msg.contains("[invalid"),
                "error chain should mention ignore_patterns: {msg}"
            );
        }
    }

    mod test_boundary_cases {
        use super::*;

        // Edge case: Tests minimal config with empty file_patterns - requires raw YAML to verify empty map handling
        #[test]
        fn test_empty_file_patterns() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.get_file_pattern("anything"), None);
            assert_eq!(config.get_file_color("any/file.txt"), "white");
        }

        // Edge case: Tests minimal config with empty checks - requires raw YAML to verify empty map handling
        #[test]
        fn test_empty_checks() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.groups().count(), 0);
            assert!(config.get_group("anything").is_none());
        }

        // Edge case: Tests config with no ignore_patterns - requires raw YAML to verify default empty list behavior
        #[test]
        fn test_empty_ignore_patterns() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            // Should not ignore anything
            assert!(!config.should_ignore_file("README.md"));
            assert!(!config.should_ignore_file(".github/workflow.yml"));
            assert!(!config.should_ignore_file("src/main.rs"));
        }

        // Edge case: Tests check definition with all optional fields populated - requires raw YAML to verify complete field parsing
        #[test]
        fn test_check_with_all_optional_fields() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  service: default_service
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rust:
    pattern: '\.rs$'
checks:
  comprehensive:
    checks:
      full-check:
        name: Full Featured Check
        command: cargo test
        service: custom_service
        fix_command: cargo fmt
        on_demand: true
        env:
          TEST_VAR: value
        triggers:
          file_pattern: rust
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let group = config.get_group("comprehensive").unwrap();
            let check = group.checks.get("full-check").unwrap();

            assert_eq!(check.name, "Full Featured Check");
            assert_eq!(check.command, "cargo test");
            assert_eq!(check.service, Some("custom_service".to_string()));
            assert_eq!(check.fix_command, Some("cargo fmt".to_string()));
            assert!(check.on_demand);
            assert_eq!(check.env.get("TEST_VAR"), Some(&"value".to_string()));
            assert!(check.triggers.is_some());
        }

        // Edge case: Tests absolute minimum required config fields - requires raw YAML to verify required vs optional field defaults
        #[test]
        fn test_minimal_valid_config() {
            // Absolute minimum required fields
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks: {}
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.version, 2);
            assert_eq!(compose(&config).project_dir, ".");
            assert_eq!(compose(&config).service, "app"); // Default value
            assert_eq!(config.docker().unwrap().shell, "bash");
            assert_eq!(config.git.base_branch, "main");
            assert_eq!(config.git.fallback_branch, "HEAD~1");
        }
    }

    mod test_check_definition {
        use super::*;

        // Edge case: Tests always_run() returns false when triggers are defined - requires raw YAML to test trigger presence detection
        #[test]
        fn test_always_run_with_triggers() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  php:
    pattern: '\.php$'
checks:
  group:
    checks:
      check_with_triggers:
        name: Check
        command: test
        triggers:
          file_pattern: php
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let group = config.get_group("group").unwrap();
            let check = group.checks.get("check_with_triggers").unwrap();
            assert!(!check.always_run()); // Has triggers = not always_run
        }

        // Edge case: Tests always_run() returns true when no triggers defined - requires raw YAML to test trigger absence detection
        #[test]
        fn test_always_run_without_triggers() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks:
  group:
    checks:
      check_no_triggers:
        name: Check
        command: test
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let group = config.get_group("group").unwrap();
            let check = group.checks.get("check_no_triggers").unwrap();
            assert!(check.always_run()); // No triggers = always_run
        }

        // Edge case: Tests a check's explicit service is parsed - requires raw YAML to verify service field override
        #[test]
        fn test_check_with_service() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks:
  group:
    checks:
      check_with_service:
        name: Check
        command: test
        service: custom
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let group = config.get_group("group").unwrap();
            let check = group.checks.get("check_with_service").unwrap();
            assert_eq!(check.service.as_deref(), Some("custom"));
        }

        // Edge case: Tests a check without service stays unset (the compose default is applied by resolve_service) - requires raw YAML
        #[test]
        fn test_check_without_service() {
            let yaml = r#"
version: 2
docker:
  project_dir: .
  shell: bash
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks:
  group:
    checks:
      check_no_service:
        name: Check
        command: test
"#;
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let group = config.get_group("group").unwrap();
            let check = group.checks.get("check_no_service").unwrap();
            assert_eq!(check.service, None);
        }
    }

    mod test_lazy_compiled_fallback {
        use super::super::{CiConfig, DockerConfig, FilePattern, GitConfig};
        use indexmap::IndexMap;
        use std::collections::HashMap;

        fn cfg_with_patterns(patterns: Vec<(&str, &str)>, ignore: Vec<&str>) -> CiConfig {
            let mut file_patterns = HashMap::new();
            for (k, v) in patterns {
                file_patterns.insert(
                    k.to_string(),
                    FilePattern {
                        pattern: v.to_string(),
                        color: None,
                    },
                );
            }
            CiConfig::new(
                2,
                DockerConfig::compose_for_test(".", "app"),
                GitConfig {
                    base_branch: "main".to_string(),
                    fallback_branch: "HEAD~1".to_string(),
                },
                file_patterns,
                IndexMap::new(),
                ignore.into_iter().map(String::from).collect(),
            )
        }

        #[test]
        fn valid_file_pattern_compiles_lazily() {
            let cfg = cfg_with_patterns(vec![("rust", r"\.rs$")], vec![]);
            let re = cfg
                .get_compiled_file_pattern("rust")
                .expect("lazy compile should succeed");
            assert!(re.is_match("src/main.rs"));
            assert!(!re.is_match("Cargo.toml"));
        }

        #[test]
        #[should_panic(expected = "invalid regex")]
        fn invalid_file_pattern_panics_on_lazy_path() {
            let cfg = cfg_with_patterns(vec![("good", r"\.rs$"), ("bad", r"[unclosed")], vec![]);
            let _ = cfg.get_compiled_file_pattern("bad");
        }

        #[test]
        fn unknown_key_returns_none() {
            let cfg = cfg_with_patterns(vec![("rust", r"\.rs$")], vec![]);
            assert!(cfg.get_compiled_file_pattern("missing").is_none());
        }

        #[test]
        #[should_panic(expected = "invalid regex")]
        fn invalid_ignore_pattern_panics_on_lazy_path() {
            let cfg = cfg_with_patterns(vec![], vec![r"\.md$", r"[unclosed"]);
            let _ = cfg.should_ignore_file("README.md");
        }
    }

    mod test_runner_mode {
        use super::*;

        const LOCAL_MIN: &str = "version: 2\nrunner: local\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";

        #[test]
        fn test_runner_defaults_to_docker() {
            let yaml = "version: 2\ndocker:\n  project_dir: .\n  shell: bash\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            config.validate_and_compile().unwrap();
            assert!(matches!(config.runner, ExecTarget::Docker(_)));
        }

        #[test]
        fn test_runner_local_without_docker_section_is_valid() {
            let config: CiConfig = serde_yaml::from_str(LOCAL_MIN).unwrap();
            config.validate_and_compile().unwrap();
            let ExecTarget::Local(local) = &config.runner else {
                panic!("expected local runner, got {:?}", config.runner);
            };
            assert_eq!(local.shell, "bash");
            assert!(config.docker().is_none());
        }

        // Ignored `docker` section still follows its mode rules
        #[rstest]
        #[case::valid("docker:\n  image: img\n  shell: bash\n", None)]
        #[case::no_project_dir(
            "docker:\n  shell: bash\n",
            Some("`docker.project_dir` is required")
        )]
        #[case::wrong_mode_key(
            "docker:\n  image: img\n  service: app\n  shell: bash\n",
            Some("`docker.service` is not allowed with `docker.image`")
        )]
        fn test_runner_local_validates_docker_section(
            #[case] docker: &str,
            #[case] expected: Option<&str>,
        ) {
            let yaml = LOCAL_MIN.replace("runner: local\n", &format!("runner: local\n{docker}"));
            let result = serde_yaml::from_str::<CiConfig>(&yaml);
            match expected {
                None => assert!(result.unwrap().docker().is_none()),
                Some(msg) => {
                    let err = result.unwrap_err().to_string();
                    assert!(err.contains(msg), "got: {err}");
                }
            }
        }

        #[test]
        fn test_docker_mode_requires_docker_section() {
            let yaml = "version: 2\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";
            let err = serde_yaml::from_str::<CiConfig>(yaml)
                .unwrap_err()
                .to_string();
            assert!(err.contains("`docker` section is required"), "got: {err}");
            assert!(err.contains("runner: local"), "got: {err}");
        }

        #[test]
        fn test_local_config_custom_shell_and_env() {
            let yaml = LOCAL_MIN.replace(
                "runner: local\n",
                "runner: local\nlocal:\n  shell: /bin/sh\n  env:\n    APP_ENV: test\n",
            );
            let config: CiConfig = serde_yaml::from_str(&yaml).unwrap();
            let ExecTarget::Local(local) = &config.runner else {
                panic!("expected local runner");
            };
            assert_eq!(local.shell, "/bin/sh");
            assert_eq!(local.env.get("APP_ENV").unwrap(), "test");
        }

        #[test]
        fn test_local_mode_rejects_empty_shell() {
            let yaml =
                LOCAL_MIN.replace("runner: local\n", "runner: local\nlocal:\n  shell: '  '\n");
            let config: CiConfig = serde_yaml::from_str(&yaml).unwrap();
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(err.contains("local.shell"), "got: {err}");
        }

        #[test]
        fn test_clone_keeps_runner_and_local() {
            let config: CiConfig = serde_yaml::from_str(LOCAL_MIN).unwrap();
            let cloned = config.clone();
            assert!(matches!(cloned.runner, ExecTarget::Local(_)));
            assert!(cloned.docker().is_none());
        }

        #[test]
        fn test_local_mode_rejects_check_service() {
            let yaml = LOCAL_MIN.replace(
                "file_patterns: {}\nchecks: {}\n",
                "file_patterns:\n  rust: { pattern: '\\.rs$' }\nchecks:\n  g:\n    checks:\n      lint:\n        name: Lint\n        command: echo\n        service: app\n        triggers: { file_pattern: rust }\n",
            );
            let config: CiConfig = serde_yaml::from_str(&yaml).unwrap();
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                err.contains("g.lint") && err.contains("runner: local"),
                "got: {err}"
            );
        }

        #[test]
        fn test_local_mode_rejects_pre_command_service() {
            let yaml = LOCAL_MIN.replace(
                "checks: {}\n",
                "checks:\n  g:\n    pre_commands:\n      - name: init\n        command: echo\n        service: db\n    checks: {}\n",
            );
            let config: CiConfig = serde_yaml::from_str(&yaml).unwrap();
            let err = config.validate_and_compile().unwrap_err().to_string();
            assert!(
                err.contains("pre_commands") && err.contains("runner: local"),
                "got: {err}"
            );
        }

        /// [`LOCAL_MIN`] with `runner: local` replaced by `runner` and group
        /// `g`: pre-commands `a` (no `host`), `b` (`host: true`), `c`
        /// (`host: false`)
        fn with_host_pre_commands(runner: &str) -> CiConfig {
            let yaml = LOCAL_MIN.replace(
                "checks: {}\n",
                "checks:\n  g:\n    pre_commands:\n      - name: a\n        command: x\n      - name: b\n        command: x\n        host: true\n      - name: c\n        command: x\n        host: false\n    checks: {}\n",
            );
            let yaml = yaml.replace("runner: local\n", runner);
            serde_yaml::from_str(&yaml).unwrap()
        }

        /// One warning per `host: true` pre-command under `runner: local`,
        /// naming group and index
        #[test]
        fn test_local_mode_warns_host_pre_command() {
            let config = with_host_pre_commands("runner: local\n");
            let warnings = config.host_pre_command_warnings();
            assert_eq!(warnings, [host_ignored_warning("g", 1)]);
            assert!(
                warnings[0].starts_with("`g.pre_commands[1]` sets `host: true`"),
                "{warnings:?}"
            );
        }

        #[test]
        fn test_docker_mode_host_pre_command_no_warning() {
            let config = with_host_pre_commands("docker:\n  project_dir: .\n  shell: bash\n");
            assert!(config.host_pre_command_warnings().is_empty());
        }
    }

    mod test_expand_env_vars {
        use super::super::expand_env_vars;

        #[test]
        fn no_placeholder_returns_input_unchanged() {
            assert_eq!(expand_env_vars("plain string"), "plain string");
        }

        #[test]
        fn empty_input_returns_empty() {
            assert_eq!(expand_env_vars(""), "");
        }

        #[test]
        fn expands_set_variable() {
            std::env::set_var("CI_TUI_TEST_EXPAND_A", "resolved");
            assert_eq!(
                expand_env_vars("prefix-${CI_TUI_TEST_EXPAND_A}-suffix"),
                "prefix-resolved-suffix"
            );
            std::env::remove_var("CI_TUI_TEST_EXPAND_A");
        }

        // The value reaches `docker run` quoted: an unset var expands to
        // nothing, as the shell did before (#313)
        #[test]
        fn missing_variable_expands_to_nothing() {
            std::env::remove_var("CI_TUI_TEST_EXPAND_MISSING_XYZ");
            let result = expand_env_vars("a-${CI_TUI_TEST_EXPAND_MISSING_XYZ}-b");
            assert_eq!(result, "a--b");
        }

        #[test]
        fn value_holding_a_reference_is_not_expanded_again() {
            std::env::set_var("CI_TUI_TEST_EXPAND_OUTER", "${CI_TUI_TEST_EXPAND_INNER}");
            std::env::set_var("CI_TUI_TEST_EXPAND_INNER", "inner");
            let result = expand_env_vars("${CI_TUI_TEST_EXPAND_OUTER}-${CI_TUI_TEST_EXPAND_INNER}");
            assert_eq!(result, "${CI_TUI_TEST_EXPAND_INNER}-inner");
        }

        #[test]
        fn expands_multiple_placeholders() {
            std::env::set_var("CI_TUI_TEST_EXPAND_X", "one");
            std::env::set_var("CI_TUI_TEST_EXPAND_Y", "two");
            let result = expand_env_vars("${CI_TUI_TEST_EXPAND_X}-${CI_TUI_TEST_EXPAND_Y}");
            assert_eq!(result, "one-two");
            std::env::remove_var("CI_TUI_TEST_EXPAND_X");
            std::env::remove_var("CI_TUI_TEST_EXPAND_Y");
        }

        #[test]
        fn same_placeholder_repeated_is_replaced_each_time() {
            std::env::set_var("CI_TUI_TEST_EXPAND_DUP", "X");
            let result = expand_env_vars("${CI_TUI_TEST_EXPAND_DUP}-${CI_TUI_TEST_EXPAND_DUP}");
            assert_eq!(result, "X-X");
            std::env::remove_var("CI_TUI_TEST_EXPAND_DUP");
        }
    }

    mod test_timeout {
        use super::*;
        use std::io::Write;
        use std::time::Duration;

        /// Local-mode config with one check `c` + one pre-command in group `g`.
        /// `top`, `check`, `pre` are optional `timeout:` values (raw YAML scalars).
        fn yaml(top: Option<&str>, check: Option<&str>, pre: Option<&str>) -> String {
            let t = |v: Option<&str>, indent: &str| {
                v.map(|v| format!("{indent}timeout: {v}\n"))
                    .unwrap_or_default()
            };
            format!(
                "version: 2\nrunner: local\n{}git:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks:\n  g:\n    pre_commands:\n      - name: warmup\n        command: 'true'\n{}    checks:\n      c:\n        name: C\n        command: 'true'\n{}",
                t(top, ""),
                t(pre, "        "),
                t(check, "        "),
            )
        }

        fn parse(yaml: &str) -> CiConfig {
            serde_yaml::from_str(yaml).unwrap()
        }

        fn timeouts(config: &CiConfig) -> (Option<Duration>, Option<Duration>) {
            let group = config.get_group("g").unwrap();
            (group.checks["c"].timeout, group.pre_commands[0].timeout)
        }

        #[rstest]
        #[case("1s", 1)]
        #[case("30s", 30)]
        #[case("10m", 600)]
        #[case("1h", 3600)]
        fn test_check_timeout_parses(#[case] raw: &str, #[case] secs: u64) {
            let config = parse(&yaml(None, Some(raw), None));
            assert_eq!(timeouts(&config).0, Some(Duration::from_secs(secs)));
        }

        #[test]
        fn test_pre_command_timeout_parses() {
            let config = parse(&yaml(None, None, Some("45s")));
            assert_eq!(timeouts(&config).1, Some(Duration::from_secs(45)));
        }

        #[test]
        fn test_no_timeout_anywhere_is_unbounded() {
            assert_eq!(timeouts(&parse(&yaml(None, None, None))), (None, None));
        }

        #[test]
        fn test_global_timeout_is_default_and_item_overrides() {
            let s = Duration::from_secs;
            // Global applies where the item has none
            let config = parse(&yaml(Some("5m"), None, None));
            assert_eq!(timeouts(&config), (Some(s(300)), Some(s(300))));
            // Per-item value wins over global
            let config = parse(&yaml(Some("5m"), Some("10s"), Some("1h")));
            assert_eq!(timeouts(&config), (Some(s(10)), Some(s(3600))));
        }

        #[rstest]
        #[case::check(None, Some("abc"), None, "checks.g.checks.c: `timeout`")]
        #[case::unit(None, Some("10x"), None, "checks.g.checks.c: `timeout`")]
        #[case::zero(None, Some("0s"), None, "checks.g.checks.c: `timeout`")]
        #[case::empty(None, Some("''"), None, "checks.g.checks.c: `timeout`")]
        // Guard: a number is a duration without unit, not a "quote it" error
        #[case::no_unit(None, Some("30"), None, "checks.g.checks.c: `timeout`")]
        #[case::pre(None, None, Some("abc"), "checks.g.pre_commands[0]: `timeout`")]
        #[case::global(Some("-1s"), None, None, "`timeout`: invalid duration")]
        fn test_load_config_rejects_bad_timeout(
            #[case] top: Option<&str>,
            #[case] check: Option<&str>,
            #[case] pre: Option<&str>,
            #[case] path: &str,
        ) {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml(top, check, pre).as_bytes()).unwrap();
            let msg = format!("{:#}", load_config(tmp.path()).unwrap_err());
            assert!(msg.contains(path), "error should name `{path}`: {msg}");
            assert!(msg.contains("duration"), "error should explain: {msg}");
        }
    }

    mod test_discovery_pattern {
        use super::*;
        use std::io::Write;

        /// Local-mode config: check `c` in group `g`, discovery from `src`
        /// with a `path_mapping` strategy, then `grep_search` with `pattern`
        /// (a raw YAML scalar) at `strategies[1]`.
        fn load(pattern: &str) -> Result<CiConfig> {
            let yaml = format!(
                r#"version: 2
runner: local
git: {{base_branch: main, fallback_branch: HEAD~1}}
file_patterns: {{src: {{pattern: '^src/'}}}}
checks:
  g:
    checks:
      c:
        name: C
        command: 't {{files}}'
        triggers:
          test_discovery:
            source_pattern: src
            strategies:
              - {{type: path_mapping, rules: []}}
              - {{type: grep_search, search_dirs: [tests], pattern: {pattern}}}
"#
            );
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml.as_bytes()).unwrap();
            load_config(tmp.path())
        }

        /// Unit-level cases live in `test_discovery`; this is the load path
        #[rstest]
        #[case::unclosed_group(r"'class (Foo|{basename}Test'", "class (Foo|{basename}Test")]
        #[case::escaped_placeholder_brace(r"'\{basename}'", r"\{basename}")]
        #[case::placeholder_in_class(r"'^[{basename}]$'", "^[{basename}]$")]
        fn invalid_regex_fails_load_naming_check_and_pattern(
            #[case] yaml: &str,
            #[case] pattern: &str,
        ) {
            let err = load(yaml).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(
                msg.contains("checks.g.checks.c.triggers.test_discovery.strategies[1]"),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("invalid regex '{pattern}': ")),
                "{msg}"
            );
        }

        #[test]
        fn valid_regex_loads() {
            load(r"'class\s+\w*{basename}Test'").unwrap();
        }
    }

    mod test_error_pattern {
        use super::*;
        use std::io::Write;

        /// Local-mode config with one check `c` in group `g`; `pattern` is an
        /// optional raw YAML `error_pattern:` scalar.
        fn yaml(pattern: Option<&str>) -> String {
            let extra = pattern
                .map(|p| format!("        error_pattern: {p}\n"))
                .unwrap_or_default();
            format!(
                "version: 2\nrunner: local\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n{extra}"
            )
        }

        fn check(yaml: &str) -> CheckDefinition {
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            config.get_group("g").unwrap().checks["c"].clone()
        }

        #[rstest]
        #[case("error: mismatched types")]
        #[case("Error: cannot open file")]
        #[case("ERROR in ./src/app.ts")]
        #[case("FAIL src/app.test.ts")]
        #[case("test foo ... FAILED")]
        #[case("thread 'main' panicked at src/main.rs:3:5")]
        #[case("PHP Fatal: Uncaught Exception in Foo.php")]
        #[case("Traceback (most recent call last):")]
        #[case("RuntimeException: boom")]
        #[case("error[E0308]: mismatched types")]
        #[case("PHP Fatal error:  Uncaught Error: Call to undefined function")]
        #[case("Unhandled Exception")]
        fn default_pattern_matches_error_lines(#[case] line: &str) {
            assert!(default_error_regex().is_match(line), "{line}");
        }

        #[rstest]
        #[case("test result: ok. 12 passed")]
        #[case("Compiling ci-tui v0.4.0")]
        #[case("error_reporting(E_ALL);")]
        #[case("── stderr ──")]
        #[case("terrorism")]
        #[case("failures: none")]
        #[case("M src/Error.php")]
        #[case("Found 0 error(s)")]
        #[case("src/FooException.php")]
        fn default_pattern_skips_normal_lines(#[case] line: &str) {
            assert!(!default_error_regex().is_match(line), "{line}");
        }

        #[test]
        fn omitted_uses_default() {
            let c = check(&yaml(None));
            assert!(c.error_pattern.is_none());
            assert_eq!(c.error_regex().as_str(), default_error_regex().as_str());
        }

        #[test]
        fn custom_pattern_overrides_default() {
            let c = check(&yaml(Some("'^E\\d+'")));
            assert!(c.error_regex().is_match("E0308 mismatched"));
            assert!(!c.error_regex().is_match("error: mismatched"));
        }

        #[test]
        fn invalid_pattern_rejected_at_load() {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml(Some("'[invalid'")).as_bytes()).unwrap();
            let msg = format!("{:#}", load_config(tmp.path()).unwrap_err());
            assert!(msg.contains("checks.g.checks.c"), "names the check: {msg}");
            assert!(
                msg.contains("`error_pattern`") && msg.contains("[invalid"),
                "names field + pattern: {msg}"
            );
        }
    }

    mod test_files_filter {
        use super::*;
        use std::io::Write;

        /// Local-mode config with one `src`-triggered check `c` in group `g`;
        /// `filter` is an optional raw YAML `files_filter:` scalar.
        fn yaml(filter: Option<&str>) -> String {
            let extra = filter
                .map(|f| format!("          files_filter: {f}\n"))
                .unwrap_or_default();
            format!(
                "version: 2\nrunner: local\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns:\n  src: {{ pattern: 'x' }}\nchecks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n        triggers:\n          file_pattern: src\n{extra}"
            )
        }

        fn triggers(yaml: &str) -> CheckTriggers {
            let config: CiConfig = serde_yaml::from_str(yaml).unwrap();
            let check = &config.get_group("g").unwrap().checks["c"];
            check.triggers.clone().unwrap()
        }

        #[test]
        fn omitted_is_none() {
            assert!(triggers(&yaml(None)).files_filter.is_none());
        }

        #[test]
        fn inline_regex_is_compiled() {
            let filter = triggers(&yaml(Some("'Test\\.php$'"))).files_filter.unwrap();
            assert!(filter.is_match("tests/FooTest.php"));
            assert!(!filter.is_match("tests/Fixtures/Foo/valid_case.php"));
        }

        #[test]
        fn invalid_regex_rejected_at_load() {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml(Some("'[invalid'")).as_bytes()).unwrap();
            let msg = format!("{:#}", load_config(tmp.path()).unwrap_err());
            assert!(msg.contains("checks.g.checks.c"), "names the check: {msg}");
            assert!(
                msg.contains("`files_filter`") && msg.contains("[invalid"),
                "names field + pattern: {msg}"
            );
        }

        #[test]
        fn without_file_pattern_or_test_discovery_rejected_at_load() {
            let yaml = yaml(Some("'Test'")).replace("          file_pattern: src\n", "");
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml.as_bytes()).unwrap();
            let msg = format!("{:#}", load_config(tmp.path()).unwrap_err());
            assert!(
                msg.contains("checks.g.checks.c.triggers.files_filter: needs"),
                "got: {msg}"
            );
        }
    }

    mod test_max_output_lines {
        use super::*;

        /// Minimal local-mode config; `max_output_lines` line optional.
        fn yaml(max_output_lines: Option<usize>) -> String {
            let extra = max_output_lines
                .map(|n| format!("max_output_lines: {n}\n"))
                .unwrap_or_default();
            format!(
                "version: 2\nrunner: local\n{extra}git:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks: {{}}\n"
            )
        }

        #[test]
        fn defaults_when_omitted() {
            let config: CiConfig = serde_yaml::from_str(&yaml(None)).unwrap();
            assert_eq!(config.max_output_lines, DEFAULT_MAX_OUTPUT_LINES);
        }

        #[test]
        fn custom_value_is_applied() {
            let config: CiConfig = serde_yaml::from_str(&yaml(Some(500))).unwrap();
            assert_eq!(config.max_output_lines, 500);
        }
    }

    mod test_notify {
        use super::*;

        const YAML: &str = "version: 2\nrunner: local\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";

        #[test]
        fn off_when_omitted() {
            let config: CiConfig = serde_yaml::from_str(YAML).unwrap();
            assert!(!config.notify);
        }

        #[test]
        fn on_when_set() {
            let config: CiConfig = serde_yaml::from_str(&format!("{YAML}notify: true\n")).unwrap();
            assert!(config.notify);
        }

        #[test]
        fn not_in_cache_text() {
            let with_notify = format!("{YAML}notify: true\n");
            assert_eq!(cache_text(&with_notify), cache_text(YAML));
            let jobs = format!("{YAML}max_parallel: 2\n");
            assert_ne!(cache_text(&jobs), cache_text(YAML));
        }
    }

    mod test_max_parallel {
        use super::*;
        use std::io::Write;
        use std::num::NonZeroUsize;

        /// Local-mode config with parallel group `g`; optional top-level and
        /// group `max_parallel` lines.
        fn yaml(global: Option<&str>, group: Option<&str>) -> String {
            let global = global
                .map(|n| format!("max_parallel: {n}\n"))
                .unwrap_or_default();
            let group = group
                .map(|n| format!("    max_parallel: {n}\n"))
                .unwrap_or_default();
            format!(
                "version: 2\nrunner: local\n{global}git:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {{}}\nchecks:\n  g:\n    parallel: true\n{group}    checks:\n      c:\n        name: C\n        command: 'true'\n"
            )
        }

        fn nz(n: usize) -> Option<NonZeroUsize> {
            NonZeroUsize::new(n)
        }

        #[test]
        fn parses_global_and_group() {
            let config: CiConfig = serde_yaml::from_str(&yaml(Some("4"), Some("2"))).unwrap();
            assert_eq!(config.max_parallel, nz(4));
            assert_eq!(config.get_group("g").unwrap().max_parallel, nz(2));
        }

        #[test]
        fn omitted_is_none() {
            let config: CiConfig = serde_yaml::from_str(&yaml(None, None)).unwrap();
            assert_eq!(config.max_parallel, None);
            assert_eq!(config.get_group("g").unwrap().max_parallel, None);
        }

        #[rstest]
        #[case::global_zero(Some("0"), None)]
        #[case::group_zero(None, Some("0"))]
        fn invalid_is_config_error(#[case] global: Option<&str>, #[case] group: Option<&str>) {
            let mut tmp = tempfile::NamedTempFile::new().unwrap();
            tmp.write_all(yaml(global, group).as_bytes()).unwrap();
            let err = load_config(tmp.path()).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            assert!(format!("{err:#}").contains("max_parallel"), "{err:#}");
        }

        #[rstest]
        #[case::global_only(nz(3), None, 3)]
        #[case::group_below_global(nz(4), nz(2), 2)]
        #[case::group_above_global(nz(2), nz(8), 2)]
        #[case::group_equal_global(nz(2), nz(2), 2)]
        fn resolves_limit(
            #[case] global: Option<NonZeroUsize>,
            #[case] group: Option<NonZeroUsize>,
            #[case] expected: usize,
        ) {
            assert_eq!(parallel_limit(global, group).get(), expected);
        }

        #[rstest]
        #[case::global(nz(usize::MAX), None)]
        #[case::group(None, nz(usize::MAX))]
        #[case::both(nz(usize::MAX), nz(usize::MAX))]
        fn huge_limit_clamped_to_semaphore_max(
            #[case] global: Option<NonZeroUsize>,
            #[case] group: Option<NonZeroUsize>,
        ) {
            let max = tokio::sync::Semaphore::MAX_PERMITS;
            let limit = parallel_limit(global, group).get();
            assert!(limit <= max, "{limit} > {max}");
            if global.is_some() {
                assert_eq!(limit, max);
            }
        }

        #[test]
        fn defaults_to_cpu_count() {
            let cpus = std::thread::available_parallelism().unwrap().get();
            assert_eq!(parallel_limit(None, None).get(), cpus);
            assert_eq!(parallel_limit(None, nz(cpus + 5)).get(), cpus);
        }

        #[test]
        fn group_limit_applies_under_global() {
            let config: CiConfig = serde_yaml::from_str(&yaml(Some("4"), Some("2"))).unwrap();
            assert_eq!(config.group_parallel_limit(config.get_group("g")), 2);
            assert_eq!(config.group_parallel_limit(None), 4);
        }
    }

    mod test_local_overrides {
        use super::test_strict_strings::assert_rejected;
        use super::*;

        const HEAD: &str = "version: 2\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\n";

        /// Compose-mode base config (service `app`, env `A`, `B`)
        fn compose() -> String {
            format!("{HEAD}docker:\n  project_dir: .\n  shell: sh\n  env: {{A: base, B: base}}\n")
        }

        /// Local-mode base config (env `A`, `B`)
        fn local_runner() -> String {
            format!("{HEAD}runner: local\nlocal:\n  env: {{A: base, B: base}}\n")
        }

        /// Dir with `ci-tui.yaml` = `base` and, if given, `ci-tui.local.yaml` = `local`
        fn project(base: &str, local: Option<&str>) -> tempfile::TempDir {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("ci-tui.yaml"), base).unwrap();
            if let Some(local) = local {
                std::fs::write(dir.path().join(LOCAL_CONFIG_FILE), local).unwrap();
            }
            dir
        }

        pub(super) fn load(base: &str, local: Option<&str>) -> Result<CiConfig> {
            load_config(&project(base, local).path().join("ci-tui.yaml"))
        }

        pub(super) fn env(map: &HashMap<String, String>) -> Vec<(&str, &str)> {
            let mut env: Vec<_> = map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            env.sort();
            env
        }

        #[test]
        fn merges_docker_service_env_and_settings() {
            let local = "docker:\n  service: mine\n  env: {B: local, C: local}\nmax_parallel: 2\nnotify: true\n";
            let config = load(&compose(), Some(local)).unwrap();
            let docker = config.docker().unwrap();
            let DockerMode::Compose(compose) = &docker.mode else {
                panic!("compose mode expected");
            };
            assert_eq!(compose.service, "mine");
            assert_eq!(
                env(&docker.env),
                [("A", "base"), ("B", "local"), ("C", "local")]
            );
            assert_eq!(config.max_parallel, NonZeroUsize::new(2));
            assert!(config.notify);
        }

        #[test]
        fn merges_local_env() {
            let config = load(&local_runner(), Some("local:\n  env: {B: local}\n")).unwrap();
            let ExecTarget::Local(local) = &config.runner else {
                panic!("local runner expected");
            };
            assert_eq!(env(&local.env), [("A", "base"), ("B", "local")]);
            assert_eq!(local.shell, "bash", "base keys kept");
        }

        #[test]
        fn docker_overrides_ignored_without_docker_section() {
            let local = "docker:\n  env: {X: y}\nmax_parallel: 2\n";
            let config = load(&local_runner(), Some(local)).unwrap();
            assert!(config.docker().is_none());
            assert_eq!(config.max_parallel, NonZeroUsize::new(2));
        }

        #[test]
        fn docker_overrides_ignored_under_local_runner() {
            let base = format!(
                "{HEAD}runner: local\nlocal:\n  env: {{A: base}}\ndocker:\n  project_dir: .\n  shell: sh\n"
            );
            let local = "docker:\n  service: mine\n  env: {X: y}\n";
            let config = load(&base, Some(local)).unwrap();
            assert!(config.docker().is_none());
            assert_eq!(env(config.runner.env()), [("A", "base")]);
        }

        #[test]
        fn local_env_override_ignored_under_docker_runner() {
            let config = load(&compose(), Some("local:\n  env: {X: y}\n")).unwrap();
            let docker = config.docker().expect("docker runner");
            assert_eq!(env(&docker.env), [("A", "base"), ("B", "base")]);
        }

        #[test]
        fn wrong_mode_service_rejected_under_local_runner() {
            // Ignored, but the mode rules still apply to the merged section
            let base = format!("{HEAD}runner: local\ndocker:\n  image: img\n  shell: sh\n");
            let err = load(&base, Some("docker:\n  service: app\n")).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(msg.contains("`docker.service` is not allowed"), "{msg}");
            assert!(msg.contains(LOCAL_CONFIG_FILE), "{msg}");
        }

        #[test]
        fn overrides_keep_plain_scalars_as_written() {
            // Applying overrides must not round-trip the config through a
            // `Value` (would turn `1.10` into `1.1`, #311)
            let base = format!(
                "{BASE}runner: local\nlocal:\n  env: {{1.10: original}}\nchecks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n        env: {{V: '1.10'}}\n"
            );
            let config = load(&base, Some("max_parallel: 1\n")).unwrap();
            assert_eq!(env(config.runner.env()), [("1.10", "original")]);
            assert_eq!(config.checks["g"].checks["c"].env["V"], "1.10");
            assert_eq!(config.max_parallel, NonZeroUsize::new(1));
        }

        /// Every string field / env value of [`LocalOverrides`]: `local.env`,
        /// `docker.env`, `docker.service`
        #[rstest]
        #[case::local_env(
            local_runner(),
            "local:\n  env: {PORT: 8080}\n",
            "local.env.PORT",
            "integer `8080`",
            2
        )]
        #[case::docker_env(
            compose(),
            "docker:\n  env:\n    V: 1.10\n",
            "docker.env.V",
            "number `1.1`",
            3
        )]
        #[case::docker_env_null(compose(), "docker:\n  env:\n    N:\n", "docker.env.N", "null", 3)]
        #[case::docker_service(
            compose(),
            "docker:\n  service: true\n",
            "docker.service",
            "boolean `true`",
            2
        )]
        fn non_string_values_rejected_naming_local_file(
            #[case] base: String,
            #[case] local: &str,
            #[case] path: &str,
            #[case] found: &str,
            #[case] line: usize,
        ) {
            let msg = assert_rejected(&base, Some(local), path, found);
            assert!(
                msg.contains(&format!(" at line {line} ")),
                "has the line: {msg}"
            );
        }

        #[test]
        fn quoted_values_in_local_file_keep_their_text() {
            let local = "docker:\n  service: '1.10'\n  env: {B: '0o17'}\n";
            let config = load(&compose(), Some(local)).unwrap();
            assert_eq!(super::compose(&config).service, "1.10");
            assert_eq!(config.docker().unwrap().env["B"], "0o17");
        }

        #[rstest]
        #[case::missing(None)]
        #[case::empty(Some(""))]
        #[case::comments_only(Some("# nothing yet\n"))]
        fn absent_or_empty_changes_nothing(#[case] local: Option<&str>) {
            let config = load(&compose(), local).unwrap();
            let base = load(&compose(), None).unwrap();
            assert_eq!(config.source_hash, base.source_hash);
            assert_eq!(config.max_parallel, None);
        }

        #[rstest]
        #[case::checks("checks: {}\n", "checks")]
        #[case::git("git:\n  base_branch: dev\n", "git")]
        #[case::runner("runner: local\n", "runner")]
        #[case::docker_shell("docker:\n  shell: bash\n", "shell")]
        #[case::docker_project_dir("docker:\n  project_dir: /x\n", "project_dir")]
        #[case::docker_image("docker:\n  image: img\n", "image")]
        #[case::local_shell("local:\n  shell: zsh\n", "shell")]
        #[case::wrong_type_max_parallel("max_parallel: lots\n", "max_parallel")]
        #[case::zero_max_parallel("max_parallel: 0\n", "max_parallel")]
        #[case::wrong_type_notify("notify: maybe\n", "notify")]
        #[case::wrong_type_env("docker:\n  env: [A]\n", "env")]
        #[case::invalid_yaml("docker: [unclosed\n", "")]
        #[case::not_a_map("- notify\n", "")]
        fn rejected_naming_local_file(#[case] local: &str, #[case] key: &str) {
            let err = load(&compose(), Some(local)).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(
                msg.contains(LOCAL_CONFIG_FILE),
                "names the local file: {msg}"
            );
            assert!(msg.contains(key), "names `{key}`: {msg}");
        }

        #[test]
        fn wrong_mode_service_rejected_by_mode_rules() {
            let base = format!("{HEAD}docker:\n  image: img\n  shell: sh\n");
            let err = load(&base, Some("docker:\n  service: app\n")).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`docker.service` is not allowed with `docker.image`"),
                "{msg}"
            );
            assert!(msg.contains(LOCAL_CONFIG_FILE), "{msg}");
        }

        /// Edge case: local-mode base without `file_patterns` / `checks`,
        /// each duplicate case adds its own
        const GIT: &str =
            "version: 2\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nrunner: local\n";
        const CHECK: &str = "        name: C\n        command: 'true'\n";

        /// `GIT` plus `rest`
        fn with_git(rest: &str) -> String {
            format!("{GIT}{rest}")
        }

        #[rstest]
        #[case::check_id_in_group(
            with_git(&format!("file_patterns: {{}}\nchecks:\n  g:\n    checks:\n      lint:\n{CHECK}      lint:\n{CHECK}")),
            "lint"
        )]
        #[case::group_name(
            with_git(&format!("file_patterns: {{}}\nchecks:\n  g:\n    checks:\n      a:\n{CHECK}  g:\n    checks:\n      b:\n{CHECK}")),
            "g"
        )]
        #[case::file_patterns_key(
            with_git("file_patterns:\n  rs:\n    pattern: a\n  rs:\n    pattern: b\nchecks: {}\n"),
            "rs"
        )]
        #[case::local_env_key(
            format!("{HEAD}runner: local\nlocal:\n  env:\n    A: x\n    A: y\n"),
            "A"
        )]
        #[case::docker_env_key(
            format!("{HEAD}docker:\n  project_dir: .\n  shell: sh\n  env:\n    A: x\n    A: y\n"),
            "A"
        )]
        fn duplicate_keys_rejected_naming_config_file(
            #[case] base: String,
            #[case] key: &str,
            #[values(None, Some("notify: true\n"))] local: Option<&str>,
        ) {
            let err = load(&base, local).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(msg.contains("ci-tui.yaml"), "names the file: {msg}");
            assert!(
                !msg.contains(LOCAL_CONFIG_FILE),
                "blames the config, not the local file: {msg}"
            );
            assert!(
                msg.contains(&format!("duplicate entry with key \"{key}\"")),
                "names `{key}`: {msg}"
            );
            assert!(msg.contains(" line "), "has a line: {msg}");
        }

        #[rstest]
        #[case::docker_env(compose(), "docker:\n  env:\n    X: a\n    X: b\n")]
        #[case::local_env(local_runner(), "local:\n  env:\n    X: a\n    X: b\n")]
        fn duplicate_keys_in_local_file_rejected_naming_it(
            #[case] base: String,
            #[case] local: &str,
        ) {
            let err = load(&base, Some(local)).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(
                msg.contains(LOCAL_CONFIG_FILE),
                "names the local file: {msg}"
            );
            assert!(
                msg.contains("duplicate entry with key \"X\""),
                "names `X`: {msg}"
            );
            assert!(msg.contains(" line "), "has a line: {msg}");
        }

        #[test]
        fn plain_text_scalars_kept_verbatim_without_overrides() {
            // Guard: the duplicate check must not round-trip the config
            // through a `Value`; `010` is a string to serde_yaml, kept as
            // written (loader behaviour; docs still say to quote it)
            let base = format!(
                "{HEAD}docker:\n  project_dir: .\n  shell: sh\n  env: {{W: 010, Y: yes}}\n"
            );
            let env = load(&base, None).unwrap().docker().unwrap().env.clone();
            assert_eq!(env["W"], "010");
            assert_eq!(env["Y"], "yes");
        }

        /// Edge case: base config without `checks:` (each case adds its own)
        const BASE: &str =
            "version: 2\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\n";

        /// Keys that can never be env entries, as YAML double-quoted scalars
        /// (the same text as their Debug form in errors)
        const BAD_KEYS: [&str; 3] = ["\"\"", "\"A=B\"", "\"A\\0B\""];

        /// Assert `err` is a config error naming `location` (serde path of
        /// the map's parent), `what`, `file` and a line
        fn assert_env_error(err: &anyhow::Error, location: &str, what: &str, file: &str) {
            assert_eq!(crate::exit::code_for(err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(msg.contains(&format!("{location}: `env`: ")), "{msg}");
            assert!(msg.contains(what), "{msg}");
            assert!(msg.contains(file), "{msg}");
            assert!(msg.contains(" line "), "{msg}");
        }

        #[rstest]
        #[case::local_env("runner: local\nlocal:\n  env: {K: x}\nchecks: {}\n", "local")]
        #[case::local_env_of_docker_runner(
            "docker:\n  project_dir: .\n  shell: sh\nlocal:\n  env: {K: x}\nchecks: {}\n",
            "local"
        )]
        #[case::docker_env(
            "docker:\n  project_dir: .\n  shell: sh\n  env: {K: x}\nchecks: {}\n",
            "docker"
        )]
        #[case::docker_env_of_local_runner(
            "runner: local\ndocker:\n  image: img\n  shell: sh\n  env: {K: x}\nchecks: {}\n",
            "docker"
        )]
        #[case::check_env(
            "runner: local\nchecks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n        env: {K: x}\n",
            "checks.g.checks.c"
        )]
        #[case::pre_command_env(
            "runner: local\nchecks:\n  g:\n    pre_commands:\n      - name: a\n        command: 'true'\n      - name: b\n        command: 'true'\n        env: {Z: y, K: x}\n    checks: {}\n",
            "checks.g.pre_commands[1]"
        )]
        fn bad_env_key_rejected_naming_config_file(
            #[case] rest: &str,
            #[case] location: &str,
            #[values(BAD_KEYS[0], BAD_KEYS[1], BAD_KEYS[2])] key: &str,
        ) {
            let base = format!("{BASE}{}", rest.replace('K', key));
            let err = load(&base, None).expect_err("bad env key rejected");
            assert_env_error(&err, location, &format!("key {key}"), "ci-tui.yaml");
        }

        #[test]
        fn bad_env_key_in_config_file_does_not_blame_local_file() {
            let base =
                format!("{BASE}runner: local\nlocal:\n  env: {{\"A=B\": x}}\nchecks: {{}}\n");
            let err = load(&base, Some("notify: true\n")).expect_err("bad env key rejected");
            assert_env_error(&err, "local", "key \"A=B\"", "ci-tui.yaml");
            assert!(!format!("{err:#}").contains(LOCAL_CONFIG_FILE), "{err:#}");
        }

        #[rstest]
        #[case::docker_env(compose(), "docker:\n  env: {K: x}\n", "docker")]
        #[case::local_env(local_runner(), "local:\n  env: {K: x}\n", "local")]
        #[case::ignored_docker_env(local_runner(), "docker:\n  env: {K: x}\n", "docker")]
        fn bad_env_key_in_local_file_rejected_naming_it(
            #[case] base: String,
            #[case] local: &str,
            #[case] location: &str,
            #[values(BAD_KEYS[0], BAD_KEYS[1], BAD_KEYS[2])] key: &str,
        ) {
            let local = local.replace('K', key);
            let err = load(&base, Some(&local)).expect_err("bad env key rejected");
            assert_env_error(&err, location, &format!("key {key}"), LOCAL_CONFIG_FILE);
        }

        #[rstest]
        #[case::config_file(
            format!("{BASE}runner: local\nchecks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n        env: {{A: \"x\\0y\"}}\n"),
            None,
            "checks.g.checks.c",
            "ci-tui.yaml"
        )]
        #[case::local_file(
            compose(),
            Some("docker:\n  env: {A: \"x\\0y\"}\n"),
            "docker",
            LOCAL_CONFIG_FILE
        )]
        fn nul_in_env_value_rejected_naming_key(
            #[case] base: String,
            #[case] local: Option<&str>,
            #[case] location: &str,
            #[case] file: &str,
        ) {
            let err = load(&base, local).expect_err("NUL value rejected");
            assert_env_error(&err, location, "value of key \"A\" contains NUL", file);
        }

        #[rstest]
        #[case::config_file(
            format!("{BASE}runner: local\nlocal:\n  env: {{1: first, \"1\": second}}\nchecks: {{}}\n"),
            None,
            "ci-tui.yaml"
        )]
        #[case::local_file(
            local_runner(),
            Some("local:\n  env: {1: a, \"1\": b}\n"),
            LOCAL_CONFIG_FILE
        )]
        fn env_keys_equal_as_strings_rejected(
            #[case] base: String,
            #[case] local: Option<&str>,
            #[case] file: &str,
        ) {
            // `1` and `"1"` are different YAML keys, the same env key
            let err = load(&base, local).expect_err("duplicate env key rejected");
            assert_env_error(&err, "local", "duplicate entry with key \"1\"", file);
        }

        #[test]
        fn non_identifier_env_keys_load() {
            // Guard: anything an env entry can hold stays valid
            let keys = "{A.B: x, A-B: x, 1A: x, \"-A\": x, A B: x, ü: x, \"K'$(x)\": x}";
            let base = format!("{HEAD}runner: local\nlocal:\n  env: {keys}\n");
            let config = load(&base, Some(&format!("local:\n  env: {keys}\n"))).unwrap();
            assert_eq!(config.runner.env().len(), 7);
        }

        #[rstest]
        #[case::service("docker:\n  service: mine\n", false)]
        #[case::env("docker:\n  env: {A: local}\n", false)]
        #[case::same_env("docker:\n  env: {A: base}\n", false)]
        #[case::max_parallel("max_parallel: 2\n", false)]
        #[case::ui_only_notify("notify: true\n", true)]
        fn cache_hash_covers_overrides(#[case] local: &str, #[case] same: bool) {
            let base = load(&compose(), None).unwrap().source_hash;
            let merged = load(&compose(), Some(local)).unwrap().source_hash;
            assert_eq!(merged == base, same, "{local}");
        }

        /// Compose-mode base config with `docker.env` `{<key>: v}`: a plain
        /// scalar key (values must be strings since #338; keys are not)
        fn docker_env(key: &str) -> String {
            format!("{HEAD}docker:\n  project_dir: .\n  shell: sh\n  env: {{{key}: v}}\n")
        }

        /// `compose()` plus top-level `line`
        fn compose_with(line: &str) -> String {
            format!("{}{line}\n", compose())
        }

        #[rstest]
        #[case::float(docker_env("1.10"), docker_env("1.1"))]
        #[case::hex(docker_env("0x1F"), docker_env("31"))]
        #[case::empty_vs_tilde(compose_with("max_parallel:"), compose_with("max_parallel: ~"))]
        #[case::tilde_vs_null(compose_with("max_parallel: ~"), compose_with("max_parallel: null"))]
        fn scalar_text_changes_hash(
            #[case] before: String,
            #[case] after: String,
            #[values(None, Some("max_parallel: 2\n"))] local: Option<&str>,
        ) {
            let before = load(&before, local).unwrap().source_hash;
            let after = load(&after, local).unwrap().source_hash;
            assert_ne!(before, after, "same text as written hashes alike");
        }

        #[test]
        fn local_env_text_changes_hash() {
            // Guard: the typed overrides keep `'1.10'` as written
            let hash = |v: &str| {
                let local = format!("local:\n  env: {{A: '{v}'}}\n");
                load(&local_runner(), Some(&local)).unwrap().source_hash
            };
            assert_ne!(hash("1.10"), hash("1.1"));
        }

        #[rstest]
        #[case::last(compose_with("notify: true"))]
        #[case::off(compose_with("notify: false"))]
        #[case::first(format!("notify: true\n{}", compose()))]
        #[case::trailing_comment(compose_with("notify: true # ping me"))]
        #[case::value_on_next_line(compose_with("notify:\n  true"))]
        #[case::double_quoted_key(compose_with("\"notify\": false"))]
        #[case::single_quoted_key(compose_with("'notify': false"))]
        #[case::space_before_colon(compose_with("notify : true"))]
        fn base_notify_not_hashed(#[case] base: String) {
            // `notify` is UI-only
            let config = load(&base, None).unwrap();
            assert_eq!(
                config.source_hash,
                load(&compose(), None).unwrap().source_hash
            );
        }

        fn notify_hash(notify: &str) -> u64 {
            load(&compose_with(notify), None).unwrap().source_hash
        }

        #[test]
        fn comment_in_notify_entry_hashed() {
            let hash = notify_hash;
            assert_ne!(
                hash("notify: true\n  # first"),
                hash("notify: true\n  # second"),
                "comment edit counts"
            );
        }

        #[test]
        fn notify_value_after_comment_not_hashed() {
            let hash = notify_hash;
            assert_eq!(
                hash("notify:\n# note\n  true"),
                hash("notify:\n# note\n  false"),
                "value cut around the comment"
            );
        }

        #[rstest]
        #[case::notify("notify: true\n", true)]
        #[case::empty_mapping("{}\n", false)]
        #[case::ignored_docker("docker:\n  env: {X: y}\n", false)]
        fn nothing_to_merge_keeps_text_parse(#[case] local: &str, #[case] notify: bool) {
            // #311 kept out: no merge, so no `Value` round trip of the config
            // (values are strings since #338; a plain-scalar key still is not)
            let base = format!("{HEAD}runner: local\nlocal:\n  env: {{1.10: x}}\n");
            let config = load(&base, Some(local)).unwrap();
            let ExecTarget::Local(runner) = &config.runner else {
                panic!("local runner expected");
            };
            assert_eq!(runner.env["1.10"], "x");
            assert_eq!(config.notify, notify);
            assert_eq!(config.source_hash, load(&base, None).unwrap().source_hash);
        }

        #[rstest]
        #[case::with_max_parallel("max_parallel: 2\n")]
        #[case::with_env("docker:\n  env: {A: local}\n")]
        fn local_notify_not_hashed(#[case] local: &str) {
            // Guard: `notify` next to hashed overrides stays out
            let hash = |local: &str| load(&compose(), Some(local)).unwrap().source_hash;
            assert_eq!(hash(&format!("{local}notify: true\n")), hash(local));
        }

        #[test]
        fn comment_edit_changes_hash() {
            let commented = format!("# CI checks\n{}", compose());
            let hash = load(&commented, None).unwrap().source_hash;
            assert_ne!(hash, load(&compose(), None).unwrap().source_hash);
        }

        #[test]
        fn ignored_docker_overrides_not_hashed() {
            // Guard: without a `docker:` section they change nothing
            let local = load(&local_runner(), Some("docker:\n  env: {X: y}\n")).unwrap();
            assert_eq!(
                local.source_hash,
                load(&local_runner(), None).unwrap().source_hash
            );
        }

        #[rstest]
        #[case::one_line(" ")]
        #[case::notify_line_closes_mapping("\n")]
        fn unverifiable_notify_strip_hashes_full_text(#[case] before_notify: &str) {
            // Edge case: flow-style top-level mapping; cutting its
            // `notify: ..}` line would leave unparsable YAML
            let flow = |notify: bool| {
                format!(
                    "{{version: 2, runner: local, git: {{base_branch: main, fallback_branch: HEAD~1}}, file_patterns: {{}}, checks: {{}},{before_notify}notify: {notify}}}\n"
                )
            };
            let on = load(&flow(true), None).unwrap();
            assert!(on.notify);
            let off = load(&flow(false), None).unwrap();
            assert_ne!(on.source_hash, off.source_hash, "full text hashed");
        }
    }

    /// #338: string fields and env values take only YAML strings
    mod test_strict_strings {
        use super::test_local_overrides::{env, load};
        use super::*;

        /// Edge case: compose config with every env map (`docker`, `local`,
        /// check, pre-command); the cases replace an entry or a field
        const BASE: &str = "version: 2
docker: {project_dir: ., shell: sh, env: {D: d}}
local: {env: {L: l}}
git: {base_branch: main, fallback_branch: HEAD~1}
file_patterns: {src: {pattern: x}}
checks:
  g:
    pre_commands:
      - name: Init
        command: init
        env: {P: p}
    checks:
      c:
        name: Check
        command: check
        env: {C: c}
";

        /// `load(yaml, local)` fails with exit 2 naming `path`, what it
        /// `found`, the line, the quote hint and the local file if given;
        /// the error text
        pub(super) fn assert_rejected(
            yaml: &str,
            local: Option<&str>,
            path: &str,
            found: &str,
        ) -> String {
            let err = load(yaml, local).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("{path}: expected a string, found {found}")),
                "names `{path}` and `{found}`: {msg}"
            );
            assert!(msg.contains(" at line "), "has the line: {msg}");
            assert!(msg.contains("quote the value"), "says to quote: {msg}");
            if local.is_some() {
                assert!(
                    msg.contains(LOCAL_CONFIG_FILE),
                    "names the local file: {msg}"
                );
            }
            msg
        }

        #[rstest]
        fn non_string_env_value_rejected(
            #[values(
                ("D: d", "docker.env"),
                ("L: l", "local.env"),
                ("C: c", "checks.g.checks.c.env"),
                ("P: p", "checks.g.pre_commands[0].env")
            )]
            at: (&str, &str),
            #[values(
                ("8080", "integer `8080`"),
                ("true", "boolean `true`"),
                ("1.10", "number `1.1`"),
                ("~", "null"),
                ("", "null"),
                // Past u64: serde_yaml reports it as u128
                ("123456789012345678901", "integer `123456789012345678901`")
            )]
            value: (&str, &str),
        ) {
            let yaml = BASE.replace(at.0, &format!("PORT: {}", value.0));
            assert_rejected(&yaml, None, &format!("{}.PORT", at.1), value.1);
        }

        #[rstest]
        #[case::check_name("name: Check", "name: 1.50", "checks.g.checks.c.name", "number `1.5`")]
        #[case::check_command(
            "command: check",
            "command: 123",
            "checks.g.checks.c.command",
            "integer `123`"
        )]
        #[case::pre_command_name(
            "name: Init",
            "name: 1.50",
            "checks.g.pre_commands[0].name",
            "number `1.5`"
        )]
        #[case::pre_command_command(
            "command: init",
            "command: 123",
            "checks.g.pre_commands[0].command",
            "integer `123`"
        )]
        fn non_string_name_or_command_rejected(
            #[case] from: &str,
            #[case] to: &str,
            #[case] path: &str,
            #[case] found: &str,
        ) {
            assert_rejected(&BASE.replace(from, to), None, path, found);
        }

        /// Check `c` discovering tests from `src` with `strategy` (flow YAML)
        fn with_strategy(strategy: &str) -> String {
            let triggers = format!(
                "        triggers:\n          test_discovery:\n            source_pattern: src\n            strategies:\n              - {strategy}\n"
            );
            BASE.replace("        env: {C: c}\n", &triggers)
        }

        /// Strategy fields are named by their full path, as anywhere else
        #[rstest]
        #[case::grep_pattern(
            "{type: grep_search, search_dirs: [t], pattern: 123}",
            "[0].pattern",
            "integer `123`"
        )]
        #[case::grep_pattern_past_u64(
            "{type: grep_search, search_dirs: [t], pattern: 123456789012345678901}",
            "[0].pattern",
            "integer `123456789012345678901`"
        )]
        #[case::grep_search_dirs(
            "{type: grep_search, search_dirs: [t, 1], pattern: x}",
            "[0].search_dirs[1]",
            "integer `1`"
        )]
        #[case::mapping_source(
            "{type: path_mapping, rules: [{source: 1.5, tests: [t]}]}",
            "[0].rules[0].source",
            "number `1.5`"
        )]
        fn non_string_in_strategy_rejected_naming_path(
            #[case] strategy: &str,
            #[case] at: &str,
            #[case] found: &str,
        ) {
            let path = format!("checks.g.checks.c.triggers.test_discovery.strategies{at}");
            assert_rejected(&with_strategy(strategy), None, &path, found);
        }

        /// Regression (#375 review): a bad value in a later strategy / rule
        /// is reported at its own path and line, not the first strategy's
        #[test]
        fn non_string_in_later_strategy_reports_its_line() {
            // Edge case: block style, so each value has its own line
            let strategies = "{type: grep_search, search_dirs: [t], pattern: x}
              - type: path_mapping
                rules:
                  - source: a
                    tests: [a]
                  - source: b
                    tests:
                      - b
                      - true";
            let yaml = with_strategy(strategies);
            let line = yaml.lines().position(|l| l.ends_with("- true")).unwrap() + 1;
            let path = "checks.g.checks.c.triggers.test_discovery.strategies[1].rules[1].tests[1]";
            let msg = assert_rejected(&yaml, None, path, "boolean `true`");
            assert!(
                msg.contains(&format!(" at line {line} ")),
                "line {line}: {msg}"
            );
        }

        /// Guard: the per-type keys still apply to strategies
        #[rstest]
        #[case::missing_type("{rules: []}", "missing field `type`")]
        #[case::unknown_type("{type: magic}", "unknown variant `magic`")]
        #[case::mapping_without_rules("{type: path_mapping}", "missing field `rules`")]
        #[case::grep_without_pattern(
            "{type: grep_search, search_dirs: [t]}",
            "missing field `pattern`"
        )]
        #[case::mapping_with_pattern(
            "{type: path_mapping, rules: [], pattern: x}",
            "unknown field `pattern`, expected `type` or `rules`"
        )]
        #[case::grep_with_rules(
            "{type: grep_search, search_dirs: [t], pattern: x, rules: []}",
            "unknown field `rules`"
        )]
        #[case::unknown_key("{type: path_mapping, rules: [], extra: 1}", "unknown field `extra`")]
        fn strategy_shape_errors(#[case] strategy: &str, #[case] expected: &str) {
            let err = load(&with_strategy(strategy), None).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(msg.contains(expected), "{expected}: {msg}");
            assert!(msg.contains("strategies[0]"), "names the strategy: {msg}");
        }

        /// A null in any form unsets an optional field, decided by the value
        /// (`!!null "null"` is null), not by the scalar being quoted
        #[rstest]
        #[case::tilde("~", None)]
        #[case::empty("", None)]
        #[case::tagged_null(r#"!!null "null""#, None)]
        #[case::quoted_null(r#""null""#, Some("null"))]
        #[case::tagged_str_tilde("!!str ~", Some("~"))]
        fn optional_field_null_resolved_by_value(
            #[case] value: &str,
            #[case] expected: Option<&str>,
        ) {
            let yaml = BASE.replace(
                "        command: check\n",
                &format!("        command: check\n        fix_command: {value}\n"),
            );
            let config = load(&yaml, None).unwrap();
            let check = &config.get_group("g").unwrap().checks["c"];
            assert_eq!(check.fix_command.as_deref(), expected);
        }

        #[test]
        fn null_message_names_the_empty_string() {
            let msg = format!(
                "{:#}",
                load(&BASE.replace("D: d", "N: ~"), None).unwrap_err()
            );
            assert!(msg.contains(r#"("" for an empty one)"#), "{msg}");
        }

        /// Guard: quoted forms keep their exact text in every env map, with
        /// and without a local file (whose merge re-serializes the config)
        #[rstest]
        fn quoted_env_values_keep_their_text(
            #[values(None, Some("notify: true\n"))] local: Option<&str>,
        ) {
            let quoted = r#"A: "8080", B: "true", F: '1.10', O: '0o17', Z: '010', E: """#;
            let expected = [
                ("A", "8080"),
                ("B", "true"),
                ("E", ""),
                ("F", "1.10"),
                ("O", "0o17"),
                ("Z", "010"),
            ];
            let yaml = ["D: d", "L: l", "C: c", "P: p"]
                .iter()
                .fold(BASE.to_string(), |yaml, at| yaml.replace(at, quoted));
            let config = load(&yaml, local).unwrap();
            let group = config.get_group("g").unwrap();
            assert_eq!(env(&config.docker().unwrap().env), expected);
            assert_eq!(env(&group.checks["c"].env), expected);
            assert_eq!(env(&group.pre_commands[0].env), expected);
            let config = load(&format!("runner: local\n{yaml}"), local).unwrap();
            let ExecTarget::Local(local) = &config.runner else {
                panic!("local runner expected");
            };
            assert_eq!(env(&local.env), expected);
        }

        /// Guard: `~` still unsets optional fields; scalars serde_yaml hands
        /// over as strings load as written (loader behaviour, not a
        /// recommendation: other YAML tools read `010` / `1e400` / `yes` /
        /// `on` / `!!binary` as int / float / bool / binary, so the docs say
        /// to quote them; see [`strict`])
        #[test]
        fn optional_null_unset_and_plain_text_scalars_load() {
            let yaml = BASE
                .replace("{pattern: x}", "{pattern: x, color: ~}")
                .replace(
                    "C: c",
                    "A: yes, B: on, Z: 010, H: hello world, I: 1e400, \
                     T: !!binary SGVsbG8=, D: !!timestamp 2026-11-29, S: !!str 42",
                )
                .replace(
                    "        command: check\n",
                    "        command: check\n        fix_command: ~\n        service: ~\n",
                );
            let config = load(&yaml, None).unwrap();
            let check = &config.get_group("g").unwrap().checks["c"];
            assert_eq!(check.fix_command, None);
            assert_eq!(check.service, None);
            assert_eq!(config.file_patterns["src"].color, None);
            assert_eq!(
                env(&check.env),
                [
                    ("A", "yes"),
                    ("B", "on"),
                    ("D", "2026-11-29"),
                    ("H", "hello world"),
                    ("I", "1e400"),
                    ("S", "42"),
                    ("T", "SGVsbG8="),
                    ("Z", "010")
                ]
            );
        }

        /// Guard: a custom tag is not a string (serde_yaml: an enum)
        #[test]
        fn custom_tag_rejected() {
            let err = load(&BASE.replace("C: c", "C: !custom x"), None).unwrap_err();
            assert_eq!(crate::exit::code_for(&err), crate::exit::CONFIG_ERROR);
            let msg = format!("{err:#}");
            assert!(msg.contains("checks.g.checks.c.env.C"), "{msg}");
        }

        /// Guard (keys are #311 / #318's): plain-scalar map keys load as text
        #[test]
        fn plain_scalar_map_keys_unchanged() {
            let yaml = BASE
                .replace("C: c", "1: c")
                .replace("      c:\n", "      1:\n");
            let config = load(&yaml, None).unwrap();
            let check = &config.get_group("g").unwrap().checks["1"];
            assert_eq!(env(&check.env), [("1", "c")]);
        }
    }
}
