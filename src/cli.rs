//! Command-line interface: argument parsing and config-path resolution.

use crate::color::ColorChoice;
use crate::report::Format;
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

/// `<version> (<short hash>, built <date>)`: shown by `--version` and in the
/// TUI help overlay
pub const VERSION_INFO: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CI_TUI_GIT_HASH"),
    ", built ",
    env!("CI_TUI_BUILD_DATE"),
    ")"
);

/// CI TUI - Run CI checks for changed files
#[derive(Parser)]
#[command(
    name = "ci-tui",
    version = VERSION_INFO,
    about,
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Path to config file [default: nearest ci-tui.yaml from the current
    /// directory up to the repo root; create one with `ci-tui init`]
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Run in simple console mode (no TUI)
    #[arg(short, long)]
    pub simple: bool,

    /// Run only fix commands; each passing fix re-runs its check to verify it
    /// passes now (skip with --no-verify)
    #[arg(long)]
    pub fix: bool,

    /// Do not re-run a check after its fix passed (--fix and TUI `x` / `X`)
    #[arg(long, conflicts_with = "list")]
    pub no_verify: bool,

    /// Run checks on specific files instead of git-detected changes
    #[arg(short, long, num_args = 1.., value_parser = parse_file_arg)]
    pub files: Vec<PathBuf>,

    /// Compare against this git ref instead of `git.base_branch` (exact ref, no fallback)
    #[arg(long, value_name = "REF", conflicts_with = "files", value_parser = parse_base_arg)]
    pub base: Option<String>,

    /// Check only files staged in the git index (pre-commit hook); checks still
    /// read the working tree, so unstaged edits in staged files are included.
    /// Not with --fix: fixes edit the working tree but are never re-staged
    #[arg(long, conflicts_with_all = ["files", "base", "fix"])]
    pub staged: bool,

    /// Print changed files, base ref and which checks would run and why; execute nothing
    #[arg(long, visible_alias = "dry-run", conflicts_with_all = ["simple", "fix"])]
    pub list: bool,

    /// Run only these check ids (comma-separated or repeated); triggers still apply
    #[arg(long, value_name = "ID", value_delimiter = ',')]
    pub only: Vec<String>,

    /// Run only checks in these groups (comma-separated or repeated); with --only, both must match
    #[arg(long = "group", value_name = "GROUP", value_delimiter = ',')]
    pub groups: Vec<String>,

    /// Max checks running at once per parallel group (>= 1) [default: config
    /// `max_parallel`, else CPU count]
    #[arg(short, long, value_name = "N")]
    pub jobs: Option<NonZeroUsize>,

    /// When to color output (TUI and console)
    #[arg(
        long,
        value_name = "WHEN",
        value_enum,
        default_value_t = ColorChoice::Auto,
        global = true
    )]
    pub color: ColorChoice,

    /// Same as --color never
    #[arg(long, global = true, conflicts_with = "color")]
    pub no_color: bool,

    /// TUI only: start with the CPU/MEM graph panel open (`m` toggles it;
    /// the header shows the figures when the row has room); no effect with
    /// --simple, --fix or --list
    #[arg(long)]
    pub stats: bool,

    /// Run every check, even ones unchanged since their last passing run
    /// (passes are still recorded in `.git/ci-tui/`)
    #[arg(long)]
    pub no_cache: bool,

    /// TUI only: ring the bell and send a desktop notification (OSC 9) when a
    /// full run finishes; also config `notify: true`. No effect with --simple,
    /// --fix or --list
    #[arg(long)]
    pub notify: bool,

    /// TUI only: quit when the run finishes; exit 1 if any check failed, else 0
    #[arg(long, conflicts_with_all = ["simple", "list", "fix"])]
    pub exit_on_finish: bool,

    /// TUI only: re-run the checks a file save affects (like `r`), until you
    /// quit. Watches the repo; skips `ignore_patterns`, gitignored files,
    /// editor temp files, `.git/`, `.ci-tui/` and nested repos. Needs a
    /// terminal: stdout not a TTY is a usage error (exit 2)
    #[arg(long, conflicts_with_all = ["simple", "list", "fix", "exit_on_finish"])]
    pub watch: bool,

    /// Simple-mode output format; `json` / `junit` imply --simple and put only
    /// the report on stdout (warnings stay on stderr) unless --output is given.
    /// Not with --list, --fix, --watch or --exit-on-finish
    #[arg(long, value_enum, default_value_t = Format::Text)]
    pub format: Format,

    /// Write the --format json / junit report to FILE; stdout keeps the text output
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,
}

/// `--format` / `--output` misuse clap cannot express (`--format` has a
/// default, so `conflicts_with` would also reject an explicit `--format text`)
fn report_flag_error(cli: &Cli) -> Option<String> {
    let format = match cli.format {
        Format::Text if cli.output.is_some() => {
            return Some("--output requires --format json or --format junit".to_string())
        }
        Format::Text => return None,
        Format::Json => "json",
        Format::Junit => "junit",
    };
    let modes = [
        ("list", cli.list),
        ("fix", cli.fix),
        ("watch", cli.watch),
        ("exit-on-finish", cli.exit_on_finish),
    ];
    let (mode, _) = modes.into_iter().find(|&(_, on)| on)?;
    Some(format!("--format {format} cannot be used with --{mode}"))
}

/// `--base` value parser: rejects an empty ref (e.g. `--base=$UNSET_VAR`).
fn parse_base_arg(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("git ref must not be empty".to_string());
    }
    Ok(value.to_string())
}

/// `--only` / `--group` values after comma split: trimmed (`"a, b"`), empty
/// items dropped (`a,` or an empty `"$VAR"` means no filter), deduped in order.
fn normalize_ids(ids: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        if !id.is_empty() && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// `--files` value parser. `--files` takes 1.. values, so a trailing subcommand
/// (`-f a.rs validate`) would otherwise be swallowed as a file path.
fn parse_file_arg(value: &str) -> Result<PathBuf, String> {
    if <Command as Subcommand>::has_subcommand(value) {
        return Err(format!(
            "`{value}` is a subcommand, not a file (subcommands cannot be combined with --files)"
        ));
    }
    Ok(PathBuf::from(value))
}

impl Cli {
    /// Parse process args, exiting with a clap error on invalid combinations.
    pub fn parse_checked() -> Self {
        Self::try_parse_checked(std::env::args_os()).unwrap_or_else(|e| e.exit())
    }

    /// Parse `args` and reject run-mode flags (every non-global top-level
    /// arg) combined with a subcommand.
    ///
    /// Not `args_conflicts_with_subcommands`: that also rejects the global `--config`.
    pub fn try_parse_checked<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let mut command = Self::command();
        let matches = command.try_get_matches_from_mut(args)?;
        if let Some(name) = run_flag_with_subcommand(&command, &matches) {
            return Err(command.error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("--{name} cannot be used with a subcommand"),
            ));
        }
        if color_with_no_color(&matches) {
            return Err(command.error(
                clap::error::ErrorKind::ArgumentConflict,
                "--no-color cannot be used with --color",
            ));
        }
        let mut cli = Self::from_arg_matches(&matches).map_err(|e| e.format(&mut command))?;
        if let Some(message) = report_flag_error(&cli) {
            return Err(command.error(clap::error::ErrorKind::ArgumentConflict, message));
        }
        cli.only = normalize_ids(cli.only);
        cli.groups = normalize_ids(cli.groups);
        Ok(cli)
    }
}

/// Long name of the first run flag (non-global top-level arg) given on the
/// command line, when a subcommand is given too
fn run_flag_with_subcommand(command: &clap::Command, matches: &clap::ArgMatches) -> Option<String> {
    matches.subcommand()?;
    let given = |arg: &&clap::Arg| {
        !arg.is_global_set()
            && matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine)
    };
    let arg = command.get_arguments().find(given)?;
    Some(arg.get_long().unwrap_or(arg.get_id().as_str()).to_string())
}

/// `--color` and `--no-color` both given, one before and one after the
/// subcommand: clap checks `conflicts_with` per command level, so global
/// args split across levels slip through.
fn color_with_no_color(matches: &clap::ArgMatches) -> bool {
    let levels = || std::iter::once(matches).chain(matches.subcommand().map(|(_, m)| m));
    let given = |id: &str| levels().any(|m| m.value_source(id) == Some(ValueSource::CommandLine));
    given("color") && given("no_color")
}

impl Cli {
    /// `--color` value; `--no-color` means `never`
    pub fn color_choice(&self) -> ColorChoice {
        match self.no_color {
            true => ColorChoice::Never,
            false => self.color,
        }
    }

    /// Color decision for this process: [`Self::color_choice`], whether
    /// stdout (`stdout_tty`, probed once by the caller) / stderr are
    /// terminals and `NO_COLOR` (see [`crate::color::ConsoleColor::decide`])
    pub fn color(&self, stdout_tty: bool) -> crate::color::ConsoleColor {
        use std::io::IsTerminal;
        crate::color::ConsoleColor::decide(
            self.color_choice(),
            stdout_tty,
            std::io::stderr().is_terminal(),
            std::env::var_os(crate::color::NO_COLOR_ENV).as_deref(),
        )
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Generate a starter ci-tui.yaml
    Init {
        /// Output path [default: --config value, else ci-tui.yaml]
        path: Option<PathBuf>,
    },
    /// Validate a config file (exit non-zero if invalid)
    Validate {
        /// Config path [default: --config value, else the discovered ci-tui.yaml]
        path: Option<PathBuf>,
    },
    /// Print the config JSON Schema (for editor autocomplete / validation)
    Schema,
}

/// Clap-styled usage error for a missing `--config` ([`CONFIG_ERROR`](crate::exit::CONFIG_ERROR)).
pub fn missing_config_error() -> clap::Error {
    Cli::command().error(
        clap::error::ErrorKind::MissingRequiredArgument,
        "--config <CONFIG> is required: no ci-tui.yaml in the current directory or its parents up to the repo root (run `ci-tui init` to create one)",
    )
}

/// Clap-styled usage error for a bad `--only` / `--group` value ([`CONFIG_ERROR`](crate::exit::CONFIG_ERROR)).
pub fn filter_error(message: String) -> clap::Error {
    Cli::command().error(clap::error::ErrorKind::InvalidValue, message)
}

impl Command {
    /// Config path for `init` / `validate`: positional arg, then `--config`,
    /// then (`validate` only) the config a run from `cwd` would discover,
    /// then `ci-tui.yaml`. `None` for `schema`, which reads no config.
    pub fn config_path(&self, config: Option<PathBuf>, cwd: &Path) -> Option<PathBuf> {
        let (Self::Init { path } | Self::Validate { path }) = self else {
            return None;
        };
        let discovered = || match self {
            Self::Validate { .. } => run_config(None, cwd).map(|found| found.path),
            _ => None,
        };
        Some(
            path.clone()
                .or(config)
                .or_else(discovered)
                .unwrap_or_else(|| PathBuf::from(crate::commands::DEFAULT_CONFIG_FILE)),
        )
    }
}

/// Config file for running checks and the directory ci-tui runs from (project
/// root: git detection, docker cwd, exec root)
#[derive(Debug, PartialEq, Eq)]
pub struct RunConfig {
    pub path: PathBuf,
    pub root: PathBuf,
}

impl RunConfig {
    fn new(path: impl Into<PathBuf>, root: &Path) -> Self {
        Self {
            path: path.into(),
            root: root.to_path_buf(),
        }
    }
}

/// Config for running checks: `--config` (run from `cwd`), else the nearest
/// `ci-tui.yaml` from `cwd` up to the git repo root (only `cwd` outside a
/// repo), run from its dir. `None` means no config was given or found.
pub fn run_config(config: Option<PathBuf>, cwd: &Path) -> Option<RunConfig> {
    let file = crate::commands::DEFAULT_CONFIG_FILE;
    if let Some(path) = config {
        return Some(RunConfig::new(path, cwd));
    }
    // In cwd: no git call, and the path stays as short as before
    if cwd.join(file).is_file() {
        return Some(RunConfig::new(file, cwd));
    }
    let top = crate::git::repo_root(cwd).ok()?;
    let dir = find_config_dir(cwd, &top)?;
    Some(RunConfig::new(dir.join(file), dir))
}

/// Nearest dir from `cwd` up to `top` (inclusive) holding `ci-tui.yaml`;
/// `None` if there is none or `cwd` is not under `top`
fn find_config_dir<'a>(cwd: &'a Path, top: &Path) -> Option<&'a Path> {
    cwd.ancestors()
        .take_while(|dir| dir.starts_with(top))
        .find(|dir| dir.join(crate::commands::DEFAULT_CONFIG_FILE).is_file())
}

/// Usage error for `--watch` when stdout is not a terminal
const WATCH_NEEDS_TTY: &str = "--watch needs a terminal: stdout is not a TTY";

impl Cli {
    /// Clap-styled usage error ([`CONFIG_ERROR`](crate::exit::CONFIG_ERROR))
    /// for `--watch` when stdout is not a terminal (`stdout_tty`): simple
    /// mode would take over and run once, so it is rejected like the
    /// `--watch --simple` conflict. `--exit-on-finish` still runs once then.
    /// Colored by `stderr_color` (the resolved `--color` / `--no-color`
    /// decision for stderr), not clap's own policy.
    pub fn terminal_error(&self, stdout_tty: bool, stderr_color: bool) -> Option<clap::Error> {
        let color = match stderr_color {
            true => clap::ColorChoice::Always,
            false => clap::ColorChoice::Never,
        };
        (self.watch && !stdout_tty).then(|| {
            Self::command()
                .color(color)
                .error(clap::error::ErrorKind::ArgumentConflict, WATCH_NEEDS_TTY)
        })
    }

    /// Apply CLI flags over the loaded config (base < `ci-tui.local.yaml` <
    /// flags): `--jobs` replaces `max_parallel`, `--notify` enables `notify`
    pub fn override_config(&self, config: &mut crate::config::CiConfig) {
        config.max_parallel = self.jobs.or(config.max_parallel);
        config.notify |= self.notify;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_missing_config_error() {
        let cli = Cli::try_parse_from(["ci-tui"]).unwrap();
        assert!(cli.command.is_none() && cli.config.is_none());
        let err = missing_config_error();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert_eq!(err.exit_code(), crate::exit::CONFIG_ERROR);
    }

    /// Parse `args` and return the resolved `init` / `validate` config path.
    fn resolved(args: &[&str]) -> PathBuf {
        let cli = Cli::try_parse_checked(args).unwrap();
        cli.command
            .expect("expected a subcommand")
            .config_path(cli.config, tempfile::tempdir().unwrap().path())
            .expect("init / validate resolve a path")
    }

    #[rstest::rstest]
    #[case::fix_before_validate(&["ci-tui", "--fix", "validate"])]
    #[case::simple_before_init(&["ci-tui", "-s", "init"])]
    #[case::files_before_init(&["ci-tui", "--files", "a.rs", "-s", "init"])]
    #[case::base_before_validate(&["ci-tui", "--base", "v1.0", "validate"])]
    #[case::base_then_files(&["ci-tui", "--base", "main", "--files", "a.rs"])]
    #[case::files_then_base(&["ci-tui", "-f", "a.rs", "--base", "main"])]
    #[case::list_with_fix(&["ci-tui", "--list", "--fix"])]
    #[case::list_with_simple(&["ci-tui", "--list", "-s"])]
    #[case::dry_run_with_fix(&["ci-tui", "--fix", "--dry-run"])]
    #[case::list_before_validate(&["ci-tui", "--list", "validate"])]
    #[case::dry_run_before_init(&["ci-tui", "--dry-run", "init"])]
    #[case::simple_before_schema(&["ci-tui", "-s", "schema"])]
    #[case::staged_with_files(&["ci-tui", "--staged", "-f", "a.rs"])]
    #[case::files_then_staged(&["ci-tui", "-f", "a.rs", "--staged"])]
    #[case::staged_with_base(&["ci-tui", "--staged", "--base", "main"])]
    #[case::staged_with_fix(&["ci-tui", "--staged", "--fix"])]
    #[case::fix_then_staged(&["ci-tui", "--fix", "--staged"])]
    #[case::staged_before_validate(&["ci-tui", "--staged", "validate"])]
    #[case::staged_before_schema(&["ci-tui", "--staged", "schema"])]
    #[case::only_before_validate(&["ci-tui", "--only", "a", "validate"])]
    #[case::group_before_init(&["ci-tui", "--group", "g", "init"])]
    #[case::jobs_before_validate(&["ci-tui", "-j", "2", "validate"])]
    #[case::stats_before_validate(&["ci-tui", "--stats", "validate"])]
    #[case::no_cache_before_validate(&["ci-tui", "--no-cache", "validate"])]
    #[case::notify_before_validate(&["ci-tui", "--notify", "validate"])]
    #[case::exit_on_finish_before_init(&["ci-tui", "--exit-on-finish", "init"])]
    #[case::exit_on_finish_with_simple(&["ci-tui", "--exit-on-finish", "-s"])]
    #[case::simple_then_exit_on_finish(&["ci-tui", "-s", "--exit-on-finish"])]
    #[case::exit_on_finish_with_list(&["ci-tui", "--exit-on-finish", "--list"])]
    #[case::dry_run_then_exit_on_finish(&["ci-tui", "--dry-run", "--exit-on-finish"])]
    #[case::exit_on_finish_with_fix(&["ci-tui", "--exit-on-finish", "--fix"])]
    #[case::list_then_no_verify(&["ci-tui", "--list", "--no-verify"])]
    #[case::no_verify_before_validate(&["ci-tui", "--no-verify", "validate"])]
    #[case::watch_with_simple(&["ci-tui", "--watch", "-s"])]
    #[case::watch_with_list(&["ci-tui", "--watch", "--list"])]
    #[case::dry_run_then_watch(&["ci-tui", "--dry-run", "--watch"])]
    #[case::watch_with_fix(&["ci-tui", "--watch", "--fix"])]
    #[case::watch_with_exit_on_finish(&["ci-tui", "--watch", "--exit-on-finish"])]
    #[case::exit_on_finish_then_watch(&["ci-tui", "--exit-on-finish", "--watch"])]
    #[case::watch_before_validate(&["ci-tui", "--watch", "validate"])]
    #[case::format_json_with_list(&["ci-tui", "--format", "json", "--list"])]
    #[case::dry_run_then_format_junit(&["ci-tui", "--dry-run", "--format=junit"])]
    #[case::format_json_with_fix(&["ci-tui", "--format", "json", "--fix"])]
    #[case::format_junit_with_watch(&["ci-tui", "--format", "junit", "--watch"])]
    #[case::exit_on_finish_then_format(&["ci-tui", "--exit-on-finish", "--format", "json"])]
    #[case::output_without_format(&["ci-tui", "-s", "--output", "r.json"])]
    #[case::output_with_text_format(&["ci-tui", "--format", "text", "--output", "r.txt"])]
    #[case::format_before_validate(&["ci-tui", "--format", "json", "validate"])]
    #[case::output_before_init(&["ci-tui", "--format", "json", "--output", "r", "init"])]
    fn test_conflicting_run_flags(#[case] args: &[&str]) {
        let err = Cli::try_parse_checked(args)
            .err()
            .expect("expected conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_schema_subcommand_parsed() {
        let cli = Cli::try_parse_checked(["ci-tui", "schema"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Schema)));
    }

    #[test]
    fn test_base_flag_parsed() {
        let cli = Cli::try_parse_checked(["ci-tui", "--base", "v1.0"]).unwrap();
        assert_eq!(cli.base.as_deref(), Some("v1.0"));
        assert!(Cli::try_parse_checked(["ci-tui"]).unwrap().base.is_none());
    }

    #[rstest::rstest]
    #[case::list(&["ci-tui", "--list"])]
    #[case::dry_run_alias(&["ci-tui", "--dry-run"])]
    #[case::with_files(&["ci-tui", "--list", "-f", "a.rs", "b.rs"])]
    #[case::with_base(&["ci-tui", "--dry-run", "--base", "v1.0"])]
    fn test_list_flag_parsed(#[case] args: &[&str]) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert!(cli.list);
    }

    #[rstest::rstest]
    #[case::alone(&["ci-tui", "--staged"])]
    #[case::simple(&["ci-tui", "--staged", "-s"])]
    #[case::list(&["ci-tui", "--staged", "--list"])]
    #[case::dry_run(&["ci-tui", "--dry-run", "--staged"])]
    #[case::with_config(&["ci-tui", "-c", "x.yaml", "--staged"])]
    fn test_staged_flag_parsed(#[case] args: &[&str]) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert!(cli.staged);
        assert!(cli.command.is_none() && cli.files.is_empty() && cli.base.is_none());
    }

    #[test]
    fn test_staged_flag_default_off() {
        assert!(!Cli::try_parse_checked(["ci-tui"]).unwrap().staged);
    }

    #[rstest::rstest]
    #[case::comma(&["ci-tui", "--only", "a,b"], &["a", "b"], &[])]
    #[case::repeated(&["ci-tui", "--only", "a", "--only=b"], &["a", "b"], &[])]
    #[case::group(&["ci-tui", "--group", "g1,g2", "--group", "g3"], &[], &["g1", "g2", "g3"])]
    #[case::both_with_modes(&["ci-tui", "-s", "--only", "a", "--group", "g"], &["a"], &["g"])]
    #[case::with_fix(&["ci-tui", "--fix", "--group", "g"], &[], &["g"])]
    #[case::with_list(&["ci-tui", "--list", "--only", "a"], &["a"], &[])]
    #[case::after_files(&["ci-tui", "-f", "x.rs", "--only", "a"], &["a"], &[])]
    #[case::none(&["ci-tui"], &[], &[])]
    #[case::spaces_trimmed(&["ci-tui", "--only", "a, b", "--group", " g "], &["a", "b"], &["g"])]
    #[case::trailing_comma(&["ci-tui", "--only", "a,"], &["a"], &[])]
    #[case::empty_value_is_no_filter(&["ci-tui", "--only", "", "--group="], &[], &[])]
    #[case::deduped(&["ci-tui", "--only", "a,b,a", "--only", "b"], &["a", "b"], &[])]
    fn test_only_group_flags_parsed(
        #[case] args: &[&str],
        #[case] only: &[&str],
        #[case] groups: &[&str],
    ) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert_eq!(cli.only, only);
        assert_eq!(cli.groups, groups);
    }

    #[rstest::rstest]
    #[case::long(&["ci-tui", "--jobs", "4"], Some(4))]
    #[case::short(&["ci-tui", "-j", "1"], Some(1))]
    #[case::unset(&["ci-tui"], None)]
    fn test_jobs_flag_parsed(#[case] args: &[&str], #[case] jobs: Option<usize>) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert_eq!(cli.jobs.map(NonZeroUsize::get), jobs);
    }

    #[rstest::rstest]
    #[case::zero("--jobs=0")]
    fn test_jobs_rejects_invalid(#[case] arg: &str) {
        let err = Cli::try_parse_checked(["ci-tui", arg])
            .err()
            .expect("expected error");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(err.exit_code(), crate::exit::CONFIG_ERROR);
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false)]
    #[case::run(&["ci-tui", "--no-color", "-s"], true)]
    #[case::after_subcommand(&["ci-tui", "validate", "--no-color"], true)]
    fn test_no_color_flag_parsed(#[case] args: &[&str], #[case] expected: bool) {
        assert_eq!(Cli::try_parse_checked(args).unwrap().no_color, expected);
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], ColorChoice::Auto)]
    #[case::never(&["ci-tui", "--color", "never", "-s"], ColorChoice::Never)]
    #[case::always_eq(&["ci-tui", "--color=always"], ColorChoice::Always)]
    #[case::auto(&["ci-tui", "--color", "auto"], ColorChoice::Auto)]
    #[case::no_color(&["ci-tui", "--no-color"], ColorChoice::Never)]
    #[case::before_subcommand(&["ci-tui", "--color", "always", "validate"], ColorChoice::Always)]
    #[case::after_subcommand(&["ci-tui", "validate", "--color", "never"], ColorChoice::Never)]
    #[case::no_color_after_subcommand(&["ci-tui", "schema", "--no-color"], ColorChoice::Never)]
    fn test_color_flag_parsed(#[case] args: &[&str], #[case] expected: ColorChoice) {
        assert_eq!(
            Cli::try_parse_checked(args).unwrap().color_choice(),
            expected
        );
    }

    #[rstest::rstest]
    #[case::no_color_then_color(&["ci-tui", "--no-color", "--color", "always"])]
    #[case::color_then_no_color(&["ci-tui", "--color=never", "--no-color"])]
    #[case::after_subcommand(&["ci-tui", "validate", "--no-color", "--color", "auto"])]
    #[case::split_around_subcommand(&["ci-tui", "--color", "always", "init", "--no-color"])]
    fn test_color_conflicts_with_no_color(#[case] args: &[&str]) {
        let err = Cli::try_parse_checked(args)
            .err()
            .expect("expected conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[rstest::rstest]
    #[case::unknown("--color=yes")]
    #[case::empty("--color=")]
    fn test_color_rejects_invalid(#[case] arg: &str) {
        let err = Cli::try_parse_checked(["ci-tui", arg])
            .err()
            .expect("expected error");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
        assert_eq!(err.exit_code(), crate::exit::CONFIG_ERROR);
    }

    /// #291: `--stats` (TUI only) is accepted, and ignored, by console modes
    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false)]
    #[case::set(&["ci-tui", "--stats"], true)]
    #[case::simple(&["ci-tui", "--stats", "-s"], true)]
    #[case::fix(&["ci-tui", "--fix", "--stats"], true)]
    #[case::list(&["ci-tui", "--stats", "--list"], true)]
    fn test_stats_flag_parsed(#[case] args: &[&str], #[case] expected: bool) {
        assert_eq!(Cli::try_parse_checked(args).unwrap().stats, expected);
    }

    /// #291: `--stats` replaced `--no-stats` (panel now closed by default)
    #[test]
    fn test_no_stats_flag_removed() {
        let err = Cli::try_parse_checked(["ci-tui", "--no-stats"])
            .err()
            .expect("--no-stats is gone");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false)]
    #[case::set(&["ci-tui", "--no-cache"], true)]
    #[case::simple(&["ci-tui", "-s", "--no-cache", "-f", "a.rs"], true)]
    fn test_no_cache_flag_parsed(#[case] args: &[&str], #[case] expected: bool) {
        assert_eq!(Cli::try_parse_checked(args).unwrap().no_cache, expected);
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false, false)]
    #[case::notify(&["ci-tui", "--notify"], true, false)]
    #[case::exit_on_finish(&["ci-tui", "--exit-on-finish"], false, true)]
    #[case::both(&["ci-tui", "--notify", "--exit-on-finish", "-f", "a.rs"], true, true)]
    #[case::notify_with_simple(&["ci-tui", "-s", "--notify"], true, false)]
    fn test_notify_exit_on_finish_flags_parsed(
        #[case] args: &[&str],
        #[case] notify: bool,
        #[case] exit_on_finish: bool,
    ) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert_eq!((cli.notify, cli.exit_on_finish), (notify, exit_on_finish));
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false)]
    #[case::fix(&["ci-tui", "--fix", "--no-verify"], true)]
    #[case::simple_fix(&["ci-tui", "-s", "--fix", "--no-verify"], true)]
    #[case::tui(&["ci-tui", "--no-verify", "-f", "a.rs"], true)]
    fn test_no_verify_flag_parsed(#[case] args: &[&str], #[case] expected: bool) {
        assert_eq!(Cli::try_parse_checked(args).unwrap().no_verify, expected);
    }

    #[rstest::rstest]
    #[case::unset(&["ci-tui"], false)]
    #[case::set(&["ci-tui", "--watch"], true)]
    #[case::with_tui_flags(&["ci-tui", "--watch", "--notify", "-f", "a.rs", "--only", "x"], true)]
    fn test_watch_flag_parsed(#[case] args: &[&str], #[case] expected: bool) {
        assert_eq!(Cli::try_parse_checked(args).unwrap().watch, expected);
    }

    /// #327: `--watch` with stdout not a terminal is a usage error (exit 2)
    #[rstest::rstest]
    #[case::watch(&["ci-tui", "--watch"])]
    #[case::watch_with_tui_flags(&["ci-tui", "--watch", "--notify", "-f", "a.rs"])]
    fn test_watch_without_terminal_rejected(#[case] args: &[&str]) {
        let cli = Cli::try_parse_checked(args).unwrap();
        let err = cli
            .terminal_error(false, false)
            .expect("expected usage error");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(err.exit_code(), crate::exit::CONFIG_ERROR);
        assert!(err.to_string().contains(WATCH_NEEDS_TTY), "{err}");
    }

    /// Only `--watch` needs a terminal: on one it is fine, and without
    /// `--watch` piped stdout means simple mode (`--exit-on-finish` too)
    #[rstest::rstest]
    #[case::watch_on_terminal(&["ci-tui", "--watch"], true)]
    #[case::piped(&["ci-tui"], false)]
    #[case::exit_on_finish_piped(&["ci-tui", "--exit-on-finish"], false)]
    #[case::subcommand_piped(&["ci-tui", "validate"], false)]
    fn test_terminal_error_none(#[case] args: &[&str], #[case] stdout_tty: bool) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert!(cli.terminal_error(stdout_tty, false).is_none());
    }

    #[rstest::rstest]
    #[case::default(&["ci-tui"], Format::Text, None)]
    #[case::text_with_list(&["ci-tui", "--format", "text", "--list"], Format::Text, None)]
    #[case::text_with_watch(&["ci-tui", "--format=text", "--watch"], Format::Text, None)]
    #[case::json(&["ci-tui", "--format", "json"], Format::Json, None)]
    #[case::junit_simple(&["ci-tui", "-s", "--format", "junit"], Format::Junit, None)]
    #[case::json_output(&["ci-tui", "--format", "json", "--output", "r.json"], Format::Json, Some("r.json"))]
    fn test_format_output_flags_parsed(
        #[case] args: &[&str],
        #[case] format: Format,
        #[case] output: Option<&str>,
    ) {
        let cli = Cli::try_parse_checked(args).unwrap();
        assert_eq!(cli.format, format);
        assert_eq!(cli.output, output.map(PathBuf::from));
    }

    #[test]
    fn test_format_rejects_unknown_value() {
        let err = Cli::try_parse_checked(["ci-tui", "--format", "xml"])
            .err()
            .expect("expected error");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
        assert_eq!(err.exit_code(), crate::exit::CONFIG_ERROR);
    }

    #[test]
    fn test_no_cache_flag_in_help() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("--no-cache"), "{help}");
    }

    #[test]
    fn test_list_flag_default_off() {
        assert!(!Cli::try_parse_checked(["ci-tui"]).unwrap().list);
    }

    #[rstest::rstest]
    #[case::empty("--base=")]
    #[case::whitespace("--base=  ")]
    fn test_base_rejects_empty_ref(#[case] arg: &str) {
        let err = Cli::try_parse_checked(["ci-tui", arg])
            .err()
            .expect("expected error");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[rstest::rstest]
    #[case::validate(&["ci-tui", "-c", "x.yaml", "-f", "a.rs", "validate"])]
    #[case::init(&["ci-tui", "-f", "a.rs", "init"])]
    fn test_files_rejects_subcommand_name(#[case] args: &[&str]) {
        let err = Cli::try_parse_checked(args).err().expect("expected error");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[rstest::rstest]
    #[case::config_before_subcommand(&["ci-tui", "-c", "a.yaml", "validate"], "a.yaml")]
    #[case::config_after_subcommand(&["ci-tui", "validate", "--config", "a.yaml"], "a.yaml")]
    #[case::positional_path(&["ci-tui", "validate", "b.yaml"], "b.yaml")]
    #[case::positional_beats_config(&["ci-tui", "-c", "a.yaml", "validate", "b.yaml"], "b.yaml")]
    #[case::validate_default(&["ci-tui", "validate"], "ci-tui.yaml")]
    #[case::init_default(&["ci-tui", "init"], "ci-tui.yaml")]
    #[case::init_honors_config(&["ci-tui", "-c", "a.yaml", "init"], "a.yaml")]
    fn test_subcommand_config_path(#[case] args: &[&str], #[case] expected: &str) {
        assert_eq!(resolved(args), PathBuf::from(expected));
    }

    /// [`RunConfig`] of `path` run from `root`
    fn found(path: impl Into<PathBuf>, root: &Path) -> Option<RunConfig> {
        Some(RunConfig::new(path, root))
    }

    #[test]
    fn test_run_config_none_without_config_or_default_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run_config(None, dir.path()), None);
    }

    #[test]
    fn test_run_config_falls_back_to_default_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ci-tui.yaml"), "").unwrap();
        assert_eq!(
            run_config(None, dir.path()),
            found("ci-tui.yaml", dir.path())
        );
    }

    #[test]
    fn test_run_config_prefers_config_flag() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("ci-tui.yaml"), "").unwrap();
        // No walk-up, root stays cwd
        assert_eq!(
            run_config(Some("a.yaml".into()), &sub),
            found("a.yaml", &sub)
        );
    }

    /// `<tmp>/a/b` with `ci-tui.yaml` in each of `with_config` (relative dirs)
    fn tree(with_config: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        for sub in with_config {
            std::fs::write(dir.path().join(sub).join("ci-tui.yaml"), "").unwrap();
        }
        dir
    }

    #[rstest::rstest]
    #[case::cwd(&["", "a", "a/b"], "", Some("a/b"))]
    #[case::nearest_wins(&["", "a"], "", Some("a"))]
    #[case::top_inclusive(&[""], "", Some(""))]
    #[case::not_above_top(&[""], "a", None)]
    #[case::none(&[], "", None)]
    fn test_find_config_dir(
        #[case] with_config: &[&str],
        #[case] top: &str,
        #[case] expected: Option<&str>,
    ) {
        let dir = tree(with_config);
        let (cwd, top) = (dir.path().join("a/b"), dir.path().join(top));
        assert_eq!(
            find_config_dir(&cwd, &top).map(|d| d.strip_prefix(dir.path()).unwrap()),
            expected.map(Path::new)
        );
    }

    #[test]
    fn test_find_config_dir_cwd_outside_top() {
        let dir = tree(&["a/b"]);
        let other = tempfile::tempdir().unwrap();
        assert_eq!(find_config_dir(&dir.path().join("a/b"), other.path()), None);
    }

    /// Precedence: `ci-tui.local.yaml` (merged into the config) < CLI flags
    #[rstest::rstest]
    #[case::no_flags(&["ci-tui"], Some(3), false)]
    #[case::cli_beats_local(&["ci-tui", "-j", "2"], Some(2), false)]
    #[case::notify_flag(&["ci-tui", "--notify"], Some(3), true)]
    fn test_override_config_precedence(
        #[case] args: &[&str],
        #[case] max_parallel: Option<usize>,
        #[case] notify: bool,
    ) {
        // As loaded with `max_parallel: 3` from `ci-tui.local.yaml`
        let mut config: crate::config::CiConfig = serde_yaml::from_str(
            "version: 2\nrunner: local\ngit:\n  base_branch: main\n  fallback_branch: HEAD~1\nfile_patterns: {}\nchecks: {}\nmax_parallel: 3\n",
        )
        .unwrap();
        config.source_hash = 42;
        Cli::try_parse_checked(args)
            .unwrap()
            .override_config(&mut config);
        assert_eq!(config.max_parallel.map(NonZeroUsize::get), max_parallel);
        assert_eq!(config.notify, notify);
        assert_eq!(config.source_hash, 42, "flags never touch the cache hash");
    }
}
