//! End-to-end `--format json|junit` / `--output` reports and GitHub Actions
//! annotations of the binary in simple mode (see `ci_tui::report`).

use ci_tui::exit;

mod common;
use common::{assert_code, project, run_ci_tui_env, run_config_env, simple_run, stdout};

// Edge case: the binary reads a YAML file from disk, so configs stay raw YAML.
/// Local-mode config: group `lint` with passing `ok`, group `tests` with
/// `bad` running `bad_command`. `ok` triggers on `.rs` files only.
fn config(bad_command: &str) -> String {
    format!(
        "version: 2
runner: local
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rust:
    pattern: '\\.rs$'
checks:
  lint:
    checks:
      ok:
        name: OK
        command: 'true'
        triggers:
          file_pattern: rust
  tests:
    name: Unit Tests
    checks:
      bad:
        name: Bad
        command: {bad_command}
        triggers:
          file_pattern: rust
"
    )
}

/// Config whose `bad` check prints `bad <x>` and fails
fn failing() -> String {
    config("echo 'bad <x>' && false")
}

#[test]
fn json_on_stdout_is_only_the_report_and_exits_1() {
    let (_tmp, out) = run_config_env(&failing(), &["--format", "json", "-f", "a.rs"], &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["changed_files"], 1);
    assert_eq!(doc["summary"]["failed"], 1);
    assert_eq!(doc["checks"][0]["id"], "ok");
    assert_eq!(doc["checks"][0]["group"], "lint");
    assert_eq!(doc["checks"][1]["status"], "failed");
    assert_eq!(doc["checks"][1]["output"], "bad <x>\n");
}

#[test]
fn junit_output_file_keeps_text_on_stdout() {
    let args = ["--format", "junit", "--output", "r.xml", "-f", "a.rs"];
    let (tmp, out) = run_config_env(&failing(), &args, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let doc = std::fs::read_to_string(tmp.path().join("r.xml")).unwrap();
    assert!(doc.starts_with("<?xml"), "{doc}");
    assert!(
        doc.contains("<testsuite name=\"tests\" tests=\"1\" failures=\"1\""),
        "{doc}"
    );
    assert!(
        doc.contains("<failure message=\"failed\">bad &lt;x&gt;"),
        "{doc}"
    );
    let text = stdout(&out);
    assert!(text.contains("── Summary ──"), "{text}");
    assert!(!text.contains("<?xml"), "{text}");
}

#[test]
fn passing_json_output_file_exits_0() {
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let (tmp, out) = run_config_env(&config("'true'"), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    let doc = std::fs::read_to_string(tmp.path().join("r.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&doc).unwrap();
    assert_eq!(doc["summary"]["passed"], 2);
}

#[test]
fn no_checks_run_still_writes_valid_docs() {
    // Nothing matches `.rs`: both checks wait on-demand, which simple mode never runs
    let (_tmp, out) = run_config_env(&failing(), &["--format", "json", "-f", "README.md"], &[]);
    assert_code(&out, exit::SUCCESS);
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["checks"], serde_json::json!([]));
    let (_tmp, out) = run_config_env(&failing(), &["--format", "junit", "-f", "README.md"], &[]);
    assert_code(&out, exit::SUCCESS);
    assert!(stdout(&out).trim_end().ends_with("</testsuites>"));
}

#[test]
fn unwritable_output_file_is_an_error() {
    let args = [
        "--format",
        "json",
        "--output",
        "no/such/dir/r.json",
        "-f",
        "a.rs",
    ];
    let (_tmp, out) = run_config_env(&config("'true'"), &args, &[]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Failed to write report"), "{stderr}");
}

#[test]
fn failed_checks_exit_1_even_if_report_write_fails() {
    let args = ["--format", "json", "--output", "no/such/dir/r.json"];
    let (_tmp, out) = run_config_env(&failing(), &[&args[..], &["-f", "a.rs"]].concat(), &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Failed to write report"), "{stderr}");
}

#[test]
fn stale_output_file_is_removed_when_run_stops_early() {
    let tmp = tempfile::TempDir::new().unwrap();
    let report = tmp.path().join("r.json");
    std::fs::write(&report, "{\"stale\": true}").unwrap();
    // Edge case: unparsable config, so the run stops before any check
    std::fs::write(tmp.path().join("ci-tui.yaml"), "checks: [").unwrap();
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::CONFIG_ERROR);
    assert!(!report.exists(), "stale report left in place");
}

#[test]
fn format_with_list_is_a_usage_error() {
    let (_tmp, out) = run_config_env(&failing(), &["--format", "json", "--list"], &[]);
    assert_code(&out, exit::CONFIG_ERROR);
}

#[test]
fn github_actions_annotates_text_output() {
    let env = [("GITHUB_ACTIONS", "true")];
    let (_tmp, out) = run_config_env(&failing(), &["-s", "-f", "a.rs"], &env);
    assert_code(&out, exit::CHECKS_FAILED);
    let text = stdout(&out);
    assert!(text.contains("::group::LINT\n"), "{text}");
    assert!(text.contains("::group::UNIT TESTS\n"), "{text}");
    assert_eq!(text.matches("::endgroup::").count(), 2, "{text}");
    assert!(
        text.contains("::error title=bad::bad failed%0Abad <x>\n"),
        "{text}"
    );
}

#[test]
fn github_actions_does_not_annotate_report_on_stdout() {
    let env = [("GITHUB_ACTIONS", "true")];
    let (_tmp, out) = run_config_env(&failing(), &["--format", "json", "-f", "a.rs"], &env);
    assert_code(&out, exit::CHECKS_FAILED);
    let text = stdout(&out);
    assert!(!text.contains("::"), "{text}");
    serde_json::from_str::<serde_json::Value>(&text).unwrap();
}

#[test]
fn text_output_without_github_actions_has_no_annotations() {
    let (_tmp, out) = run_config_env(&failing(), &["-s", "-f", "a.rs"], &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let text = stdout(&out);
    assert!(
        !text.contains("::group::") && !text.contains("::error"),
        "{text}"
    );
    assert!(text.contains("── UNIT TESTS ──"), "{text}");
}

// Edge case: raw YAML with timed commands; `max_parallel: 3` so the
// parallel group overlaps on any CPU count.
/// Local-mode config: sequential group `setup` (pre-command sleeping 0.5 s,
/// instant `quick`), then parallel group `par` (`p1`..`p3`, 0.5 s each)
const TIMED: &str = "version: 2
runner: local
max_parallel: 3
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns: {}
checks:
  setup:
    pre_commands:
      - { name: prepare, command: 'sleep 0.5' }
    checks:
      quick: { name: Quick, command: 'true' }
  par:
    parallel: true
    checks:
      p1: { name: P1, command: 'sleep 0.5' }
      p2: { name: P2, command: 'sleep 0.5' }
      p3: { name: P3, command: 'sleep 0.5' }
";

/// `time` attribute of `doc`'s first line containing `element`, in ms
/// (exact: the report writes seconds with 3 decimals)
fn time_of(doc: &str, element: &str) -> u64 {
    let line = doc
        .lines()
        .find(|l| l.contains(element))
        .unwrap_or_else(|| panic!("no {element} in {doc}"));
    let (_, rest) = line.split_once(" time=\"").unwrap();
    let secs = rest.split('"').next().unwrap();
    secs.replace('.', "").parse().unwrap()
}

/// `time` of `<testsuite name="group">`
fn suite_time(doc: &str, group: &str) -> u64 {
    time_of(doc, &format!("<testsuite name=\"{group}\""))
}

/// `time` of `<testcase name="id">`
fn case_time(doc: &str, id: &str) -> u64 {
    time_of(doc, &format!("<testcase name=\"{id}\""))
}

/// #326: each `<testsuite time>` is its group's wall time: pre-commands
/// included, overlapping parallel checks counted once, all suites within
/// the run's total
#[test]
fn junit_suite_time_is_group_wall_time() {
    let (_tmp, out) = run_config_env(TIMED, &["--format", "junit", "-f", "a.rs"], &[]);
    assert_code(&out, exit::SUCCESS);
    let doc = stdout(&out);
    let total = time_of(&doc, "<testsuites ");

    let case_times: Vec<u64> = ["p1", "p2", "p3"]
        .iter()
        .map(|id| case_time(&doc, id))
        .collect();
    let cases: u64 = case_times.iter().sum();
    let longest = *case_times.iter().max().unwrap();
    let par = suite_time(&doc, "par");
    assert!(cases >= 1500, "testcase times are the checks' own: {doc}");
    // Each testcase ran inside the suite's interval
    assert!(
        par >= longest,
        "par {par} below its longest case {longest}: {doc}"
    );
    assert!(
        par < cases,
        "par {par} not below its cases' sum {cases}: {doc}"
    );
    assert!(par <= total, "{doc}");

    let setup = suite_time(&doc, "setup");
    let quick = case_time(&doc, "quick");
    assert!(
        setup >= quick + 500,
        "setup {setup} without its pre-command: {doc}"
    );

    let suites = setup + par;
    assert!(suites <= total, "suites {suites} > total {total}: {doc}");
}

/// #326: testcase time stays the check's own; a group of only cached
/// checks takes about no time
#[test]
fn junit_cached_group_suite_time_is_about_zero() {
    let tmp = project(&config("'sleep 0.3'"), true);
    let junit = ["--format", "junit"];
    let first = simple_run(tmp.path(), &junit);
    assert_code(&first, exit::SUCCESS);
    let doc = stdout(&first);
    let ran = case_time(&doc, "bad");
    assert!(ran >= 300, "{doc}");

    let second = simple_run(tmp.path(), &junit);
    assert_code(&second, exit::SUCCESS);
    let doc = stdout(&second);
    let cached = "<testcase name=\"bad\" classname=\"tests\" time=\"0.000\"/>";
    assert!(doc.contains(cached), "{doc}");
    // Relative to the first run, so CI load cannot fail it
    let suite = suite_time(&doc, "tests");
    assert!(suite < ran / 3, "cached suite {suite} vs run {ran}: {doc}");
}
