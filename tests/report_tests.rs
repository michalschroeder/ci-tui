//! End-to-end `--format json|junit` / `--output` reports and GitHub Actions
//! annotations of the binary in simple mode (see `ci_tui::report`).

use ci_tui::exit;

mod common;
use common::{
    assert_code, commit, git, project, run_ci_tui_env, run_config_env, simple_run, stderr, stdout,
};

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
    // The report opens at start, then a check turns it into a dir: the late
    // write is the error
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let (_tmp, out) = run_config_env(&config("'rm r.json && mkdir r.json'"), &args, &[]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains("Failed to write report"), "{stderr}");
}

#[test]
fn failed_checks_exit_1_even_if_report_write_fails() {
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let failing = config("'rm r.json && mkdir r.json && false'");
    let (_tmp, out) = run_config_env(&failing, &args, &[]);
    assert_code(&out, exit::CHECKS_FAILED);
    let stderr = stderr(&out);
    assert!(stderr.contains("Failed to write report"), "{stderr}");
}

#[test]
fn unopenable_output_file_fails_before_any_check() {
    let args = [
        "--format",
        "json",
        "--output",
        "no/such/dir/r.json",
        "-f",
        "a.rs",
    ];
    let (tmp, out) = run_config_env(&config("touch ran"), &args, &[]);
    assert_code(&out, exit::ENV_ERROR);
    assert!(!tmp.path().join("ran").exists(), "a check ran");
    let stderr = stderr(&out);
    assert!(stderr.contains("no/such/dir/r.json"), "{stderr}");
}

#[test]
fn stale_output_file_is_emptied_when_run_stops_early() {
    // Edge case: unparsable config, so the run stops before any check
    let tmp = project("checks: [", false);
    let report = tmp.path().join("r.json");
    std::fs::write(&report, "{\"stale\": true}").unwrap();
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::CONFIG_ERROR);
    let left = std::fs::read_to_string(&report).expect("report file kept");
    assert_eq!(left, "", "stale report left in place");
}

/// Run the binary in `dir`; a run still going after 30 s is killed and
/// fails the test (a blocking open of the report)
fn run_with_deadline(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let child = common::ci_tui_command(dir)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let child = std::cell::RefCell::new(child);
    let done = common::wait_until(std::time::Duration::from_secs(30), || {
        child.borrow_mut().try_wait().unwrap().is_some()
    });
    let mut child = child.into_inner();
    if !done {
        child.kill().unwrap();
        panic!("ci-tui still running: blocked on the report file");
    }
    child.wait_with_output().unwrap()
}

/// Make a named pipe at `path`
fn mkfifo(path: &std::path::Path) {
    let status = std::process::Command::new("mkfifo").arg(path).status();
    assert!(status.unwrap().success());
}

#[rstest::rstest]
#[case::fifo("r.json")]
#[case::symlink_to_fifo("link.json")]
fn named_pipe_output_fails_before_any_check(#[case] output: &str) {
    let tmp = project(&config("touch ran"), false);
    mkfifo(&tmp.path().join("r.json"));
    std::os::unix::fs::symlink("r.json", tmp.path().join("link.json")).unwrap();
    let args = ["--format", "json", "--output", output, "-f", "a.rs"];
    let out = run_with_deadline(tmp.path(), &args);
    assert_code(&out, exit::ENV_ERROR);
    assert!(!tmp.path().join("ran").exists(), "a check ran");
    let stderr = stderr(&out);
    assert!(stderr.contains("named pipe"), "{stderr}");
}

#[test]
fn output_replaced_by_a_named_pipe_mid_run_fails_the_write() {
    let tmp = project(&config("'rm r.json && mkfifo r.json'"), false);
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_with_deadline(tmp.path(), &args);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("Failed to write report") && stderr.contains("named pipe"),
        "{stderr}"
    );
}

/// The JSON report at `path`
fn read_report(path: &std::path::Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path).expect("report written");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("report is not JSON: {e}"))
}

#[rstest::rstest]
#[case::removed("rm r.json")]
#[case::replaced_by_longer("'printf %020000d 0 > r.json'")]
fn report_is_written_by_path_whatever_a_check_did_to_it(#[case] command: &str) {
    let tmp = project(&config(command), false);
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    assert_eq!(
        read_report(&tmp.path().join("r.json"))["summary"]["passed"],
        2
    );
}

#[test]
fn output_symlink_writes_its_target_and_stays_a_link() {
    let tmp = project(&config("'true'"), false);
    let target = tmp.path().join("target.json");
    std::fs::write(&target, "{\"stale\": true}").unwrap();
    let link = tmp.path().join("r.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(read_report(&target)["summary"]["passed"], 2);
}

#[test]
fn output_file_keeps_hard_links_and_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = project(&config("'true'"), false);
    let report = tmp.path().join("r.json");
    std::fs::write(&report, "{\"stale\": true}").unwrap();
    std::fs::set_permissions(&report, std::fs::Permissions::from_mode(0o600)).unwrap();
    let other = tmp.path().join("other.json");
    std::fs::hard_link(&report, &other).unwrap();
    let args = ["--format", "json", "--output", "r.json", "-f", "a.rs"];
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    let meta = std::fs::metadata(&report).unwrap();
    assert_eq!(meta.ino(), std::fs::metadata(&other).unwrap().ino());
    assert_eq!(meta.nlink(), 2);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(read_report(&other)["summary"]["passed"], 2);
}

/// Git repo project with `a.rs` committed then edited, `fixture.json`
/// committed unchanged and an untracked `out/r.json` left by a previous run;
/// its `js` check runs for any changed `.json` file
fn repo_with_old_report() -> tempfile::TempDir {
    // Edge case: a check triggered by the report's own extension
    let json_group = "  json:
    checks:
      js:
        name: JS
        command: 'true'
        triggers:
          file_pattern: json
";
    let json_pattern = "file_patterns:\n  json:\n    pattern: '\\.json$'\n";
    let yaml = config("'true'").replace("file_patterns:\n", json_pattern) + json_group;
    let tmp = project(&yaml, true);
    common::write(tmp.path(), "fixture.json", "{}");
    git(tmp.path(), &["add", "."]);
    commit(tmp.path(), "init");
    common::write(tmp.path(), "a.rs", "fn a() { }\n");
    common::write(tmp.path(), "out/r.json", "{\"stale\": true}");
    tmp
}

#[rstest::rstest]
#[case::detected("out/r.json", &["--base", "HEAD"])]
#[case::staged("out/r.json", &["--staged"])]
#[case::listed("out/r.json", &["--files", "a.rs", "out/r.json"])]
#[case::symlink("link.json", &["--base", "HEAD"])]
#[case::hard_link("hard.json", &["--base", "HEAD"])]
fn output_file_is_never_a_changed_file(#[case] output: &str, #[case] extra: &[&str]) {
    let tmp = repo_with_old_report();
    if output == "link.json" {
        // Edge case: the link and its target are both the report
        std::os::unix::fs::symlink("out/r.json", tmp.path().join(output)).unwrap();
    }
    if output == "hard.json" {
        // Edge case: the report is the tracked `fixture.json` under another
        // name, so truncating it changes `fixture.json` too
        std::fs::remove_file(tmp.path().join("out/r.json")).unwrap();
        std::fs::hard_link(tmp.path().join("fixture.json"), tmp.path().join(output)).unwrap();
    }
    if extra.contains(&"--staged") {
        git(tmp.path(), &["add", "-A"]);
    }
    let args = [&["--format", "json", "--output", output][..], extra].concat();
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    let doc = read_report(&tmp.path().join(output));
    assert_eq!(doc["changed_files"], 1, "{doc}");
    let ids: Vec<_> = doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["id"])
        .collect();
    assert_eq!(ids, ["ok", "bad"], "{doc}");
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
