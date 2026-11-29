//! #315 / #317: `--fix` through the binary (local runner): a failed fix
//! prints its stdout and stderr in the box of a failed `--simple` check, runs
//! with the check's `env` and is bounded by its `timeout` (here the
//! top-level default). Formatting is unit-tested in `fix`.

use ci_tui::exit;

mod common;
use common::configs::YAML_HEAD;
use common::{assert_code, run_config, stdout};

// Edge case: the binary reads a YAML file from disk, so configs stay raw YAML.
/// Local-mode config: check `c` (passing) with fix command `fix` and
/// `FIX_VAR: from-check` in its `env`; `top` adds top-level keys
fn config(fix: &str, top: &str) -> String {
    format!(
        "{YAML_HEAD}runner: local
{top}checks:
  g:
    checks:
      c:
        name: C
        command: 'true'
        fix_command: {fix}
        env: {{ FIX_VAR: from-check }}
"
    )
}

/// Stdout of `--fix` for [`config`], asserting exit 1 (failed fix)
fn failed_fix_stdout(fix: &str, top: &str) -> String {
    let args = ["--fix", "--no-color", "-f", "a.rs"];
    let (_tmp, out) = run_config(&config(fix, top), &args);
    assert_code(&out, exit::CHECKS_FAILED);
    stdout(&out)
}

#[test]
fn failed_fix_prints_stdout_then_stderr_with_the_check_env() {
    let text = failed_fix_stdout("'echo \"out $FIX_VAR\"; echo err-line >&2; exit 1'", "");

    assert!(
        text.lines().any(|l| l.starts_with("  ✗ c failed ")),
        "{text}"
    );
    assert!(
        text.contains("┌─ c ─┐\n  out from-check\n  err-line\n└─────┘\n"),
        "{text}"
    );
    assert!(!text.contains("Error:"), "{text}");
}

#[test]
fn hung_fix_times_out_by_the_top_level_timeout() {
    let fix = "'echo fixing; echo stuck >&2; sleep 30'";
    let text = failed_fix_stdout(fix, "timeout: 1s\n");

    assert!(
        text.lines().any(|l| l.starts_with("  ✗ c timed out ")),
        "{text}"
    );
    // #379: what it printed before the timeout is kept, the reason last
    assert!(
        text.contains("┌─ c ─┐\n  fixing\n  stuck\n  timed out after 1s\n└─────┘\n"),
        "{text}"
    );
}
