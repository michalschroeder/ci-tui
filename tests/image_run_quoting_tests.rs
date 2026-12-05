//! Plain-image `docker run` (#313): the expanded `docker.volume_mount`,
//! `docker.work_dir` and `docker.image` reach docker as one argument each,
//! never evaluated by the host shell. Commands are built through the real
//! dispatch (`ExecTarget::build_command`, used by checks, pre-commands and
//! `--fix`) and run by `sh` against a `docker` function printing its argv.

use ci_tui::config::CiConfig;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::path::Path;

mod common;
use common::configs::ConfigBuilder;
use common::{assert_nothing_ran, docker_argv, MockCommandExecutor};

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

/// Image argument and the command after it (`<image> bash -c true`)
fn tail(argv: &[String]) -> &[String] {
    &argv[argv.len() - 4..]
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
    assert_eq!(tail(&argv), ["img", "bash", "-c", "true"], "{argv:?}");
}

#[test]
fn work_dir_and_image_with_spaces_are_one_argument_each() {
    let tmp = tempfile::TempDir::new().unwrap();
    let config = image_config("my image", Some(".:/my app"), Some("/my app"));

    let argv = argv(&config, tmp.path());

    assert_eq!(after(&argv, "-v"), Some(".:/my app"), "{argv:?}");
    assert_eq!(after(&argv, "-w"), Some("/my app"), "{argv:?}");
    assert_eq!(tail(&argv), ["my image", "bash", "-c", "true"], "{argv:?}");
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
    assert_eq!(tail(&argv)[0], injecting("i"), "{argv:?}");

    assert_nothing_ran(tmp.path());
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
