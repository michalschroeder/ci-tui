//! Tests for runner.rs - command building and execution functions
//!
//! This test file covers:
//! - Pure command-building functions (no mocks needed)
//! - Docker command execution (using mocks)
//! - CheckResult factory methods
//! - CheckRunner orchestration

// Test code: nesting limit targets production code (see src/lib.rs)
#![allow(clippy::excessive_nesting)]

use ci_tui::config::DEFAULT_MAX_OUTPUT_LINES;
use ci_tui::runner::{
    build_docker_exec_command, build_docker_run_command, execute_command_with_executor,
    filter_docker_warnings, CheckResult, CheckStatus, OutputSink,
};
use rstest::rstest;
use std::collections::HashMap;

mod common;
use common::{local_sh, mock_executor_success, CommandOutput, MockCommandExecutor};

mod build_docker_exec_command_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn no_env_vars() {
        let env = HashMap::new();
        let cmd = build_docker_exec_command("my-container", &env, "cargo test", "bash");
        assert_eq!(cmd, "docker exec my-container bash -c 'cargo test'");
    }

    #[rstest]
    #[case("FOO", "bar", "-e 'FOO=bar'")]
    #[case("PATH", "/usr/bin", "-e 'PATH=/usr/bin'")]
    fn single_env_var(#[case] key: &str, #[case] val: &str, #[case] expected_flag: &str) {
        let mut env = HashMap::new();
        env.insert(key.to_string(), val.to_string());
        let cmd = build_docker_exec_command("container", &env, "test", "bash");
        assert!(
            cmd.contains(expected_flag),
            "Command '{}' should contain '{}'",
            cmd,
            expected_flag
        );
    }

    #[test]
    fn multiple_env_vars() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        env.insert("BAZ".to_string(), "qux".to_string());
        let cmd = build_docker_exec_command("container", &env, "test", "bash");

        // Both env vars should be present
        assert!(
            cmd.contains("-e 'FOO=bar'"),
            "Command '{}' missing FOO",
            cmd
        );
        assert!(
            cmd.contains("-e 'BAZ=qux'"),
            "Command '{}' missing BAZ",
            cmd
        );
    }

    #[test]
    fn special_characters_in_url() {
        let mut env = HashMap::new();
        env.insert("URL".to_string(), "http://test?a=1&b=2".to_string());
        let cmd = build_docker_exec_command("container", &env, "curl $URL", "bash");

        // URL with special characters should be properly quoted
        assert!(cmd.contains("-e 'URL=http://test?a=1&b=2'"));
    }

    #[test]
    fn single_quote_in_env_value() {
        let mut env = HashMap::new();
        env.insert("MSG".to_string(), "it's working".to_string());
        let cmd = build_docker_exec_command("container", &env, "echo $MSG", "bash");

        // Single quotes in values should be escaped
        assert!(cmd.contains("it'\\''s working"));
    }

    #[test]
    fn single_quote_in_command() {
        let env = HashMap::new();
        let cmd = build_docker_exec_command("container", &env, "echo 'hello world'", "bash");

        // Single quotes in command should be escaped
        assert!(cmd.contains("echo '\\''hello world'\\''"));
    }

    #[test]
    fn command_with_env_flag_placement() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let cmd = build_docker_exec_command("my-container", &env, "cargo test", "bash");

        // Env flags should come before container name and bash -c
        assert_eq!(
            cmd,
            "docker exec -e 'FOO=bar' my-container bash -c 'cargo test'"
        );
    }

    #[test]
    fn custom_shell_sh() {
        let env = HashMap::new();
        let cmd = build_docker_exec_command("my-container", &env, "ls -la", "/bin/sh");
        assert_eq!(cmd, "docker exec my-container /bin/sh -c 'ls -la'");
    }

    #[test]
    fn custom_shell_with_env_vars() {
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let cmd = build_docker_exec_command("container", &env, "test", "/bin/sh");

        // Should use custom shell
        assert!(cmd.contains("/bin/sh -c"));
        assert!(!cmd.contains("bash"));
    }
}

mod build_docker_run_command_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn basic_command() {
        let config = super::common::test_image_config("test-image:latest");
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "bash", &env, "cargo test", "ci-tui-test-1");

        assert!(cmd.starts_with("docker run --rm"));
        assert!(cmd.contains("test-image:latest"));
        assert!(cmd.contains("bash -c 'cargo test'"));
    }

    #[test]
    fn with_custom_shell() {
        let config = super::common::test_image_config("test-image:latest");
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "/bin/sh", &env, "ls", "ci-tui-test-1");

        assert!(cmd.contains("/bin/sh -c 'ls'"));
        assert!(!cmd.contains("bash"));
    }

    #[test]
    fn with_custom_working_directory() {
        let mut config = super::common::test_image_config("test-image:latest");
        config.work_dir = Some("/custom".to_string());
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "bash", &env, "ls", "ci-tui-test-1");

        assert!(cmd.contains("-w /custom"));
    }

    #[test]
    fn with_env_vars() {
        let config = super::common::test_image_config("test-image:latest");
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let cmd = build_docker_run_command(&config, "bash", &env, "test", "ci-tui-test-1");

        assert!(cmd.contains("-e 'FOO=bar'"));
    }

    #[test]
    fn with_volume_mount() {
        let mut config = super::common::test_image_config("test-image:latest");
        config.volume_mount = Some("/host/path:/container/path".to_string());
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "bash", &env, "test", "ci-tui-test-1");

        // Volume mount should be included
        assert!(cmd.contains("-v /host/path:/container/path"));
    }

    #[test]
    fn includes_container_name() {
        let config = super::common::test_image_config("test-image:latest");
        let cmd =
            build_docker_run_command(&config, "bash", &HashMap::new(), "ls", "ci-tui-lint-42-7");

        // Named so cancel/timeout can `docker kill` it
        assert!(cmd.contains("--name ci-tui-lint-42-7 "), "got: {cmd}");
    }

    #[test]
    fn plain_values_stay_unquoted() {
        // guard: quoting leaves safe characters alone (#313)
        let mut config = super::common::test_image_config("alpine:3");
        config.volume_mount = Some(".:/build".to_string());
        let cmd = build_docker_run_command(&config, "bash", &HashMap::new(), "true", "n");

        assert_eq!(
            cmd,
            "docker run --rm --name n -v .:/build -w /app -- alpine:3 bash -c 'true'"
        );
    }

    #[test]
    fn rm_flag_always_present() {
        let config = super::common::test_image_config("test-image:latest");
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "bash", &env, "test", "ci-tui-test-1");

        // --rm flag should be present for auto-cleanup
        assert!(cmd.contains("--rm"));
    }

    #[test]
    fn command_structure_order() {
        let config = super::common::test_image_config("test-image:latest");
        let env = HashMap::new();
        let cmd = build_docker_run_command(&config, "bash", &env, "test", "ci-tui-test-1");

        // Check general structure: docker run --rm [volumes] [env] -w dir image bash -c 'cmd'
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        assert_eq!(parts[0], "docker");
        assert_eq!(parts[1], "run");
        assert_eq!(parts[2], "--rm");
    }
}

mod filter_docker_warnings_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn filters_variable_not_set_warnings() {
        let stderr =
            "WARN[0000] variable is not set. Defaulting to a blank string\nActual error here\n";
        let filtered = filter_docker_warnings(stderr);

        // Note: filter_docker_warnings joins with \n but doesn't preserve trailing newlines
        assert_eq!(filtered, "Actual error here");
    }

    #[test]
    fn preserves_non_warning_lines() {
        let stderr = "Error: something failed\nAnother error line\n";
        let filtered = filter_docker_warnings(stderr);

        // Note: filter_docker_warnings joins with \n but doesn't preserve trailing newlines
        assert_eq!(filtered, "Error: something failed\nAnother error line");
    }

    #[test]
    fn handles_empty_input() {
        let stderr = "";
        let filtered = filter_docker_warnings(stderr);

        assert_eq!(filtered, "");
    }

    #[test]
    fn handles_only_warnings() {
        let stderr = "WARN[0000] variable is not set. Defaulting to a blank string\nWARN[0001] another variable is not set. Defaulting to a blank string\n";
        let filtered = filter_docker_warnings(stderr);

        // When all lines are filtered, the result should be empty or just empty strings joined
        assert!(
            filtered.is_empty() || filtered.trim().is_empty(),
            "filtered: {:?}",
            filtered
        );
    }

    #[test]
    fn mixed_warnings_and_errors() {
        let stderr = "WARN[0000] variable is not set. Defaulting to a blank string
Error: connection failed
WARN[0001] another variable is not set. Defaulting to a blank string
Fatal: cannot continue";

        let filtered = filter_docker_warnings(stderr);

        // Should contain errors but not warnings
        assert!(filtered.contains("Error: connection failed"));
        assert!(filtered.contains("Fatal: cannot continue"));
        assert!(!filtered.contains("variable is not set"));
    }

    #[test]
    fn preserves_line_breaks() {
        let stderr = "Line 1\nLine 2\nLine 3\n";
        let filtered = filter_docker_warnings(stderr);

        // Line structure should be preserved
        let lines: Vec<&str> = filtered.lines().collect();
        assert_eq!(lines.len(), 3);
    }
}

mod execute_docker_command_tests {
    use super::*;
    use mockall::predicate::*;
    use pretty_assertions::assert_eq;
    use std::path::Path;

    /// Compose mode target: `project_dir: ./test`, default service `app`
    fn compose_target() -> ci_tui::runner::ExecTarget {
        common::configs::ConfigBuilder::new().build().runner
    }

    #[tokio::test]
    async fn execute_successful_check() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("app"), eq(Path::new("/app")))
            .returning(|_, _, _| Some("test-container".into()));
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd.contains("cargo test"))
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: "test result: ok. 5 passed\n".to_string(),
                stderr: String::new(),
            });

        let config = compose_target();
        let env = HashMap::new();
        let result = execute_command_with_executor(
            "test-check".to_string(),
            "cargo test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        assert_eq!(result.status, CheckStatus::Passed);
        assert!(result.output.contains("test result: ok"));
        assert!(result.error_output.is_empty());
    }

    #[tokio::test]
    async fn execute_failed_check() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("app"), eq(Path::new("/app")))
            .returning(|_, _, _| Some("test-container".into()));
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd.contains("cargo test"))
            .returning(|_, _, _| CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "error: test failed\n".to_string(),
            });

        let config = compose_target();
        let env = HashMap::new();
        let result = execute_command_with_executor(
            "test-check".to_string(),
            "cargo test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        assert_eq!(result.status, CheckStatus::Failed);
        assert!(result.error_output.contains("test failed"));
    }

    #[tokio::test]
    async fn uses_docker_exec_into_resolved_container_when_service_running() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("app"), eq(Path::new("/app")))
            .returning(|_, _, _| Some("test-container".into()));
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd.starts_with("docker exec test-container "))
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let config = compose_target();
        let env = HashMap::new();
        let _result = execute_command_with_executor(
            "test-check".to_string(),
            "test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;
    }

    #[tokio::test]
    async fn uses_compose_run_when_service_not_running() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("app"), eq(Path::new("/app")))
            .returning(|_, _, _| None);
        mock.expect_execute()
            .withf(|cmd: &str, _, _| {
                cmd.starts_with("docker compose --project-directory ./test run --rm -T --name ")
                    && cmd.ends_with(" app bash -c 'test'")
            })
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let config = compose_target();
        let env = HashMap::new();
        let _result = execute_command_with_executor(
            "test-check".to_string(),
            "test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;
    }

    #[tokio::test]
    async fn captures_duration() {
        let mock = mock_executor_success("output");

        let config = compose_target();
        let env = HashMap::new();
        let result = execute_command_with_executor(
            "test-check".to_string(),
            "test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        // Duration should be captured
        assert!(result.started_at.is_some());
        assert!(result.finished_at.is_some());
    }

    #[tokio::test]
    async fn filters_docker_warnings_in_stderr() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: "WARN[0000] variable is not set. Defaulting to a blank string\nActual error\n"
                .to_string(),
        });

        let config = compose_target();
        let env = HashMap::new();
        let result = execute_command_with_executor(
            "test-check".to_string(),
            "test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        // Docker warnings should be filtered from error output
        assert!(!result.error_output.contains("variable is not set"));
        assert!(result.error_output.contains("Actual error"));
    }

    #[tokio::test]
    async fn caps_stdout_and_stderr_to_max_output_lines() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: "1\n2\n3\n4\n5".to_string(),
            stderr: "e1\ne2\ne3".to_string(),
        });

        let config = compose_target();
        let env = HashMap::new();
        let result = execute_command_with_executor(
            "test-check".to_string(),
            "test",
            Path::new("/app"),
            Some("app"),
            &config,
            &env,
            &mock,
            None,
            2,
            &OutputSink::none(),
        )
        .await;

        assert_eq!(result.output, "… 3 lines truncated\n4\n5");
        assert_eq!(result.error_output, "… 1 lines truncated\ne2\ne3");
    }
}

mod check_result_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn pending_returns_correct_check_id() {
        let result = CheckResult::pending("my-check");
        assert_eq!(result.check_id, "my-check");
    }

    #[test]
    fn pending_has_pending_status() {
        let result = CheckResult::pending("test");
        assert_eq!(result.status, CheckStatus::Pending);
    }

    #[test]
    fn pending_has_empty_output() {
        let result = CheckResult::pending("test");
        assert!(result.output.is_empty());
        assert!(result.error_output.is_empty());
    }

    #[test]
    fn pending_has_zero_duration() {
        let result = CheckResult::pending("test");
        assert_eq!(result.duration_ms, 0);
    }

    #[test]
    fn pending_has_no_timestamps() {
        let result = CheckResult::pending("test");
        assert!(result.started_at.is_none());
        assert!(result.finished_at.is_none());
    }

    #[test]
    fn skipped_returns_correct_check_id() {
        let result = CheckResult::skipped("skip-check");
        assert_eq!(result.check_id, "skip-check");
    }

    #[test]
    fn skipped_has_skipped_status() {
        let result = CheckResult::skipped("test");
        assert_eq!(result.status, CheckStatus::Skipped);
    }

    #[test]
    fn skipped_output_contains_no_changes() {
        let result = CheckResult::skipped("test");
        assert!(
            result.output.contains("No changes detected"),
            "Expected output to contain 'No changes detected', got: {}",
            result.output
        );
    }

    #[test]
    fn skipped_has_zero_duration() {
        let result = CheckResult::skipped("test");
        assert_eq!(result.duration_ms, 0);
    }

    #[test]
    fn on_demand_returns_correct_check_id() {
        let result = CheckResult::on_demand("demand-check");
        assert_eq!(result.check_id, "demand-check");
    }

    #[test]
    fn on_demand_has_on_demand_status() {
        let result = CheckResult::on_demand("test");
        assert_eq!(result.status, CheckStatus::OnDemand);
    }

    #[test]
    fn on_demand_output_contains_press_t() {
        let result = CheckResult::on_demand("test");
        assert!(
            result.output.contains("Press 't'"),
            "Expected output to contain 'Press 't'', got: {}",
            result.output
        );
    }

    #[test]
    fn on_demand_has_zero_duration() {
        let result = CheckResult::on_demand("test");
        assert_eq!(result.duration_ms, 0);
    }

    #[rstest]
    #[case("check-1")]
    #[case("my-clippy-check")]
    #[case("unit-tests")]
    fn factory_methods_preserve_check_id(#[case] check_id: &str) {
        assert_eq!(CheckResult::pending(check_id).check_id, check_id);
        assert_eq!(CheckResult::skipped(check_id).check_id, check_id);
        assert_eq!(CheckResult::on_demand(check_id).check_id, check_id);
    }
}

mod check_runner_tests {
    use super::*;
    use ci_tui::runner::{
        CheckRunner, CommandOutput, MockCommandExecutor, PreCommandOutcome, RunnerEvent,
    };
    use common::configs::ConfigBuilder;
    use common::{collect_events, make_on_demand_check, make_widget_check, run_collecting};
    use std::path::Path;
    use std::sync::Arc;

    #[test]
    fn new_creates_runner_with_real_executor() {
        let config = ConfigBuilder::new().build();
        let _runner = CheckRunner::new(config, Path::new("/tmp"));
        // If we get here without panic, the constructor works
    }

    #[test]
    fn with_executor_accepts_custom_executor() {
        let config = ConfigBuilder::new().build();
        let mock = MockCommandExecutor::new();
        let _runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));
        // If we get here without panic, the constructor works
    }

    #[tokio::test]
    async fn run_checks_sequential_sends_events_in_order() {
        // Create mock that returns success for any command
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: "ok".to_string(),
            stderr: String::new(),
        });

        let config = ConfigBuilder::new().build();
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("check1", "group1", "Check 1", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // Verify event order for sequential execution:
        // GroupStarted -> CheckStarted -> CheckFinished -> GroupFinished -> AllFinished
        assert!(
            events.len() >= 5,
            "Expected at least 5 events, got {}",
            events.len()
        );

        // Check first event is GroupStarted
        assert!(
            matches!(&events[0], RunnerEvent::GroupStarted { group } if group == "group1"),
            "First event should be GroupStarted, got {:?}",
            events[0]
        );

        // Check CheckStarted comes before CheckFinished
        let check_started_idx = events.iter().position(
            |e| matches!(e, RunnerEvent::CheckStarted { check_id } if check_id == "check1"),
        );
        let check_finished_idx = events.iter().position(
            |e| matches!(e, RunnerEvent::CheckFinished { result } if result.check_id == "check1"),
        );
        assert!(
            check_started_idx.is_some() && check_finished_idx.is_some(),
            "Should have CheckStarted and CheckFinished events"
        );
        assert!(
            check_started_idx.unwrap() < check_finished_idx.unwrap(),
            "CheckStarted should come before CheckFinished"
        );

        // Check GroupFinished comes before AllFinished
        let group_finished_idx = events
            .iter()
            .position(|e| matches!(e, RunnerEvent::GroupFinished { group } if group == "group1"));
        let all_finished_idx = events
            .iter()
            .position(|e| matches!(e, RunnerEvent::AllFinished));
        assert!(
            group_finished_idx.is_some() && all_finished_idx.is_some(),
            "Should have GroupFinished and AllFinished events"
        );
        assert!(
            group_finished_idx.unwrap() < all_finished_idx.unwrap(),
            "GroupFinished should come before AllFinished"
        );
    }

    #[tokio::test]
    async fn run_checks_skips_on_demand_checks() {
        // Create mock that should NOT be called for on-demand checks
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        // No execute expectation for on-demand checks

        let config = ConfigBuilder::new().build();
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_on_demand_check(
            "on-demand-check",
            "group1",
            "On Demand",
        )];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // Verify no CheckStarted or CheckFinished events for on-demand check
        let has_check_started = events.iter().any(|e| {
            matches!(e, RunnerEvent::CheckStarted { check_id } if check_id == "on-demand-check")
        });
        let has_check_finished = events.iter().any(|e| {
            matches!(e, RunnerEvent::CheckFinished { result } if result.check_id == "on-demand-check")
        });

        assert!(
            !has_check_started,
            "On-demand check should not have CheckStarted event"
        );
        assert!(
            !has_check_finished,
            "On-demand check should not have CheckFinished event"
        );

        // Should still have GroupStarted, GroupFinished, and AllFinished
        assert!(events
            .iter()
            .any(|e| matches!(e, RunnerEvent::GroupStarted { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunnerEvent::GroupFinished { .. })));
        assert!(events.iter().any(|e| matches!(e, RunnerEvent::AllFinished)));
    }

    #[tokio::test]
    async fn run_checks_handles_pre_commands_success() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: "ok".to_string(),
            stderr: String::new(),
        });

        // Create config with a pre-command
        let config = ConfigBuilder::new()
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "cargo clippy").build(),
            )
            .build();

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // Verify PreCommandStarted and PreCommandFinished events are sent
        let has_pre_started = events.iter().any(|e| {
            matches!(e, RunnerEvent::PreCommandStarted { group, name }
                if group == "lint" && name == "warmup")
        });
        let has_pre_finished = events.iter().any(|e| {
            matches!(e, RunnerEvent::PreCommandFinished { group, name, outcome: PreCommandOutcome::Passed, .. }
                if group == "lint" && name == "warmup")
        });

        assert!(has_pre_started, "Should have PreCommandStarted event");
        assert!(
            has_pre_finished,
            "Should have PreCommandFinished event with success=true"
        );
    }

    #[tokio::test]
    async fn run_checks_truncates_pre_command_output() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: "1\n2\n3\n4\n5".to_string(),
            stderr: String::new(),
        });

        let mut config = ConfigBuilder::new()
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "cargo clippy").build(),
            )
            .build();
        config.max_output_lines = 2;

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;
        let pre_output = events.iter().find_map(|e| match e {
            RunnerEvent::PreCommandFinished { output, .. } => Some(output.clone()),
            _ => None,
        });

        assert_eq!(
            pre_output.as_deref(),
            Some("… 3 lines truncated\n4\n5"),
            "pre-command output should be capped at max_output_lines like check output"
        );
    }

    /// Compose mode: `docker compose`'s warning lines are dropped from a
    /// pre-command's output (local keeps them:
    /// `host_run_pre_command_keeps_docker_warning_lines`)
    #[tokio::test]
    async fn compose_pre_command_drops_docker_warning_lines() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: false,
            stdout: "out\n".to_string(),
            stderr: "WARN[0000] variable is not set. Defaulting to a blank string\nreal\n"
                .to_string(),
        });
        let config = ConfigBuilder::new()
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "true").build(),
            )
            .build();
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        let output = events
            .iter()
            .find_map(|e| match e {
                RunnerEvent::PreCommandFinished { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .expect("PreCommandFinished");
        assert!(!output.contains("variable is not set"), "{output:?}");
        assert!(
            output.starts_with("out\n") && output.ends_with("real"),
            "{output:?}"
        );
    }

    #[tokio::test]
    async fn local_mode_pre_command_runs_on_host_shell() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container().times(0);
        mock.expect_execute()
            .withf(|cmd, _, _| cmd == "bash -c 'echo warmup'")
            .times(1)
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: "ok".to_string(),
                stderr: String::new(),
            });
        mock.expect_execute()
            .withf(|cmd, _, _| cmd != "bash -c 'echo warmup'")
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: "ok".to_string(),
                stderr: String::new(),
            });

        let mut config = ConfigBuilder::new()
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "cargo clippy").build(),
            )
            .build();
        config.runner = ci_tui::config::ExecTarget::Local(Default::default());

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];
        let events = run_collecting(runner.run_checks(checks, tx), rx).await;
        assert!(
            events.iter().any(|e| matches!(e,
            RunnerEvent::PreCommandFinished { name, outcome: PreCommandOutcome::Passed, .. } if name == "warmup"))
        );
    }

    #[tokio::test]
    async fn run_checks_pre_command_failure_stops_execution() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .returning(|_, _, _| Some(common::RUNNING_ID.into()));
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: false, // Pre-command fails
            stdout: String::new(),
            stderr: "pre-command failed".to_string(),
        });

        // Create config with a failing pre-command
        let config = ConfigBuilder::new()
            .with_pre_command("lint", "setup", "failing-command")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "cargo clippy").build(),
            )
            .build();

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // Verify pre-command failure stops execution
        let has_pre_failed = events.iter().any(|e| {
            matches!(
                e,
                RunnerEvent::PreCommandFinished {
                    outcome: PreCommandOutcome::Failed { aborts: true },
                    ..
                }
            )
        });
        assert!(
            has_pre_failed,
            "Should have PreCommandFinished with success=false"
        );

        // No CheckStarted for the check (execution stopped)
        let has_check_started = events
            .iter()
            .any(|e| matches!(e, RunnerEvent::CheckStarted { .. }));
        assert!(
            !has_check_started,
            "Check should not start after pre-command failure"
        );

        // Should still have GroupFinished and AllFinished (cleanup events)
        assert!(events
            .iter()
            .any(|e| matches!(e, RunnerEvent::GroupFinished { .. })));
        assert!(events.iter().any(|e| matches!(e, RunnerEvent::AllFinished)));
    }

    /// Guard: a host pre-command with no env at all (no `docker.env`, no
    /// own `env`) runs as written
    #[tokio::test]
    async fn run_checks_host_pre_command_runs_raw_command() {
        let mut mock = MockCommandExecutor::new();
        // Host pre-commands skip the Docker path entirely.
        mock.expect_running_container().times(0);
        // Executor must receive the raw command, NOT a docker exec/run wrapped version.
        // Make it fail so the check never runs and we only need one execute expectation.
        mock.expect_execute()
            .withf(|cmd, _, _| cmd == "echo hello")
            .times(1)
            .returning(|_, _, _| CommandOutput {
                success: false,
                stdout: "hello".to_string(),
                stderr: String::new(),
            });

        let config = ConfigBuilder::new()
            .with_host_pre_command("lint", "host-warmup", "echo hello")
            .with_check(
                "lint",
                "clippy",
                common::configs::CheckBuilder::new("Clippy", "cargo clippy").build(),
            )
            .build();

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // Pre-command should have been started and finished with success=false
        let has_pre_started = events.iter().any(|e| {
            matches!(e, RunnerEvent::PreCommandStarted { group, name }
                if group == "lint" && name == "host-warmup")
        });
        let has_pre_failed = events.iter().any(|e| {
            matches!(e, RunnerEvent::PreCommandFinished { group, name, outcome: PreCommandOutcome::Failed { .. }, .. }
                if group == "lint" && name == "host-warmup")
        });
        assert!(has_pre_started, "Should have PreCommandStarted event");
        assert!(
            has_pre_failed,
            "Should have PreCommandFinished with success=false"
        );

        // Check must NOT have started (pre-command failure stops execution)
        let has_check_started = events
            .iter()
            .any(|e| matches!(e, RunnerEvent::CheckStarted { .. }));
        assert!(
            !has_check_started,
            "Check should not start after host pre-command failure"
        );
    }

    /// Commands the executor got, in order, when `config` runs check
    /// `clippy` of group `lint` (its pre-commands first)
    async fn executed_commands(config: ci_tui::config::CiConfig) -> Vec<String> {
        let executor = Arc::new(common::ConcurrencyExecutor::default());
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), executor.clone());
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_widget_check("clippy", "lint", "Clippy", false)];
        run_collecting(runner.run_checks(checks, tx), rx).await;
        executor.executed()
    }

    /// `builder` plus group `lint`: pre-command `a && b` with `host: true`
    /// and `own` as its `env`, then check `clippy`
    fn host_pre_command(builder: ConfigBuilder, own: &[(&str, &str)]) -> ci_tui::config::CiConfig {
        let mut builder = builder.with_host_pre_command("lint", "host-warmup", "a && b");
        for (key, value) in own {
            builder = builder.with_pre_command_env("lint", key, value);
        }
        let check = common::configs::CheckBuilder::new("Clippy", "cargo clippy").build();
        builder.with_check("lint", "clippy", check).build()
    }

    /// A docker-mode host pre-command gets `docker.env` with its own
    /// `env` on top (own wins per key, other global keys kept), the whole
    /// command wrapped in `exec env -- .. sh -c` so `a && b` both see it;
    /// compose and plain-image mode alike
    #[rstest]
    #[case::own_env(ConfigBuilder::new(), &[("P", "own")], &["'P=own'"])]
    #[case::global_env(ConfigBuilder::new().with_docker_env("G", "global"), &[], &["'G=global'"])]
    #[case::own_wins(
        ConfigBuilder::new().with_docker_env("K", "global").with_docker_env("G", "global"),
        &[("K", "own")],
        &["'G=global'", "'K=own'"]
    )]
    #[case::image_own_env(ConfigBuilder::new().with_image("img"), &[("P", "own")], &["'P=own'"])]
    #[case::image_global_env(
        ConfigBuilder::new().with_image("img").with_docker_env("G", "global"),
        &[],
        &["'G=global'"]
    )]
    #[tokio::test]
    async fn docker_host_pre_command_gets_env(
        #[case] builder: ConfigBuilder,
        #[case] own: &[(&str, &str)],
        #[case] assignments: &[&str],
    ) {
        let executed = executed_commands(host_pre_command(builder, own)).await;
        let rest = executed[0].strip_prefix("exec env -- ");
        let rest = rest.unwrap_or_else(|| panic!("not an env command: {}", executed[0]));
        let wrapped = rest.strip_suffix(r#" "$(command -v sh)" -c 'a && b'"#);
        let env = wrapped.unwrap_or_else(|| panic!("command not wrapped: {}", executed[0]));
        // Map order is not fixed; values here hold no spaces
        let mut env: Vec<&str> = env.split(' ').collect();
        env.sort_unstable();
        assert_eq!(env, assignments);
    }

    /// Under `runner: local`, `host: true` changes nothing: the
    /// pre-command runs like one without it (`local.shell -c`, `local.env`
    /// with its own `env` on top)
    #[rstest]
    #[case::own_env(&[], &[("P", "own")], "'P=own'")]
    #[case::global_env(&[("G", "global")], &[], "'G=global'")]
    #[case::own_wins(&[("K", "global")], &[("K", "own")], "'K=own'")]
    #[tokio::test]
    async fn local_host_pre_command_runs_like_any_pre_command(
        #[case] global: &[(&str, &str)],
        #[case] own: &[(&str, &str)],
        #[case] assignment: &str,
    ) {
        let mut config = host_pre_command(ConfigBuilder::new(), own);
        let env = global.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        config.runner = ci_tui::config::ExecTarget::Local(ci_tui::config::LocalConfig {
            env: env.collect(),
            ..Default::default()
        });
        let host = executed_commands(config.clone()).await;
        config.checks["lint"].pre_commands[0].host = false;
        let plain = executed_commands(config).await;

        assert_eq!(host[0], format!("env -- {assignment} bash -c 'a && b'"));
        assert_eq!(host[0], plain[0], "host: true must not change the command");
    }

    #[tokio::test]
    async fn all_on_demand_group_skips_pre_commands() {
        let mut mock = MockCommandExecutor::new();
        // has_runnable=false → pre_commands never run → executor never called for execute/is_running
        mock.expect_running_container().times(0);
        mock.expect_execute().times(0);

        let config = ConfigBuilder::new()
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "expensive",
                common::configs::CheckBuilder::new("Expensive", "slow-test")
                    .on_demand()
                    .build(),
            )
            .build();

        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![make_on_demand_check("expensive", "lint", "Expensive")];

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        // No PreCommand events — has_runnable=false
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, RunnerEvent::PreCommandStarted { .. })),
            "pre-commands must be skipped when group has no runnable checks"
        );
        // Group lifecycle still fires
        assert!(events
            .iter()
            .any(|e| matches!(e, RunnerEvent::GroupStarted { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, RunnerEvent::GroupFinished { .. })));
        assert!(events.iter().any(|e| matches!(e, RunnerEvent::AllFinished)));
    }

    #[tokio::test]
    async fn on_demand_check_matching_changed_file_runs_no_pre_commands() {
        // #267: `on_demand: true` wins over its matching file_pattern, so
        // the group has nothing to run: no setup, no check
        let mock = mock_executor_success("");
        let config = ConfigBuilder::new()
            .with_file_pattern("txt", r"\.txt$", None)
            .with_pre_command("lint", "warmup", "echo warmup")
            .with_check(
                "lint",
                "expensive",
                common::configs::CheckBuilder::new("Expensive", "slow-test {files}")
                    .with_file_pattern_trigger("txt")
                    .on_demand()
                    .build(),
            )
            .build();
        let checks = common::select_for_a_txt(&config, Path::new("/tmp"));
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));
        let (tx, rx) = tokio::sync::mpsc::channel(100);

        let events = run_collecting(runner.run_checks(checks, tx), rx).await;
        let ran = |e: &&RunnerEvent| {
            matches!(
                e,
                RunnerEvent::PreCommandStarted { .. } | RunnerEvent::CheckStarted { .. }
            )
        };
        assert_eq!(events.iter().filter(ran).count(), 0, "{events:?}");
    }

    /// Peak concurrency of 5 checks in group `g` under `config`
    async fn peak_concurrency(config: ci_tui::config::CiConfig) -> usize {
        let executor = Arc::new(common::ConcurrencyExecutor::default());
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), executor.clone());
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = (0..5)
            .map(|i| make_widget_check(&format!("c{i}"), "g", "C", false))
            .collect();
        runner.run_checks(checks, tx).await.unwrap();
        let finished = collect_events(rx)
            .await
            .into_iter()
            .filter(|e| matches!(e, RunnerEvent::CheckFinished { .. }))
            .count();
        assert_eq!(finished, 5, "every check still runs");
        executor.peak()
    }

    #[rstest]
    #[case::global_cap(ConfigBuilder::new().with_parallel_group("g").with_max_parallel(2), 2)]
    #[case::group_cap_below_global(
        ConfigBuilder::new().with_max_parallel(3).with_group_max_parallel("g", 1),
        1
    )]
    #[case::global_below_group_cap(
        ConfigBuilder::new().with_max_parallel(2).with_group_max_parallel("g", 4),
        2
    )]
    #[case::uncapped_when_limit_exceeds_checks(
        ConfigBuilder::new().with_parallel_group("g").with_max_parallel(8),
        5
    )]
    #[case::huge_limit_does_not_panic(
        ConfigBuilder::new().with_parallel_group("g").with_max_parallel(usize::MAX),
        5
    )]
    #[case::sequential_group_ignores_cap(
        ConfigBuilder::new()
            .with_max_parallel(4)
            .with_check("g", "c0", common::configs::CheckBuilder::new("C", "c").build()),
        1
    )]
    #[tokio::test]
    async fn parallel_group_respects_max_parallel(
        #[case] config: ConfigBuilder,
        #[case] expected: usize,
    ) {
        assert_eq!(peak_concurrency(config.build()).await, expected);
    }

    #[tokio::test]
    async fn queued_check_can_be_cancelled_before_it_runs() {
        use ci_tui::runner::CancelRegistry;
        use std::collections::HashSet;

        let config = ConfigBuilder::new().with_group_max_parallel("g", 1).build();
        let executor = Arc::new(common::ConcurrencyExecutor::default());
        let cancels = CancelRegistry::default();
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), executor.clone())
            .with_cancels(cancels.clone());
        let checks = (0..3)
            .map(|i| make_widget_check(&format!("c{i}"), "g", "C", false))
            .collect();
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let run = tokio::spawn(async move { runner.run_checks(checks, tx).await });

        // Once one check holds the only slot, cancel another still waiting
        let (mut queued, mut started) = (HashSet::new(), HashSet::new());
        let mut cancelled = None;
        let mut results = HashMap::new();
        while let Some(event) = rx.recv().await {
            match event {
                RunnerEvent::CheckQueued { check_id } => {
                    queued.insert(check_id);
                }
                RunnerEvent::CheckStarted { check_id } => {
                    started.insert(check_id);
                }
                RunnerEvent::CheckFinished { result } => {
                    results.insert(result.check_id.clone(), result);
                }
                _ => {}
            }
            if cancelled.is_none() && !started.is_empty() {
                if let Some(id) = queued.difference(&started).next().cloned() {
                    assert!(cancels.cancel(&id), "queued check must be cancellable");
                    cancelled = Some(id);
                }
            }
        }
        run.await.unwrap().unwrap();

        let cancelled = cancelled.expect("a check was queued behind the running one");
        assert_eq!(results.len(), 3);
        for (id, result) in &results {
            let expected = if *id == cancelled {
                CheckStatus::Cancelled
            } else {
                CheckStatus::Passed
            };
            assert_eq!(result.status, expected, "{id}");
        }
        assert!(!started.contains(&cancelled), "never started");
        let marker = format!("{cancelled} --check");
        let executed = executor.executed();
        assert_eq!(executed.len(), 2, "{executed:?}");
        assert!(
            executed.iter().all(|cmd| !cmd.contains(&marker)),
            "cancelled check ran: {executed:?}"
        );
    }

    /// Commands a `run_checks` of checks `a`, `b` (group `g`, parallel,
    /// pre-command `init` in service `db`) executes; `db` is stopped, `app`
    /// runs as `app-id`
    async fn compose_run_commands() -> Vec<String> {
        let mut config = ConfigBuilder::new()
            .with_parallel_group("g")
            .with_pre_command("g", "init", "migrate")
            .build();
        config.checks["g"].pre_commands[0].service = Some("db".into());
        let mut mock = MockCommandExecutor::new();
        // Once per service for the whole run, not per check
        mock.expect_running_container()
            .withf(|_, service, _| service == "app")
            .times(1)
            .returning(|_, _, _| Some("app-id".into()));
        mock.expect_running_container()
            .withf(|_, service, _| service == "db")
            .times(1)
            .returning(|_, _, _| None);
        let executed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&executed);
        mock.expect_execute().returning(move |cmd, _, _| {
            log.lock().unwrap().push(cmd.to_string());
            CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        });
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(mock));
        let checks = vec![
            make_widget_check("a", "g", "A", false),
            make_widget_check("b", "g", "B", false),
        ];
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        runner.run_checks(checks, tx).await.unwrap();
        drop(collect_events(rx).await);
        let mut executed = executed.lock().unwrap().clone();
        executed.sort();
        executed
    }

    #[tokio::test]
    async fn run_checks_resolves_each_service_once_and_places_pre_commands() {
        let executed = compose_run_commands().await;

        assert_eq!(executed.len(), 3, "{executed:?}");
        // Sorted: `docker compose ...` first
        let pre = &executed[0];
        let name = pre
            .split_whitespace()
            .skip_while(|w| *w != "--name")
            .nth(1)
            .unwrap_or_default();
        assert_eq!(
            *pre,
            format!(
                "docker compose --project-directory ./test run --rm -T --name {name} db \
                 bash -c 'migrate'"
            )
        );
        assert_eq!(
            executed[1..],
            [
                "docker exec app-id bash -c 'a --check src/main.rs src/lib.rs'",
                "docker exec app-id bash -c 'b --check src/main.rs src/lib.rs'",
            ]
        );
    }

    #[tokio::test]
    async fn only_parallel_group_checks_are_queued_before_start() {
        let config = ConfigBuilder::new()
            .with_parallel_group("p")
            .with_check(
                "s",
                "s0",
                common::configs::CheckBuilder::new("S", "s").build(),
            )
            .build();
        let runner = CheckRunner::with_executor(
            config,
            Path::new("/tmp"),
            Arc::new(common::ConcurrencyExecutor::default()),
        );
        let checks = vec![
            make_widget_check("p0", "p", "P", false),
            make_widget_check("s0", "s", "S", false),
        ];
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let events = run_collecting(runner.run_checks(checks, tx), rx).await;

        let pos = |pred: &dyn Fn(&RunnerEvent) -> bool| events.iter().position(pred);
        let queued =
            pos(&|e| matches!(e, RunnerEvent::CheckQueued { check_id } if check_id == "p0"));
        let started =
            pos(&|e| matches!(e, RunnerEvent::CheckStarted { check_id } if check_id == "p0"));
        assert!(queued.unwrap() < started.unwrap(), "{events:?}");
        assert!(
            pos(&|e| matches!(e, RunnerEvent::CheckQueued { check_id } if check_id == "s0"))
                .is_none(),
            "sequential checks are never queued"
        );
    }
}

mod run_single_check_with_executor_tests {
    use super::*;
    use ci_tui::runner::{run_single_check_with_executor, ExecTarget};
    use mockall::predicate::*;
    use std::path::Path;

    #[tokio::test]
    async fn uses_default_service_when_check_has_none() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("app"), eq(Path::new("/app")))
            .returning(|_, _, _| Some("default-container".into()));
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd == "docker exec default-container bash -c 'echo hi'")
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: "hi".into(),
                stderr: String::new(),
            });

        let check = super::common::make_exec_check("c1", "echo hi", None);
        let cfg = common::configs::ConfigBuilder::new().build().runner;
        let result = run_single_check_with_executor(
            &check,
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;

        assert_eq!(result.status, CheckStatus::Passed);
        assert_eq!(result.check_id, "c1");
        assert_eq!(result.output, "hi");
    }

    #[tokio::test]
    async fn per_check_service_overrides_default() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .with(eq("./test"), eq("worker"), eq(Path::new("/app")))
            .returning(|_, _, _| Some("worker-container".into()));
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd.starts_with("docker exec worker-container "))
            .times(1)
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let check = super::common::make_exec_check("c1", "ls", Some("worker"));
        let cfg = common::configs::ConfigBuilder::new().build().runner;
        let _ = run_single_check_with_executor(
            &check,
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;
    }

    #[tokio::test]
    async fn merges_global_and_check_env_with_check_taking_precedence() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_execute()
            .withf(|cmd: &str, _, _| {
                // global FOO=global overridden to FOO=check
                cmd.contains("-e 'FOO=check'") && cmd.contains("-e 'BAR=global'")
            })
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let mut check = super::common::make_exec_check("c1", "env", None);
        check.definition.env.insert("FOO".into(), "check".into());

        let mut docker = super::common::test_docker_config("img:latest");
        docker.env.insert("FOO".into(), "global".into());
        docker.env.insert("BAR".into(), "global".into());
        let cfg = ExecTarget::Docker(docker);

        let _ = run_single_check_with_executor(
            &check,
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;
    }

    #[tokio::test]
    async fn reports_failure_when_command_fails() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: "oops".into(),
        });

        let check = super::common::make_exec_check("c1", "false", None);
        let cfg = super::common::test_docker_target("img:latest");
        let result = run_single_check_with_executor(
            &check,
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;
        assert_eq!(result.status, CheckStatus::Failed);
        assert!(result.error_output.contains("oops"));
    }
}

mod run_check_with_command_with_executor_tests {
    use super::*;
    use ci_tui::runner::run_check_with_command_with_executor;
    use std::path::Path;

    // The supplied `command` arg — NOT check.resolved_command — is what gets executed
    #[tokio::test]
    async fn uses_supplied_command_not_resolved_command() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_execute()
            .withf(|cmd: &str, _, _| cmd.contains("phpunit-all") && !cmd.contains("phpunit a.rs"))
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let c = super::common::make_exec_check("phpunit", "phpunit a.rs", None);
        let cfg = super::common::test_docker_target("img:latest");
        let _ = run_check_with_command_with_executor(
            &c,
            "phpunit-all",
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;
    }

    // Check with a non-default `service` execs into that service's container
    // (resolved via compose, whatever its name: `container_name:`, Compose v1)
    #[tokio::test]
    async fn check_service_execs_into_service_container() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .withf(|_, service, _| service == "worker")
            .returning(|_, _, _| Some("legacy_worker".into()));
        mock.expect_execute()
            .times(1)
            .withf(|cmd: &str, _, _| cmd == "docker exec legacy_worker bash -c 'ls'")
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let c = super::common::make_exec_check("a", "ls", Some("worker"));
        let cfg = common::configs::ConfigBuilder::new().build().runner;
        let _ = run_check_with_command_with_executor(
            &c,
            "ls",
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;
    }

    // Stopped non-default service: `docker compose run` of THAT service (its
    // image), never the default service's
    #[tokio::test]
    async fn stopped_check_service_runs_via_compose_run_of_that_service() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_running_container()
            .withf(|_, service, _| service == "worker")
            .returning(|_, _, _| None);
        mock.expect_execute()
            .times(1)
            .withf(|cmd: &str, _, _| {
                let name = cmd.split_whitespace().skip_while(|w| *w != "--name").nth(1);
                let expected = format!(
                    "docker compose --project-directory ./test run --rm -T --name {} \
                     -e 'FOO=bar' worker bash -c 'ls'",
                    name.unwrap_or_default()
                );
                name.is_some_and(|n| n.starts_with("ci-tui-")) && cmd == expected
            })
            .returning(|_, _, _| CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });

        let mut c = super::common::make_exec_check("a", "ls", Some("worker"));
        c.definition.env.insert("FOO".into(), "bar".into());
        let cfg = common::configs::ConfigBuilder::new().build().runner;
        let result = run_check_with_command_with_executor(
            &c,
            "ls",
            Path::new("/app"),
            &cfg,
            &mock,
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;
        assert_eq!(result.status, CheckStatus::Passed);
    }
}

mod timeout_tests {
    use super::*;
    use ci_tui::runner::{
        run_single_check_with_executor, CheckRunner, PreCommandOutcome, RealCommandExecutor,
        RunnerEvent,
    };
    use common::configs::{CheckBuilder, ConfigBuilder};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn real_executor_kills_hung_check_and_reports_timed_out() {
        let mut check = common::make_exec_check("hang", "sleep 999", None);
        check.definition.timeout = Some(Duration::from_millis(100));

        let start = Instant::now();
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;

        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
        assert_eq!(result.status, CheckStatus::TimedOut);
        assert!(result.status.is_failure());
        assert!(
            result.error_output.contains("timed out after"),
            "got: {}",
            result.error_output
        );
    }

    /// #379: a timed-out check keeps what it printed before expiry, the
    /// reason as the last stderr line
    #[tokio::test]
    async fn timed_out_check_keeps_output_streamed_before_expiry() {
        let command = "echo out; echo err >&2; sleep 30";
        let mut check = common::make_exec_check("hang", command, None);
        check.definition.timeout = Some(Duration::from_secs(1));
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;

        assert_eq!(result.status, CheckStatus::TimedOut);
        assert_eq!(result.output, "out\n");
        assert_eq!(result.error_output, "err\ntimed out after 1s");
    }

    /// #379: the timeout reason is added after the output cap, so even a cap
    /// of 0 lines keeps it
    #[tokio::test]
    async fn timeout_reason_survives_a_zero_line_cap() {
        let mut check = common::make_exec_check("hang", "sleep 30", None);
        check.definition.timeout = Some(Duration::from_millis(100));
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            0,
        )
        .await;

        assert_eq!(result.status, CheckStatus::TimedOut);
        assert_eq!(result.error_output, "timed out after 0s");
    }

    #[tokio::test]
    async fn check_within_timeout_passes() {
        let mut check = common::make_exec_check("quick", "true", None);
        check.definition.timeout = Some(Duration::from_secs(30));
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;
        assert_eq!(result.status, CheckStatus::Passed);
    }

    #[tokio::test]
    async fn pre_command_timeout_fails_group_with_timeout_message() {
        let mut config = ConfigBuilder::new()
            .with_host_pre_command("lint", "hang", "sleep 999")
            .with_check("lint", "ok", CheckBuilder::new("Ok", "true").build())
            .build();
        config.checks["lint"].pre_commands[0].timeout = Some(Duration::from_millis(100));
        config.runner = local_sh();

        let runner =
            CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(RealCommandExecutor));
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![common::make_widget_check("ok", "lint", "Ok", false)];
        let start = Instant::now();
        runner.run_checks(checks, tx).await.unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );

        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert!(events.iter().any(|e| matches!(e,
            RunnerEvent::PreCommandFinished { outcome: PreCommandOutcome::Failed { .. }, output, .. } if output.contains("timed out after"))));
        assert!(!events
            .iter()
            .any(|e| matches!(e, RunnerEvent::CheckStarted { .. })));
    }

    /// Outcome and output of local-mode pre-command `command` (`timeout`,
    /// `max_output_lines` = `max_lines`) as its `PreCommandFinished` reports
    pub(super) async fn pre_command_finished(
        command: &str,
        timeout: Option<Duration>,
        max_lines: usize,
    ) -> (PreCommandOutcome, String) {
        pre_command_finished_in(command, timeout, max_lines, |config| {
            config.runner = local_sh()
        })
        .await
    }

    /// [`pre_command_finished`] in the default (compose) config `setup`
    /// adjusts; the pre-command runs real, so `setup` must put it on the host
    async fn pre_command_finished_in(
        command: &str,
        timeout: Option<Duration>,
        max_lines: usize,
        setup: impl FnOnce(&mut ci_tui::config::CiConfig),
    ) -> (PreCommandOutcome, String) {
        let mut config = ConfigBuilder::new()
            .with_pre_command("lint", "setup", command)
            .with_check("lint", "ok", CheckBuilder::new("Ok", "true").build())
            .build();
        config.checks["lint"].pre_commands[0].timeout = timeout;
        config.max_output_lines = max_lines;
        setup(&mut config);
        let runner =
            CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(RealCommandExecutor));
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let checks = vec![common::make_widget_check("ok", "lint", "Ok", false)];

        let events = common::run_collecting(runner.run_checks(checks, tx), rx).await;

        events
            .into_iter()
            .find_map(|e| match e {
                RunnerEvent::PreCommandFinished {
                    outcome, output, ..
                } => Some((outcome, output)),
                _ => None,
            })
            .expect("PreCommandFinished")
    }

    /// Timeout well past the 100 ms flush tick, below a second
    const SHORT: Duration = Duration::from_millis(500);

    /// #279: a timed-out pre-command keeps what it printed before expiry,
    /// stdout then stderr, the reason as the last line
    #[tokio::test]
    async fn timed_out_pre_command_keeps_output_streamed_before_expiry() {
        let command = "echo pre-out; echo pre-err >&2; sleep 30";

        let (outcome, output) = pre_command_finished(command, Some(SHORT), 100).await;

        assert_eq!(outcome, PreCommandOutcome::Failed { aborts: true });
        assert_eq!(output, "pre-out\npre-err\ntimed out after 0s");
    }

    /// #279: an unterminated last line (never flushed by a tick) is kept too
    #[tokio::test]
    async fn timed_out_pre_command_keeps_unterminated_last_line() {
        let command = "printf waiting-for-db; sleep 30";

        let (_, output) = pre_command_finished(command, Some(SHORT), 100).await;

        assert_eq!(output, "waiting-for-db\ntimed out after 0s");
    }

    /// #279: same for a check, its unterminated stdout line kept, the reason
    /// on stderr
    #[tokio::test]
    async fn timed_out_check_keeps_unterminated_last_line() {
        let mut check = common::make_exec_check("hang", "printf progress...; sleep 30", None);
        check.definition.timeout = Some(SHORT);
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;

        assert_eq!(result.status, CheckStatus::TimedOut);
        assert_eq!(result.output, "progress...");
        assert_eq!(result.error_output, "timed out after 0s");
    }

    /// #279 + #127: `max_output_lines` reaches a timed-out pre-command's
    /// capture and join (the cases: `join_streams` unit tests)
    #[tokio::test]
    async fn timed_out_pre_command_output_is_capped() {
        let command = "seq 1 5; seq 6 10 >&2; sleep 30";

        let (_, output) = pre_command_finished(command, Some(SHORT), 2).await;

        assert_eq!(output, "… 8 lines truncated\n9\n10\ntimed out after 0s");
    }

    /// #279 review: a trailing blank line is a kept line, counted by the
    /// cap and kept before the reason
    #[tokio::test]
    async fn timed_out_pre_command_keeps_trailing_blank_line() {
        let command = "echo first; echo >&2; sleep 30";

        let (_, output) = pre_command_finished(command, Some(SHORT), 1).await;

        assert_eq!(output, "… 1 lines truncated\n\ntimed out after 0s");
    }

    /// #279 review: a command's own line that reads like the runner's
    /// truncation marker is output, kept in its stream and place
    #[rstest::rstest]
    #[case::exited("exit 1", None, "")]
    #[case::timed_out("sleep 30", Some(SHORT), "\ntimed out after 0s")]
    #[tokio::test]
    async fn pre_command_keeps_literal_marker_line(
        #[case] end: &str,
        #[case] timeout: Option<Duration>,
        #[case] rest: &str,
    ) {
        let command = format!("echo stdout; printf '… 4 lines truncated\\nreal\\n' >&2; {end}");

        let (_, output) = pre_command_finished(&command, timeout, 100).await;

        assert_eq!(output, format!("stdout\n… 4 lines truncated\nreal{rest}"));
    }

    /// Empty state: nothing printed, the reason alone (also under a 0 cap)
    #[rstest::rstest]
    #[case::default_cap(100)]
    #[case::zero_cap(0)]
    #[tokio::test]
    async fn silent_timed_out_pre_command_reports_only_the_reason(#[case] max_lines: usize) {
        let (_, output) =
            pre_command_finished("sleep 30", Some(Duration::from_millis(100)), max_lines).await;

        assert_eq!(output, "timed out after 0s");
    }

    /// #279: an exited pre-command's output is its stdout lines, then its
    /// stderr lines, no blank line between them (timeout or not)
    #[rstest::rstest]
    #[case::no_timeout(None)]
    #[case::within_timeout(Some(Duration::from_secs(30)))]
    #[tokio::test]
    async fn exited_pre_command_joins_streams_without_blank_line(
        #[case] timeout: Option<Duration>,
    ) {
        let command = "echo out; echo err >&2; exit 1";

        let (outcome, output) = pre_command_finished(command, timeout, 100).await;

        assert_eq!(outcome, PreCommandOutcome::Failed { aborts: true });
        assert_eq!(output, "out\nerr");
    }

    /// #279: only a command `docker compose` runs gets Docker warning
    /// lines from it; a host-run pre-command's line like one (`runner:
    /// local`, or `host: true` in a compose project) is its own output, kept
    /// whether it exits or times out (compose:
    /// `compose_pre_command_drops_docker_warning_lines`)
    #[rstest::rstest]
    #[case::exited("exit 1", None, "real")]
    #[case::timed_out("sleep 30", Some(SHORT), "real\ntimed out after 0s")]
    #[tokio::test]
    async fn host_run_pre_command_keeps_docker_warning_lines(
        #[case] end: &str,
        #[case] timeout: Option<Duration>,
        #[case] rest: &str,
        #[values(false, true)] compose_host: bool,
    ) {
        let warning = "WARN: FOO variable is not set. Defaulting to a blank string.";
        let command = format!("echo '{warning}' >&2; echo real >&2; {end}");

        let (_, output) = pre_command_finished_in(&command, timeout, 100, |config| {
            if compose_host {
                config.checks["lint"].pre_commands[0].host = true;
            } else {
                config.runner = local_sh();
            }
        })
        .await;

        assert_eq!(output, format!("{warning}\n{rest}"));
    }
}

/// #276: a command whose shell exits while something it backgrounded still
/// holds the output pipes finishes with the shell (after a short grace), the
/// background process left running
mod background_pipes_tests {
    use super::*;
    use ci_tui::runner::{run_single_check_with_executor, PreCommandOutcome, RealCommandExecutor};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// Well under the backgrounded `sleep 20`, well over the grace
    const PROMPT: Duration = Duration::from_secs(5);

    /// Within it the shell exits, well before the background `sleep 20`
    const TIMEOUT: Duration = Duration::from_secs(3);

    /// Result of local check `command` under `timeout`, and how long it took
    async fn run_check(command: &str, timeout: Option<Duration>) -> (CheckResult, Duration) {
        let mut check = common::make_exec_check("bg", command, None);
        check.definition.timeout = timeout;
        let start = Instant::now();
        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;
        (result, start.elapsed())
    }

    /// Status from the shell, within its timeout or without one
    #[rstest]
    #[case::passes("sleep 20 & echo started", CheckStatus::Passed)]
    #[case::fails("sleep 20 & echo started; exit 3", CheckStatus::Failed)]
    #[tokio::test]
    async fn check_finishes_with_its_shell(
        #[case] command: &str,
        #[case] status: CheckStatus,
        #[values(None, Some(TIMEOUT))] timeout: Option<Duration>,
    ) {
        let (result, took) = run_check(command, timeout).await;

        assert_eq!(result.status, status);
        assert_eq!(result.output, "started\n");
        assert!(took < PROMPT, "took {took:?}");
    }

    /// After the grace the pipes stay open (drained by a detached task): a
    /// background child writing later is not killed by SIGPIPE
    #[tokio::test]
    async fn background_child_writing_after_grace_keeps_running() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let command = format!(
            "(sleep 0.6; echo late; echo late >&2; touch '{}') & echo started",
            marker.display()
        );

        let (result, _) = run_check(&command, None).await;

        assert!(!marker.exists(), "check waited for its background child");
        assert_eq!(result.status, CheckStatus::Passed);
        assert_eq!(result.output, "started\n");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(marker.exists(), "background child was killed");
    }

    /// Passed, so the group's checks run
    #[rstest]
    #[tokio::test]
    async fn pre_command_passes_when_its_shell_exits(
        #[values(None, Some(TIMEOUT))] timeout: Option<Duration>,
    ) {
        let start = Instant::now();

        let finished =
            super::timeout_tests::pre_command_finished("sleep 20 & echo started", timeout, 100)
                .await;

        let took = start.elapsed();
        assert_eq!(finished, (PreCommandOutcome::Passed, "started".to_string()));
        assert!(took < PROMPT, "took {took:?}");
    }
}

mod cancel_tests {
    use super::*;
    use async_trait::async_trait;
    use ci_tui::runner::{
        run_single_check_with_executor, CancelRegistry, CheckRunner, CommandExecutor, OutputSink,
        RealCommandExecutor, RunnerEvent,
    };
    use ci_tui::CheckToRun;
    use common::configs::{CheckBuilder, ConfigBuilder};
    use common::is_dead;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Executor whose commands never finish; records commands and container kills
    #[derive(Default)]
    struct HangingExecutor {
        executed: Mutex<Vec<String>>,
        killed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl CommandExecutor for HangingExecutor {
        async fn execute(
            &self,
            command: &str,
            _working_dir: &Path,
            _sink: &OutputSink,
        ) -> CommandOutput {
            self.executed.lock().unwrap().push(command.to_string());
            std::future::pending().await
        }

        fn running_container(&self, _: &str, _: &str, _: &Path) -> Option<String> {
            None
        }

        fn kill_container(&self, name: &str) {
            self.killed.lock().unwrap().push(name.to_string());
        }
    }

    /// `--name` value of a `docker run` command
    fn container_name(cmd: &str) -> String {
        cmd.split_whitespace()
            .skip_while(|w| *w != "--name")
            .nth(1)
            .unwrap_or_else(|| panic!("no --name in: {cmd}"))
            .to_string()
    }

    fn check_in(group: &str, id: &str, command: &str) -> CheckToRun {
        let mut check = common::make_exec_check(id, command, None);
        check.group = group.to_string();
        check
    }

    /// Command that backgrounds a `sleep` (a grandchild of the spawned `sh`)
    /// and writes its pid to `pidfile`
    fn orphan_command(pidfile: &Path) -> String {
        format!("sleep 1000 & echo $! > {}; wait", pidfile.display())
    }

    async fn wait_for_pid(pidfile: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "pidfile never written");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Polls without blocking the test's runtime (it delivers the kill), so
    /// not via the blocking `common::wait_until`
    async fn assert_dies(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !is_dead(pid) {
            assert!(Instant::now() < deadline, "child pid {pid} survived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run `checks`, cancelling `cancel_id` once it has started (and, with
    /// `pidfile`, once its child is up). Returns finished results by id.
    async fn run_and_cancel(
        runner: CheckRunner,
        cancels: CancelRegistry,
        checks: Vec<CheckToRun>,
        cancel_id: &'static str,
        pidfile: Option<PathBuf>,
    ) -> HashMap<String, CheckResult> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let run = tokio::spawn(async move { runner.run_checks(checks, tx).await });
        let mut results = HashMap::new();
        while let Some(event) = rx.recv().await {
            match event {
                RunnerEvent::CheckStarted { check_id } if check_id == cancel_id => {
                    let cancels = cancels.clone();
                    let pidfile = pidfile.clone();
                    tokio::spawn(async move {
                        if let Some(pidfile) = pidfile {
                            wait_for_pid(&pidfile).await;
                        }
                        cancels.cancel(cancel_id);
                    });
                }
                RunnerEvent::CheckFinished { result } => {
                    results.insert(result.check_id.clone(), result);
                }
                _ => {}
            }
        }
        run.await.unwrap().unwrap();
        results
    }

    fn local_runner(config: ci_tui::CiConfig, cancels: &CancelRegistry) -> CheckRunner {
        let mut config = config;
        config.runner = local_sh();
        CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(RealCommandExecutor))
            .with_cancels(cancels.clone())
    }

    #[tokio::test]
    async fn cancel_affects_only_selected_check_in_parallel_group() {
        let config = ConfigBuilder::new()
            .with_parallel_group("g")
            .with_check("g", "slow", CheckBuilder::new("Slow", "sleep 30").build())
            .with_check(
                "g",
                "other",
                CheckBuilder::new("Other", "sleep 0.5").build(),
            )
            .build();
        let cancels = CancelRegistry::default();
        let checks = vec![
            check_in("g", "slow", "sleep 30"),
            check_in("g", "other", "sleep 0.5"),
        ];

        let start = Instant::now();
        let results = run_and_cancel(
            local_runner(config, &cancels),
            cancels,
            checks,
            "slow",
            None,
        )
        .await;

        assert!(
            start.elapsed() < Duration::from_secs(10),
            "took {:?}",
            start.elapsed()
        );
        assert_eq!(results["slow"].status, CheckStatus::Cancelled);
        assert_eq!(results["other"].status, CheckStatus::Passed);
    }

    #[tokio::test]
    async fn cancel_lets_pending_checks_in_sequential_group_run() {
        let config = ConfigBuilder::new()
            .with_check("g", "slow", CheckBuilder::new("Slow", "sleep 30").build())
            .with_check("g", "next", CheckBuilder::new("Next", "true").build())
            .build();
        let cancels = CancelRegistry::default();
        let checks = vec![
            check_in("g", "slow", "sleep 30"),
            check_in("g", "next", "true"),
        ];

        let results = run_and_cancel(
            local_runner(config, &cancels),
            cancels,
            checks,
            "slow",
            None,
        )
        .await;

        assert_eq!(results["slow"].status, CheckStatus::Cancelled);
        assert!(!results["slow"].status.is_failure());
        assert_eq!(results["next"].status, CheckStatus::Passed);
    }

    #[tokio::test]
    async fn cancel_unknown_check_is_noop() {
        assert!(!CancelRegistry::default().cancel("nope"));
    }

    /// A newer run of the same id replaces the older one's switch: the older
    /// run keeps going to its own result, a cancel reaches only the newer one
    #[tokio::test]
    async fn replaced_cancel_switch_keeps_running_and_cancel_reaches_newer() {
        let cancels = CancelRegistry::default();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let older = cancels.register("lint").run(async move {
            finished.await.unwrap();
            CheckResult {
                status: CheckStatus::Passed,
                ..CheckResult::pending("lint")
            }
        });
        let older = tokio::spawn(older);
        tokio::task::yield_now().await; // the older run is under way

        let newer = cancels.register("lint");
        assert!(cancels.cancel("lint"));
        let cancelled = newer.run(std::future::pending::<CheckResult>()).await;
        assert_eq!(cancelled.status, CheckStatus::Cancelled);

        finish.send(()).unwrap();
        assert_eq!(older.await.unwrap().status, CheckStatus::Passed);
    }

    #[tokio::test]
    async fn cancel_kills_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let command = orphan_command(&pidfile);
        let cancels = CancelRegistry::default();
        let checks = vec![check_in("g", "tree", &command)];

        let runner = local_runner(ConfigBuilder::new().build(), &cancels);
        let results = run_and_cancel(runner, cancels, checks, "tree", Some(pidfile.clone())).await;

        assert_eq!(results["tree"].status, CheckStatus::Cancelled);
        assert_dies(wait_for_pid(&pidfile).await).await;
    }

    #[tokio::test]
    async fn timeout_kills_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut check = common::make_exec_check("tree", &orphan_command(&pidfile), None);
        check.definition.timeout = Some(Duration::from_millis(500));

        let result = run_single_check_with_executor(
            &check,
            Path::new("/tmp"),
            &local_sh(),
            &RealCommandExecutor,
            DEFAULT_MAX_OUTPUT_LINES,
        )
        .await;

        assert_eq!(result.status, CheckStatus::TimedOut);
        assert_dies(wait_for_pid(&pidfile).await).await;
    }

    /// Quit / retry-all abort the task running the command
    #[tokio::test]
    async fn aborted_task_kills_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let command = orphan_command(&pidfile);
        let handle = tokio::spawn(async move {
            RealCommandExecutor
                .execute(&command, Path::new("/tmp"), &OutputSink::none())
                .await
        });
        let pid = wait_for_pid(&pidfile).await;
        assert!(!is_dead(pid), "child must be running before abort");

        handle.abort();
        let _ = handle.await;

        assert_dies(pid).await;
    }

    #[tokio::test]
    async fn cancel_docker_run_check_kills_named_container() {
        let executor = Arc::new(HangingExecutor::default());
        let mut config = ConfigBuilder::new().build();
        config.runner = common::test_docker_target("img:latest");
        let cancels = CancelRegistry::default();
        let runner = CheckRunner::with_executor(config, Path::new("/tmp"), executor.clone())
            .with_cancels(cancels.clone());
        let checks = vec![check_in("g", "lint", "cargo clippy")];

        let results = run_and_cancel(runner, cancels, checks, "lint", None).await;

        assert_eq!(results["lint"].status, CheckStatus::Cancelled);
        let executed = executor.executed.lock().unwrap().clone();
        assert_eq!(executed.len(), 1);
        assert!(
            executed[0].starts_with("docker run"),
            "got: {}",
            executed[0]
        );
        assert_eq!(
            *executor.killed.lock().unwrap(),
            vec![container_name(&executed[0])]
        );
    }

    #[tokio::test]
    async fn timeout_docker_run_check_kills_named_container() {
        let executor = HangingExecutor::default();
        let result = execute_command_with_executor(
            "lint".to_string(),
            "cargo clippy",
            Path::new("/tmp"),
            None,
            &common::test_docker_target("img:latest"),
            &HashMap::new(),
            &executor,
            Some(Duration::from_millis(20)),
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        assert_eq!(result.status, CheckStatus::TimedOut);
        let executed = executor.executed.lock().unwrap().clone();
        assert_eq!(
            *executor.killed.lock().unwrap(),
            vec![container_name(&executed[0])]
        );
    }

    #[tokio::test]
    async fn finished_docker_run_check_does_not_kill_container() {
        let mut mock = MockCommandExecutor::new();
        mock.expect_execute().returning(|_, _, _| CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        });
        mock.expect_kill_container().times(0);

        let result = execute_command_with_executor(
            "lint".to_string(),
            "cargo clippy",
            Path::new("/tmp"),
            None,
            &common::test_docker_target("img:latest"),
            &HashMap::new(),
            &mock,
            Some(Duration::from_secs(5)),
            DEFAULT_MAX_OUTPUT_LINES,
            &OutputSink::none(),
        )
        .await;

        assert_eq!(result.status, CheckStatus::Passed);
    }
}

mod streaming_tests {
    use super::*;
    use ci_tui::runner::{CheckRunner, RealCommandExecutor, RunnerEvent};
    use common::configs::{CheckBuilder, ConfigBuilder};
    use std::path::Path;
    use std::sync::Arc;

    /// Run one local `sh` check through [`CheckRunner`]; all events in order
    async fn run_local(command: &str) -> Vec<RunnerEvent> {
        let mut config = ConfigBuilder::new()
            .with_check("g", "live", CheckBuilder::new("Live", command).build())
            .build();
        config.runner = local_sh();
        let runner =
            CheckRunner::with_executor(config, Path::new("/tmp"), Arc::new(RealCommandExecutor));
        let checks = vec![common::make_exec_check("live", command, None)];
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let run = tokio::spawn(async move { runner.run_checks(checks, tx).await });
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        run.await.unwrap().unwrap();
        events
    }

    /// Streamed (stdout, stderr) chunks of check `live`, in arrival order
    fn chunks(events: &[RunnerEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|e| match e {
                RunnerEvent::CheckOutput {
                    check_id,
                    stdout,
                    stderr,
                } if check_id == "live" => Some((stdout.clone(), stderr.clone())),
                _ => None,
            })
            .collect()
    }

    fn finished(events: &[RunnerEvent]) -> (usize, &CheckResult) {
        events
            .iter()
            .enumerate()
            .find_map(|(i, e)| match e {
                RunnerEvent::CheckFinished { result } => Some((i, result)),
                _ => None,
            })
            .expect("CheckFinished")
    }

    #[tokio::test]
    async fn real_executor_streams_chunk_before_exit() {
        let events = run_local("echo a; sleep 1; echo b").await;

        let chunks = chunks(&events);
        assert!(chunks.len() >= 2, "a and b arrive separately: {chunks:?}");
        assert_eq!(chunks[0].0, "a\n", "first chunk arrives before exit");
        assert_eq!(chunks.last().unwrap().0, "b\n");

        let (finished_at, result) = finished(&events);
        let last_chunk = events
            .iter()
            .rposition(|e| matches!(e, RunnerEvent::CheckOutput { .. }))
            .unwrap();
        assert!(last_chunk < finished_at, "chunks precede CheckFinished");
        assert_eq!(result.status, CheckStatus::Passed);
        assert_eq!(result.output, "a\nb\n", "final result stays authoritative");
    }

    #[tokio::test]
    async fn real_executor_batches_fast_output() {
        let events = run_local("seq 1 1000; echo oops >&2").await;

        let chunks = chunks(&events);
        assert!(
            !chunks.is_empty() && chunks.len() < 100,
            "batched, not per line: {} events",
            chunks.len()
        );
        let expected: String = (1..=1000).map(|i| format!("{i}\n")).collect();
        let stdout: String = chunks.iter().map(|(out, _)| out.as_str()).collect();
        let stderr: String = chunks.iter().map(|(_, err)| err.as_str()).collect();
        assert_eq!(stdout, expected, "all content delivered in order");
        assert_eq!(stderr, "oops\n");
        assert_eq!(finished(&events).1.output, expected);
    }

    /// #276: output a background child writes within the grace after its
    /// shell exited is kept, streamed and in the result; the check does not
    /// wait for the child
    #[tokio::test]
    async fn real_executor_keeps_background_output_within_grace() {
        let start = std::time::Instant::now();
        let events = run_local("(sleep 0.05; echo late; sleep 20) & echo started").await;

        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
        let stdout: String = chunks(&events).iter().map(|(o, _)| o.as_str()).collect();
        assert_eq!(stdout, "started\nlate\n");
        let result = finished(&events).1;
        assert_eq!(result.status, CheckStatus::Passed);
        assert_eq!(result.output, "started\nlate\n");
    }

    /// #379: only compose mode's `docker compose` prints Docker warning
    /// lines; a local command's line like one is its own output, streamed
    /// and kept (compose: `filters_docker_warnings_in_stderr`)
    #[tokio::test]
    async fn local_stderr_keeps_docker_warning_lines() {
        let warning = "WARN: FOO variable is not set. Defaulting to a blank string.";
        let command = format!("echo '{warning}' >&2; echo real >&2; exit 1");
        let events = run_local(&command).await;

        let expected = format!("{warning}\nreal\n");
        let stderr: String = chunks(&events).iter().map(|(_, e)| e.as_str()).collect();
        assert_eq!(stderr, expected);
        let result = finished(&events).1;
        assert_eq!(result.status, CheckStatus::Failed);
        assert_eq!(result.error_output, expected);
    }
}

#[cfg(target_os = "linux")]
mod real_executor_tests {
    use ci_tui::runner::{CommandExecutor, OutputSink, RealCommandExecutor};
    use std::path::Path;

    /// Command over the kernel's arg limit (E2BIG) fails with a clear error
    /// instead of a bare "Argument list too long". Linux-only: relies on its
    /// 128 KiB per-arg cap (macOS allows ~1 MiB total)
    #[tokio::test]
    async fn oversized_command_fails_with_clear_error() {
        let files = vec!["src/some/long/path/file_name.rs"; 10_000].join(" ");
        let command = format!("echo {files}");
        let output = RealCommandExecutor
            .execute(&command, Path::new("/tmp"), &OutputSink::none())
            .await;
        assert!(!output.success);
        assert!(
            output.stderr.contains("Command line too long"),
            "stderr: {}",
            output.stderr
        );
    }
}

mod group_barrier_tests {
    use super::*;
    use ci_tui::runner::{CheckRunner, RealCommandExecutor, RunnerEvent};
    use common::configs::{CheckBuilder, ConfigBuilder};
    use common::{collect_events, select_for_a_txt, wait_until};
    use std::sync::Arc;
    use std::time::Duration;

    /// Group `g2` starts only once the receiver took `g1`'s events, though
    /// the channel has room for all of them
    #[tokio::test(flavor = "multi_thread")]
    async fn next_group_waits_until_events_are_taken() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = ConfigBuilder::new()
            .with_check("g1", "c1", CheckBuilder::new("C1", "touch c1_ran").build())
            .with_check("g2", "c2", CheckBuilder::new("C2", "touch c2_ran").build())
            .build();
        config.runner = local_sh();
        let checks = select_for_a_txt(&config, tmp.path());
        let executor = Arc::new(RealCommandExecutor);
        let runner = CheckRunner::with_executor(config, tmp.path(), executor);
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let run = tokio::spawn(async move { runner.run_checks(checks, tx).await });

        let (c1, c2) = (tmp.path().join("c1_ran"), tmp.path().join("c2_ran"));
        assert!(wait_until(Duration::from_secs(10), || c1.exists()));
        // Nothing read yet: give a run that does not wait time to go on
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!c2.exists(), "g2 started before g1's events were taken");

        let events = collect_events(rx).await;
        run.await.unwrap().unwrap();
        assert!(c2.exists(), "g2 never ran");
        assert!(matches!(events.last(), Some(RunnerEvent::AllFinished)));
    }
}
