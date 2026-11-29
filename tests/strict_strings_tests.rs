//! #338 end to end: string fields and env values take only YAML strings,
//! so `validate` agrees with the schema and commands see quoted text as written.

use ci_tui::exit;

mod common;
use common::{assert_code, project, run_config, simple_run, stderr, write};

// Edge case: the issue's repro verbatim (flow-style, unquoted number / bool
// env values and check name), not expressible with the shared fixtures
/// The issue's repro: unquoted number / bool env values and check name
const ISSUE_REPRO: &str = r#"version: 2
runner: local
local: {env: {PORT: 8080, DEBUG: true, V: 1.10}}
git: {base_branch: master, fallback_branch: master}
file_patterns:
  txt: {pattern: '\.txt$'}
checks:
  g:
    checks:
      c: {name: 1.50, command: 'echo "$PORT $DEBUG $V $X"; exit 1', env: {X: 0o17}, triggers: {file_pattern: txt}}
"#;

#[test]
fn issue_repro_validate_exits_2_naming_first_non_string() {
    let (_tmp, out) = run_config(ISSUE_REPRO, &["validate"]);
    assert_code(&out, exit::CONFIG_ERROR);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("local.env.PORT: expected a string, found integer `8080`"),
        "{stderr}"
    );
    assert!(stderr.contains("at line 3"), "{stderr}");
    assert!(stderr.contains("quote the value"), "{stderr}");
}

// Edge case: quoted number / bool / empty look-alikes in `local.env` and
// check `env`, which the shared fixtures do not set
/// Local-mode check writing its env values, `|`-separated, to `out.txt`
const QUOTED: &str = r#"version: 2
runner: local
local: {env: {PORT: "8080", DEBUG: 'true', V: '1.10', L: '1.10', E: ""}}
git: {base_branch: main, fallback_branch: HEAD~1}
file_patterns: {}
checks:
  g:
    checks:
      c:
        name: C
        command: 'printf "%s|" "$PORT" "$DEBUG" "$V" "$L" "$E" "$X" "$Z" > out.txt'
        env: {X: '0o17', Z: '010'}
"#;

/// Guard: the command sees quoted values as written, also through the
/// `ci-tui.local.yaml` merge (which re-serializes the config)
#[rstest::rstest]
#[case::without_local_file(None, "1.10")]
#[case::with_local_file(Some("notify: true\nlocal:\n  env: {L: '0o17'}\n"), "0o17")]
fn quoted_values_reach_the_command_as_written(#[case] local: Option<&str>, #[case] l: &str) {
    let tmp = project(QUOTED, false);
    if let Some(local) = local {
        write(tmp.path(), "ci-tui.local.yaml", local);
    }
    let out = simple_run(tmp.path(), &[]);
    assert_code(&out, exit::SUCCESS);
    let seen = std::fs::read_to_string(tmp.path().join("out.txt")).unwrap();
    assert_eq!(seen, format!("8080|true|1.10|{l}||0o17|010|"));
}
