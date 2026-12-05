//! Plain-image `docker run` (#313): the expanded `docker.volume_mount`,
//! `docker.work_dir` and `docker.image` reach docker as one argument each,
//! never evaluated by the host shell. Commands are built through the real
//! dispatch (`ExecTarget::build_command`, used by checks, pre-commands and
//! `--fix`) and run by `sh` against a `docker` function printing its argv;
//! the binary runs against a `docker` stub on `PATH` logging its argv.

use ci_tui::config::CiConfig;
use ci_tui::exit;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Output;

mod common;
use common::configs::ConfigBuilder;
use common::{
    assert_code, assert_nothing_ran, docker_argv, git, run_ci_tui_env, split_nul, write,
    MockCommandExecutor,
};

/// Plain image `image` with `volume_mount` and `work_dir` (if any)
fn image_config(image: &str, mount: Option<&str>, work_dir: Option<&str>) -> CiConfig {
    let mut builder = ConfigBuilder::new().with_image(image);
    if let Some(mount) = mount {
        builder = builder.with_volume_mount(mount);
    }
    if let Some(work_dir) = work_dir {
        builder = builder.with_work_dir(work_dir);
    }
    builder.build()
}

/// Argv `docker` gets for `true` as `config` builds it, run in `dir`.
/// Plain image never asks the executor about containers.
fn argv(config: &CiConfig, dir: &Path) -> Vec<String> {
    let mut mock = MockCommandExecutor::new();
    mock.expect_running_container().never();
    mock.expect_execute().never();
    let built = config
        .runner
        .build_command(None, &HashMap::new(), "true", dir, &mock);
    docker_argv(&built.command, dir)
}

/// Argument following the first `flag` of `argv`
fn after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let at = argv.iter().position(|a| a == flag)?;
    argv.get(at + 1).map(String::as_str)
}

/// End of options, the image argument and the command after it
/// (`-- <image> bash -c true`)
fn tail(argv: &[String]) -> &[String] {
    &argv[argv.len() - 5..]
}

/// Path with shell syntax: `$()`, backticks, `;` and a trailing comment
/// (unquoted, each `touch` would create a `pwned-<tag>*` file and the shell
/// would still exit 0)
fn injecting(tag: &str) -> String {
    format!("/x $(touch pwned-{tag}1) `touch pwned-{tag}2`; touch pwned-{tag}3 #")
}

#[test]
fn mount_source_with_space_is_one_argument() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("my repo");
    std::env::set_var("CI_TUI_TEST_QUOTE_SPACE", &repo);
    let config = image_config("img", Some("${CI_TUI_TEST_QUOTE_SPACE}:/app"), None);

    let argv = argv(&config, tmp.path());

    let expected = format!("{}:/app", repo.display());
    assert_eq!(after(&argv, "-v"), Some(expected.as_str()), "{argv:?}");
    assert_eq!(tail(&argv), ["--", "img", "bash", "-c", "true"], "{argv:?}");
}

#[test]
fn work_dir_and_image_with_spaces_are_one_argument_each() {
    let tmp = tempfile::TempDir::new().unwrap();
    let config = image_config("my image", Some(".:/my app"), Some("/my app"));

    let argv = argv(&config, tmp.path());

    assert_eq!(after(&argv, "-v"), Some(".:/my app"), "{argv:?}");
    assert_eq!(after(&argv, "-w"), Some("/my app"), "{argv:?}");
    assert_eq!(
        tail(&argv),
        ["--", "my image", "bash", "-c", "true"],
        "{argv:?}"
    );
}

#[test]
fn shell_syntax_in_mount_work_dir_and_image_is_never_evaluated() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::env::set_var("CI_TUI_TEST_QUOTE_INJECT", injecting("e"));
    let cases = [
        (
            image_config("img", Some("${CI_TUI_TEST_QUOTE_INJECT}:/app"), None),
            "-v",
            format!("{}:/app", injecting("e")),
        ),
        (
            image_config("img", Some(&format!("{}:/app", injecting("m"))), None),
            "-v",
            format!("{}:/app", injecting("m")),
        ),
        (
            image_config("img", None, Some(&injecting("w"))),
            "-w",
            injecting("w"),
        ),
    ];
    for (config, flag, expected) in cases {
        let argv = argv(&config, tmp.path());
        assert_eq!(after(&argv, flag), Some(expected.as_str()), "{argv:?}");
    }
    let argv = argv(&image_config(&injecting("i"), None, None), tmp.path());
    assert_eq!(tail(&argv)[1], injecting("i"), "{argv:?}");

    assert_nothing_ran(tmp.path());
}

#[test]
fn option_like_image_follows_end_of_options() {
    // Without `--`, docker reads `--help` as its own option: prints help,
    // exits 0, runs no check
    let tmp = tempfile::TempDir::new().unwrap();
    let argv = argv(&image_config("--help", None, None), tmp.path());

    assert_eq!(
        tail(&argv),
        ["--", "--help", "bash", "-c", "true"],
        "{argv:?}"
    );
}

#[test]
fn blank_var_next_to_text_expands_to_nothing() {
    // No shell sees the quoted value, so ci-tui empties the unset `${VAR}`
    // (docs: a blank var next to other text is fine)
    let tmp = tempfile::TempDir::new().unwrap();
    std::env::remove_var("CI_TUI_TEST_QUOTE_UNSET");
    let config = image_config("img", Some("/src:/app${CI_TUI_TEST_QUOTE_UNSET}"), None);

    let argv = argv(&config, tmp.path());

    assert_eq!(after(&argv, "-v"), Some("/src:/app"), "{argv:?}");
}

#[test]
fn shell_expansion_other_than_braced_names_is_literal() {
    // `$VAR`, `${VAR:-x}` and `~` were the host shell's: now verbatim
    let tmp = tempfile::TempDir::new().unwrap();
    let mount = "~/$HOME/${CI_TUI_TEST_QUOTE_DEFAULT:-.}:/app";
    let config = image_config("img", Some(mount), None);

    let argv = argv(&config, tmp.path());

    assert_eq!(after(&argv, "-v"), Some(mount), "{argv:?}");
}

// Edge case: the binary reads a YAML file from disk, so the config stays raw YAML.
/// Plain-image config mounting `${HOST_PWD}`: a pre-command and check
/// `lint` (`.rs` files) with a fix, each an `echo` naming itself
const CLI_CONFIG: &str = r#"version: 2
docker:
  image: img
  shell: sh
  volume_mount: "${HOST_PWD}:/app"
git:
  base_branch: main
  fallback_branch: HEAD~1
file_patterns:
  rust:
    pattern: '\.rs$'
checks:
  g:
    pre_commands:
      - name: pre
        command: "echo pre"
    checks:
      lint:
        name: Lint
        command: "echo lint {files}"
        fix_command: "echo fix {files}"
        triggers:
          file_pattern: rust
"#;

/// `tmp/<name>` holding [`CLI_CONFIG`] and `a.rs`, plus a fake `docker` in
/// `tmp/bin`: `version` succeeds, any other call appends its argv to the
/// file `$CI_TUI_TEST_DOCKER_LOG` (NUL-terminated, then `END`), exits 0
fn stubbed_project(tmp: &Path, name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = "#!/bin/sh\n[ \"$1\" = version ] && exit 0\n\
                  { printf '%s\\0' \"$@\"; printf 'END\\0'; } >> \"$CI_TUI_TEST_DOCKER_LOG\"\n";
    write(tmp, "bin/docker", script);
    let stub = tmp.join("bin/docker");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let project = tmp.join(name);
    write(&project, "ci-tui.yaml", CLI_CONFIG);
    write(&project, "a.rs", "fn a() {}\n");
    project
}

/// ci-tui with `args` in `project` (made by [`stubbed_project`] in `tmp`),
/// `HOST_PWD` = `mount_src`
fn run_stubbed(tmp: &Path, project: &Path, mount_src: &Path, args: &[&str]) -> Output {
    let path = format!(
        "{}:{}",
        tmp.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let log = tmp.join("docker.log");
    let env = [
        ("PATH", path.as_str()),
        ("CI_TUI_TEST_DOCKER_LOG", log.to_str().unwrap()),
        ("HOST_PWD", mount_src.to_str().unwrap()),
    ];
    run_ci_tui_env(project, args, &env)
}

/// Argv of each `docker` call the stub in `tmp` logged
fn docker_calls(tmp: &Path) -> Vec<Vec<String>> {
    let args = split_nul(std::fs::read(tmp.join("docker.log")).unwrap_or_default());
    let calls = args
        .split(|arg| arg == "END")
        .filter(|call| !call.is_empty());
    calls.map(<[String]>::to_vec).collect()
}

/// Logged calls whose command (`sh -c` argument, last) starts with `prefix`
fn calls_running(tmp: &Path, prefix: &str) -> usize {
    let calls = docker_calls(tmp);
    calls
        .iter()
        .filter(|call| call.last().unwrap().starts_with(prefix))
        .count()
}

#[test]
fn cli_check_pre_command_and_fix_mount_a_path_with_a_space() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = stubbed_project(tmp.path(), "my repo");

    let simple = run_stubbed(tmp.path(), &repo, &repo, &["--simple", "--files", "a.rs"]);
    assert_code(&simple, exit::SUCCESS);
    let fix = run_stubbed(tmp.path(), &repo, &repo, &["--fix", "--files", "a.rs"]);
    assert_code(&fix, exit::SUCCESS);

    let calls = docker_calls(tmp.path());
    for prefix in ["echo pre", "echo lint", "echo fix"] {
        assert!(
            calls_running(tmp.path(), prefix) > 0,
            "no `{prefix}`: {calls:?}"
        );
    }
    let mount = format!("{}:/app", repo.display());
    for call in &calls {
        assert_eq!(after(call, "-v"), Some(mount.as_str()), "{call:?}");
    }
}

#[test]
fn cached_pass_does_not_match_another_mount_source() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = stubbed_project(tmp.path(), "repo");
    git(&repo, &["init", "-q"]);
    let other = tmp.path().join("other");
    let run = |mount_src: &Path| {
        let out = run_stubbed(
            tmp.path(),
            &repo,
            mount_src,
            &["--simple", "--files", "a.rs"],
        );
        assert_code(&out, exit::SUCCESS);
    };

    run(&repo);
    run(&repo);
    assert_eq!(
        calls_running(tmp.path(), "echo lint"),
        1,
        "second run cached"
    );

    run(&other);
    assert_eq!(
        calls_running(tmp.path(), "echo lint"),
        2,
        "another mount source runs again: {:?}",
        docker_calls(tmp.path())
    );
}
