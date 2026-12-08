//! Console modes on a stdout that fails (#278): a closed pipe (`| head`) or
//! a full disk (`/dev/full`) never panics. The run stops at once (running
//! commands killed, nothing later starts) and exits 0 / 1 by what finished
//! before (closed pipe) or 3 (other write errors).
//!
//! Linux only: `/dev/full`, `/proc/<pid>/stat`.
#![cfg(target_os = "linux")]

use ci_tui::exit;

mod common;
use common::configs::{local_yaml, YAML_HEAD};
use common::{assert_code, ci_tui_command, is_dead, project, stderr, stdout, wait_until, write};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

/// Shell: wait (up to 20 s) for file `gate`, which [`run_cut_at`] creates
/// once it closed stdout
const AWAIT_GATE: &str = "for i in $(seq 400); do [ -e gate ] && break; sleep 0.05; done";

/// Shell: write this shell's pid to `<name>.pid`, then become `sleep 30`
fn pid_then_sleep(name: &str) -> String {
    format!("echo $$ > {name}.pid.tmp; mv {name}.pid.tmp {name}.pid; exec sleep 30")
}

/// The ci-tui binary in `dir` ([`ci_tui_command`]), stdout to `stdout`,
/// stderr captured
fn spawn(dir: &Path, args: &[&str], stdout: Stdio) -> Child {
    ci_tui_command(dir)
        .args(args)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Run with stdout a pipe whose reader is closed before the start: the
/// first write fails with `BrokenPipe`
fn run_closed(dir: &Path, args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    spawn(dir, args, writer.into()).wait_with_output().unwrap()
}

/// Run with stdout `/dev/full`: every write fails with "no space left"
fn run_full(dir: &Path, args: &[&str]) -> Output {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    spawn(dir, args, full.into()).wait_with_output().unwrap()
}

/// Run with stdout `/dev/full` and stderr a pipe whose reader is closed:
/// every write to either fails
fn run_full_no_stderr(dir: &Path, args: &[&str]) -> Output {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ci_tui_command(dir)
        .args(args)
        .stdout(full)
        .stderr(writer)
        .output()
        .unwrap()
}

/// Run with stdout a pipe nobody reads, closed once file `marker` exists
/// in `dir` (asserted, 20 s at most); then file `gate` is created
/// ([`AWAIT_GATE`]). The output and the run time.
fn run_cut_at(dir: &Path, args: &[&str], marker: &str) -> (Output, Duration) {
    run_cut_after(dir, args, marker, Duration::ZERO)
}

/// [`run_cut_at`], closing stdout `settle` after `marker` showed up (time
/// for ci-tui to take what then happens, e.g. a check exiting after
/// writing the marker)
fn run_cut_after(dir: &Path, args: &[&str], marker: &str, settle: Duration) -> (Output, Duration) {
    let start = Instant::now();
    let (reader, writer) = std::io::pipe().unwrap();
    let child = spawn(dir, args, writer.into());
    let seen = wait_until(Duration::from_secs(20), || dir.join(marker).exists());
    std::thread::sleep(settle);
    drop(reader);
    write(dir, "gate", "");
    let out = child.wait_with_output().unwrap();
    assert!(seen, "{marker} never showed up: {}", stderr(&out));
    (out, start.elapsed())
}

/// Assert the process whose pid is in `<dir>/<name>.pid` is gone (a short
/// grace for the kill to land)
fn assert_killed(dir: &Path, name: &str) {
    let pid = std::fs::read_to_string(dir.join(format!("{name}.pid"))).unwrap();
    let pid: u32 = pid.trim().parse().unwrap();
    let gone = wait_until(Duration::from_secs(5), || is_dead(pid));
    assert!(gone, "{name} (pid {pid}) outlived ci-tui");
}

/// Assert no panic report on stderr (incl. Rust's `failed printing to stdout`)
fn assert_no_panic(out: &Output) {
    let err = stderr(out);
    assert!(!err.contains("panicked"), "{err}");
    assert!(!err.contains("failed printing"), "{err}");
}

/// Edge case: three local-mode groups for a cut between them: `g1` runs
/// check `c1` (`c1_cmd`), `g2` check `c2` touching `c2_started`, then
/// waiting for the gate; `g3` check `c3` touching `c3_ran`
fn cut_between_groups(c1_cmd: &str) -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    checks:
      c1:
        name: C1
        command: {c1_cmd}
  g2:
    checks:
      c2:
        name: C2
        command: touch c2_started; {AWAIT_GATE}
  g3:
    checks:
      c3:
        name: C3
        command: touch c3_ran
"
    )
}

#[test]
fn simple_on_closed_stdout_exits_0_without_panic() {
    let tmp = project(&local_yaml("touch ran"), false);
    let out = run_closed(tmp.path(), &["--simple", "--no-color", "--files", "a.rs"]);
    assert_code(&out, exit::SUCCESS);
    assert_no_panic(&out);
    // The header was the first write: no check starts after it failed
    assert!(!tmp.path().join("ran").exists());
}

/// Closed pipe mid-run: exit code from the checks that finished before the
/// cut (`c1`, `c2`), later groups never start
#[rstest::rstest]
#[case::earlier_check_failed("'false'", exit::CHECKS_FAILED)]
#[case::earlier_checks_passed("'true'", exit::SUCCESS)]
fn simple_cut_mid_run_exits_by_finished_checks(#[case] c1_cmd: &str, #[case] code: i32) {
    let tmp = project(&cut_between_groups(c1_cmd), false);
    let args = ["--simple", "--no-color", "--files", "a.rs"];
    let (out, _) = run_cut_at(tmp.path(), &args, "c2_started");
    assert_code(&out, code);
    assert_no_panic(&out);
    assert!(!tmp.path().join("c3_ran").exists(), "g3 ran after the cut");
}

#[test]
fn simple_cut_still_writes_report_file_with_results_so_far() {
    let tmp = project(&cut_between_groups("'false'"), false);
    let args = [
        "--simple",
        "--no-color",
        "--files",
        "a.rs",
        "--format",
        "json",
        "--output",
        "r.json",
    ];
    let (out, _) = run_cut_at(tmp.path(), &args, "c2_started");
    assert_code(&out, exit::CHECKS_FAILED);
    let report = std::fs::read_to_string(tmp.path().join("r.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(doc["summary"]["incomplete"], true, "{report}");
    assert_eq!(doc["summary"]["not_run"], 1, "{report}");
    let statuses: Vec<(&str, &str)> = doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap(), c["status"].as_str().unwrap()))
        .collect();
    let expected = [("c1", "failed"), ("c2", "passed"), ("c3", "not_run")];
    assert_eq!(statuses, expected, "{report}");
}

/// Guard: a run that was not cut off says so
#[test]
fn simple_report_file_of_full_run_is_complete() {
    let tmp = project(&local_yaml("'true'"), false);
    let args = [
        "--simple", "--files", "a.rs", "--format", "json", "--output", "r.json",
    ];
    let out = common::run_ci_tui(tmp.path(), &args);
    assert_code(&out, exit::SUCCESS);
    let report = std::fs::read_to_string(tmp.path().join("r.json")).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(doc["summary"]["incomplete"], false, "{report}");
    assert_eq!(doc["summary"]["not_run"], 0, "{report}");
}

/// Edge case: `g1`'s pre-command `p1` (`on_failure: abort`) waits for the
/// gate, then fails; its checks and group `g2`'s must never run
fn abort_after_gate() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    pre_commands:
      - name: p1
        command: touch p1_started; {AWAIT_GATE}; exit 1
    checks:
      c1:
        name: C1
        command: touch c1_ran
  g2:
    checks:
      c2:
        name: C2
        command: touch c2_ran
"
    )
}

/// The failed pre-command's line is the write that hits the closed pipe:
/// its checks still count as blocked (failed)
#[test]
fn simple_cut_at_aborting_pre_command_exits_1() {
    let tmp = project(&abort_after_gate(), false);
    let args = ["--simple", "--no-color", "--files", "a.rs"];
    let (out, _) = run_cut_at(tmp.path(), &args, "p1_started");
    assert_code(&out, exit::CHECKS_FAILED);
    assert_no_panic(&out);
    for never in ["c1_ran", "c2_ran"] {
        assert!(!tmp.path().join(never).exists(), "{never} ran");
    }
}

/// Edge case: group `g1`'s pre-command `p1` fails ignored with a line
/// larger than a pipe buffer, so printing it blocks (nobody reads) while
/// `p2` runs; the cut lands during that print
fn cut_during_setup() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    pre_commands:
      - name: p1
        command: head -c 200000 /dev/zero | tr '\\0' x; exit 1
        on_failure: continue
      - name: p2
        command: {}
    checks:
      c1:
        name: C1
        command: touch c1_ran
  g2:
    checks:
      c2:
        name: C2
        command: touch c2_ran
",
        pid_then_sleep("p2")
    )
}

#[test]
fn simple_cut_during_setup_kills_running_pre_command() {
    let tmp = project(&cut_during_setup(), false);
    let args = ["--simple", "--no-color", "--files", "a.rs"];
    let (out, elapsed) = run_cut_at(tmp.path(), &args, "p2.pid");
    // Nothing finished before the cut (p1's failure is ignored)
    assert_code(&out, exit::SUCCESS);
    assert_no_panic(&out);
    assert!(
        elapsed < Duration::from_secs(20),
        "waited for p2: {elapsed:?}"
    );
    assert_killed(tmp.path(), "p2");
    for later in ["c1_ran", "c2_ran"] {
        assert!(!tmp.path().join(later).exists(), "{later} after the cut");
    }
}

#[test]
fn simple_on_full_disk_exits_3_naming_stdout() {
    let tmp = project(&local_yaml("touch ran"), false);
    let out = run_full(tmp.path(), &["--simple", "--no-color", "--files", "a.rs"]);
    assert_code(&out, exit::ENV_ERROR);
    assert_no_panic(&out);
    let err = stderr(&out);
    assert!(err.contains("Error: Failed to write to stdout"), "{err}");
    // Guard: error reports carry no ANSI with color off
    assert!(!err.contains('\x1b'), "{err:?}");
    assert!(
        !tmp.path().join("ran").exists(),
        "check ran after the failed print"
    );
}

/// Edge case: verification of a parallel group: `a` waits for the gate,
/// `b` sleeps; group `later` verifies `c` (touching `c_ran`). Every fix
/// passes.
fn fix_verify_parallel() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g:
    parallel: true
    checks:
      a:
        name: A
        command: {AWAIT_GATE}
        fix_command: 'true'
      b:
        name: B
        command: {}
        fix_command: 'true'
  later:
    checks:
      c:
        name: C
        command: touch c_ran
        fix_command: 'true'
",
        pid_then_sleep("b")
    )
}

#[test]
fn fix_cut_during_parallel_verify_kills_checks() {
    let tmp = project(&fix_verify_parallel(), false);
    let args = ["--fix", "--no-color", "--files", "a.rs"];
    let (out, elapsed) = run_cut_at(tmp.path(), &args, "b.pid");
    // Every fix (and `a`'s verification, if it finished) passed
    assert_code(&out, exit::SUCCESS);
    assert_no_panic(&out);
    assert!(
        elapsed < Duration::from_secs(20),
        "waited for b: {elapsed:?}"
    );
    assert_killed(tmp.path(), "b");
    assert!(
        !tmp.path().join("c_ran").exists(),
        "c verified after the cut"
    );
}

/// Edge case: fix of `f1` fails, then fix of `f2` (next group) waits for
/// the gate; group `g3`'s fix touches `f3_ran`
fn fix_failed_then_cut() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    checks:
      f1:
        name: F1
        command: 'true'
        fix_command: 'false'
  g2:
    checks:
      f2:
        name: F2
        command: 'true'
        fix_command: touch f2_started; {AWAIT_GATE}
  g3:
    checks:
      f3:
        name: F3
        command: 'true'
        fix_command: touch f3_ran
"
    )
}

#[test]
fn fix_cut_after_failed_fix_exits_1() {
    let tmp = project(&fix_failed_then_cut(), false);
    let args = ["--fix", "--no-color", "--files", "a.rs"];
    let (out, _) = run_cut_at(tmp.path(), &args, "f2_started");
    assert_code(&out, exit::CHECKS_FAILED);
    assert_no_panic(&out);
    assert!(!tmp.path().join("f3_ran").exists(), "f3 ran after the cut");
}

#[test]
fn fix_on_full_disk_exits_3_before_any_fix() {
    let config = format!("{}        fix_command: touch fixed\n", local_yaml("'true'"));
    let tmp = project(&config, false);
    let out = run_full(tmp.path(), &["--fix", "--no-color", "--files", "a.rs"]);
    assert_code(&out, exit::ENV_ERROR);
    assert_no_panic(&out);
    let err = stderr(&out);
    assert!(err.contains("Error: Failed to write to stdout"), "{err}");
    assert!(!tmp.path().join("fixed").exists());
}

/// How stdout fails
#[derive(Debug, Clone, Copy)]
enum BrokenStdout {
    /// Reader gone (`| head`): not an error, exit 0
    ClosedPipe,
    /// `/dev/full`: an error, exit 3
    FullDisk,
}

/// `--list` and the subcommands (`init` in a dir without a config); the
/// `schema` cases are guards (it already tolerated both)
#[rstest::rstest]
#[case::list(&["--list", "--files", "a.rs"], true)]
#[case::validate(&["validate"], true)]
#[case::init(&["init", "new.yaml"], false)]
#[case::schema(&["schema"], false)]
fn printing_command_on_broken_stdout(
    #[case] args: &[&str],
    #[case] config: bool,
    #[values(BrokenStdout::ClosedPipe, BrokenStdout::FullDisk)] broken: BrokenStdout,
) {
    let tmp = match config {
        true => project(&local_yaml("'true'"), false),
        false => tempfile::TempDir::new().unwrap(),
    };
    let out = match broken {
        BrokenStdout::ClosedPipe => run_closed(tmp.path(), args),
        BrokenStdout::FullDisk => run_full(tmp.path(), args),
    };
    assert_no_panic(&out);
    let err = stderr(&out);
    match broken {
        BrokenStdout::ClosedPipe => assert_code(&out, exit::SUCCESS),
        BrokenStdout::FullDisk => {
            assert_code(&out, exit::ENV_ERROR);
            assert!(err.contains("Error: Failed to write to stdout"), "{err}");
        }
    }
}

#[test]
fn closed_stderr_is_ignored() {
    // Edge case: pre-command `p` fails ignored, so its line goes to stderr
    // next to a JSON report on stdout
    let config = format!(
        "{YAML_HEAD}runner: local
checks:
  g:
    pre_commands:
      - name: p
        command: 'false'
        on_failure: continue
    checks:
      c:
        name: C
        command: 'true'
"
    );
    // A git repo: local mode then warns about nothing on stderr
    let tmp = project(&config, true);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let args = [
        "--format",
        "json",
        "--no-color",
        "--no-cache",
        "--files",
        "a.rs",
    ];
    let out = ci_tui_command(tmp.path())
        .args(args)
        .stderr(writer)
        .output()
        .unwrap();
    assert_code(&out, exit::SUCCESS);
    assert!(stdout(&out).contains(r#""version": 1"#), "{}", stdout(&out));
}

/// Stdout and stderr both fail: the stdout error has nowhere to go, the
/// exit code still says it
#[rstest::rstest]
#[case::schema(&["schema", "--no-color"])]
#[case::simple(&["--simple", "--no-color", "--files", "a.rs"])]
fn stdout_and_stderr_failing_exits_3(#[case] args: &[&str]) {
    let tmp = project(&local_yaml("touch ran"), false);
    let out = run_full_no_stderr(tmp.path(), args);
    assert_code(&out, exit::ENV_ERROR);
    assert!(!tmp.path().join("ran").exists());
}

/// Guard: a JSON report on a closed stdout is a write error (exit 3) unless
/// a check failed, which decides the exit code (1)
#[rstest::rstest]
#[case::check_failed("'false'", exit::CHECKS_FAILED)]
#[case::checks_passed("'true'", exit::ENV_ERROR)]
fn json_report_on_closed_stdout(#[case] command: &str, #[case] code: i32) {
    let tmp = project(&local_yaml(command), false);
    let out = run_closed(tmp.path(), &["--format", "json", "--files", "a.rs"]);
    assert_code(&out, code);
    assert_no_panic(&out);
    let err = stderr(&out);
    assert!(err.contains("Failed to write report to stdout"), "{err}");
}

/// Edge case: parallel verify group: allowed failure `a` prints a line
/// larger than a pipe buffer at once (the print blocks: nobody reads),
/// required `b` fails later, its result queued behind that print
fn fix_verify_queued_failure() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g:
    parallel: true
    checks:
      a:
        name: A
        command: {BIG_LINE}; exit 1
        allow_failure: true
        fix_command: 'true'
      b:
        name: B
        command: sleep 0.5; touch b_done; exit 1
        fix_command: 'true'
"
    )
}

/// Shell: print a 200 KB line (more than a pipe buffer)
const BIG_LINE: &str = "head -c 200000 /dev/zero | tr '\\0' x";

#[test]
fn fix_counts_verification_queued_when_stdout_closed() {
    let tmp = project(&fix_verify_queued_failure(), false);
    let args = ["--fix", "--no-color", "--files", "a.rs"];
    // `b` exits right after its marker: give its result time to queue
    let settle = Duration::from_secs(1);
    let (out, _) = run_cut_after(tmp.path(), &args, "b_done", settle);
    assert_code(&out, exit::CHECKS_FAILED);
    assert_no_panic(&out);
}

/// Edge case: verify group `g1`'s check `a` waits for the gate, then fails
/// with a large line; group `g2`'s pre-command touches `p2_ran`
fn fix_verify_two_groups() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    checks:
      a:
        name: A
        command: touch a_started; {AWAIT_GATE}; {BIG_LINE}; exit 1
        fix_command: 'true'
  g2:
    pre_commands:
      - name: p2
        command: touch p2_ran
    checks:
      b:
        name: B
        command: 'true'
        fix_command: 'true'
"
    )
}

/// The verification run does not go ahead into the next group before the
/// previous group's results were printed
#[test]
fn fix_cut_at_group_end_starts_no_next_group() {
    let tmp = project(&fix_verify_two_groups(), false);
    let args = ["--fix", "--no-color", "--files", "a.rs"];
    let (out, _) = run_cut_at(tmp.path(), &args, "a_started");
    assert_code(&out, exit::CHECKS_FAILED);
    assert_no_panic(&out);
    assert!(
        !tmp.path().join("p2_ran").exists(),
        "g2's pre-command ran after the cut"
    );
}

/// Edge case: group `g1`'s pre-command `p1` (`on_failure: continue`) takes
/// 0.35 s, waits for the gate, then fails ignored: printing that failure
/// cuts the run with no result in `g1`; group `g2` never starts
fn cut_at_ignored_pre_command() -> String {
    format!(
        "{YAML_HEAD}runner: local
checks:
  g1:
    pre_commands:
      - name: p1
        command: sleep 0.35; touch p1_started; {AWAIT_GATE}; exit 1
        on_failure: continue
    checks:
      c1:
        name: C1
        command: 'true'
  g2:
    checks:
      c2:
        name: C2
        command: 'true'
"
    )
}

/// `time` (ms) of the `<testsuite name="group"` line in JUnit `doc`
fn suite_time(doc: &str, group: &str) -> u64 {
    let line = doc
        .lines()
        .find(|l| l.contains(&format!("<testsuite name=\"{group}\"")))
        .unwrap_or_else(|| panic!("no suite {group}: {doc}"));
    let (_, rest) = line.split_once(" time=\"").unwrap();
    rest.split('"')
        .next()
        .unwrap()
        .replace('.', "")
        .parse()
        .unwrap()
}

/// #326: a group cut off in its setup keeps its wall time on its not-run
/// JUnit suite; a group that never started takes none
#[test]
fn simple_cut_in_setup_keeps_group_time_in_junit() {
    let tmp = project(&cut_at_ignored_pre_command(), false);
    let args = [
        "--simple",
        "--no-color",
        "--files",
        "a.rs",
        "--format",
        "junit",
        "--output",
        "r.xml",
    ];
    let (out, _) = run_cut_at(tmp.path(), &args, "p1_started");
    assert_code(&out, exit::SUCCESS);
    assert_no_panic(&out);
    let doc = std::fs::read_to_string(tmp.path().join("r.xml")).unwrap();
    assert!(doc.contains("<skipped message=\"not run"), "{doc}");
    assert!(suite_time(&doc, "g1") >= 350, "{doc}");
    assert_eq!(suite_time(&doc, "g2"), 0, "{doc}");
}
