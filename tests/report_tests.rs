//! End-to-end `--format json|junit` / `--output` reports and GitHub Actions
//! annotations of the binary in simple mode (see `ci_tui::report`).

use ci_tui::exit;

mod common;
use common::{assert_code, commit, git, project, run_ci_tui_env, run_config_env, stderr, stdout};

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
    // `/dev/full` opens fine and fails on write: the late write is the error
    let args = ["--format", "json", "--output", "/dev/full", "-f", "a.rs"];
    let (_tmp, out) = run_config_env(&config("'true'"), &args, &[]);
    assert_code(&out, exit::ENV_ERROR);
    let stderr = stderr(&out);
    assert!(stderr.contains("Failed to write report"), "{stderr}");
}

#[test]
fn failed_checks_exit_1_even_if_report_write_fails() {
    let args = ["--format", "json", "--output", "/dev/full", "-f", "a.rs"];
    let (_tmp, out) = run_config_env(&failing(), &args, &[]);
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

/// Git repo project with `a.rs` committed then edited and an untracked
/// `out/r.json` left by a previous run; its `js` check runs for any changed
/// `.json` file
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
fn output_file_is_never_a_changed_file(#[case] output: &str, #[case] extra: &[&str]) {
    let tmp = repo_with_old_report();
    if output == "link.json" {
        // Edge case: the link and its target are both the report
        std::os::unix::fs::symlink("out/r.json", tmp.path().join(output)).unwrap();
    }
    if extra.contains(&"--staged") {
        git(tmp.path(), &["add", "-A"]);
    }
    let args = [&["--format", "json", "--output", output][..], extra].concat();
    let out = run_ci_tui_env(tmp.path(), &args, &[]);
    assert_code(&out, exit::SUCCESS);
    let doc = read_report(&tmp.path().join("out/r.json"));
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
