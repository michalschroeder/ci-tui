//! Env keys that are not shell identifiers (#318): `A.B`, `A-B`, `1A`,
//! `-A` reach the command at every env level in local mode (the binary,
//! real commands) and as `-e` arguments of every docker command (built
//! commands run by `sh` against a `docker` function printing its argv);
//! no key or value injects shell syntax; keys that can never be env entries
//! (empty, `=`, NUL) fail the load with exit 2.

use ci_tui::config::ComposeConfig;
use ci_tui::exit;
use ci_tui::runner::{
    build_compose_run_command, build_docker_exec_command, build_docker_run_command,
};
use std::collections::HashMap;
use std::path::Path;

mod common;
use common::configs::{local_yaml, YAML_HEAD};
use common::{assert_code, project, run_config, simple_run, stderr, test_image_config, write};

/// YAML flow mapping of `entries`, keys and values JSON-quoted (valid YAML
/// double-quoted scalars, any character escaped)
fn yaml_map(entries: &[(String, String)]) -> String {
    let quote = |s: &String| serde_json::to_string(s).unwrap();
    let pairs: Vec<String> = entries
        .iter()
        .map(|(k, v)| format!("{}: {}", quote(k), quote(v)))
        .collect();
    format!("{{{}}}", pairs.join(", "))
}

/// Env of one level: keys `<p>.B`, `<p>-B`, `1<p>`, each with `value`
fn level(p: &str, value: &str) -> Vec<(String, String)> {
    [format!("{p}.B"), format!("{p}-B"), format!("1{p}")]
        .map(|k| (k, value.to_string()))
        .to_vec()
}

/// NUL-terminated strings of `bytes` (an `env -0` dump, a printed argv)
fn split_nul(bytes: Vec<u8>) -> Vec<String> {
    let text = String::from_utf8(bytes).unwrap();
    text.split_terminator('\0').map(str::to_owned).collect()
}

/// Entries (`K=V`) of an `env -0` dump at `path`
fn env_dump(path: &Path) -> Vec<String> {
    split_nul(std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

/// Assert every `(k, v)` of `expected` is an entry `k=v` of `env`
fn assert_env_has(env: &[String], expected: &[(String, String)]) {
    for (k, v) in expected {
        let entry = format!("{k}={v}");
        assert!(env.contains(&entry), "missing {entry:?} in {env:#?}");
    }
}

/// Key with shell syntax: quotes, `$()`, backticks, `;`, spaces, a newline
/// (each would `touch` a `pwned-k*` file if the shell ran it)
const INJECT_KEY: &str = "K '\"$(touch pwned-k1)`touch pwned-k2`;touch pwned-k3 \n x";

/// Value with the same shell syntax ([`INJECT_KEY`]) plus `$HOME`
const INJECT_VALUE: &str = "v '\"$(touch pwned-v1)`touch pwned-v2`;touch pwned-v3\nline2 $HOME";

/// Assert no injected `touch` created a `pwned-*` file in `dir`
fn assert_nothing_ran(dir: &Path) {
    let pwned: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("pwned"))
        .collect();
    assert!(pwned.is_empty(), "injected commands ran: {pwned:?}");
}

mod local_mode {
    use super::*;

    #[test]
    fn odd_keys_reach_commands_at_every_env_level() {
        let mut global = level("G", "global");
        global.push(("-G".to_string(), "dash".to_string()));
        let pre = level("P", "pre");
        let check = level("C", "check");
        // Edge case: env at every level (global, pre-command, check), each
        // dumped by its command; the builder has no pre-command env
        let config = format!(
            "{YAML_HEAD}runner: local\nlocal:\n  env: {}\nchecks:\n  g:\n    pre_commands:\n      - name: pre\n        command: env -0 > pre.env\n        env: {}\n    checks:\n      c:\n        name: C\n        command: env -0 > check.env\n        env: {}\n",
            yaml_map(&global),
            yaml_map(&pre),
            yaml_map(&check),
        );
        let local = level("L", "local");
        let tmp = project(&config, false);
        write(
            tmp.path(),
            "ci-tui.local.yaml",
            &format!("local:\n  env: {}\n", yaml_map(&local)),
        );

        let out = simple_run(tmp.path(), &[]);

        assert_code(&out, exit::SUCCESS);
        let shared = [&global[..], &local[..]].concat();
        assert_env_has(
            &env_dump(&tmp.path().join("pre.env")),
            &[&shared[..], &pre[..]].concat(),
        );
        assert_env_has(
            &env_dump(&tmp.path().join("check.env")),
            &[&shared[..], &check[..]].concat(),
        );
    }

    /// `--simple` run of a local-mode check with only `env`, dumping its
    /// env to `check.env`; the project dir and the dump
    fn run_check_with(env: &[(String, String)]) -> (tempfile::TempDir, Vec<String>) {
        let config = format!(
            "{}        env: {}\n",
            local_yaml("env -0 > check.env"),
            yaml_map(env)
        );
        let tmp = project(&config, false);
        let out = simple_run(tmp.path(), &[]);
        assert_code(&out, exit::SUCCESS);
        let dump = env_dump(&tmp.path().join("check.env"));
        (tmp, dump)
    }

    #[test]
    fn local_file_keeps_plain_scalars_as_written() {
        // Edge case: plain-scalar `1.10` key (values are quoted strings since
        // #338); a local file that sets only `max_parallel` must not turn
        // either into `1.1`
        let config = format!(
            "{}        env: {{V: '1.10'}}\nlocal:\n  env: {{1.10: original}}\n",
            local_yaml("env -0 > check.env")
        );
        let tmp = project(&config, false);
        write(tmp.path(), "ci-tui.local.yaml", "max_parallel: 1\n");

        let out = simple_run(tmp.path(), &[]);

        assert_code(&out, exit::SUCCESS);
        let expected = [("1.10", "original"), ("V", "1.10")].map(|(k, v)| (k.into(), v.into()));
        assert_env_has(&env_dump(&tmp.path().join("check.env")), &expected);
    }

    #[test]
    fn dash_key_alone_is_not_an_env_option() {
        // Edge case: the only assignment, so nothing before it ends `env`'s
        // options but `--`
        let env = [("-A".to_string(), "y".to_string())];
        let (_tmp, dump) = run_check_with(&env);
        assert_env_has(&dump, &env);
    }

    #[test]
    fn keys_and_values_arrive_verbatim_and_execute_nothing() {
        let env = [(INJECT_KEY.to_string(), INJECT_VALUE.to_string())];
        let (tmp, dump) = run_check_with(&env);
        assert_env_has(&dump, &env);
        assert_nothing_ran(tmp.path());
    }
}

mod docker_commands {
    use super::*;
    use pretty_assertions::assert_eq;

    /// Arguments `docker` gets when `sh` runs `command` in `dir`: `docker`
    /// is a shell function printing them NUL-terminated (no real docker)
    fn docker_argv(command: &str, dir: &Path) -> Vec<String> {
        let script = format!("docker() {{ printf '%s\\0' \"$@\"; }}\n{command}");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}: {}", stderr(&out));
        split_nul(out.stdout)
    }

    /// Sorted arguments following each `-e` of `argv`
    fn env_args(argv: &[String]) -> Vec<String> {
        let mut env: Vec<String> = argv
            .windows(2)
            .filter(|w| w[0] == "-e")
            .map(|w| w[1].clone())
            .collect();
        env.sort();
        env
    }

    /// Sorted `K=V` of `env`
    fn assignments(env: &HashMap<String, String>) -> Vec<String> {
        let mut expected: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        expected.sort();
        expected
    }

    /// The docker command each mode builds for `env`: exec (running
    /// container), run (plain image), compose run (stopped service)
    fn built(mode: &str, env: &HashMap<String, String>) -> String {
        match mode {
            "exec" => build_docker_exec_command("cid", env, "true", "sh"),
            "run" => build_docker_run_command(&test_image_config("img"), "sh", env, "true", "n"),
            "compose" => {
                let compose = ComposeConfig {
                    project_dir: ".".to_string(),
                    service: "app".to_string(),
                };
                build_compose_run_command(&compose, "app", "sh", env, "true", "n")
            }
            other => panic!("unknown mode {other}"),
        }
    }

    /// Keys that are no identifiers (one starting with `-`) plus a plain one
    fn odd_keys() -> HashMap<String, String> {
        let pairs = [
            ("A.B", "x"),
            ("A-B", "z"),
            ("1A", "w"),
            ("-A", "y"),
            ("A B", "v"),
            ("ü", "u"),
            ("PLAIN", "p"),
        ];
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[rstest::rstest]
    #[case::odd_keys(odd_keys())]
    #[case::shell_syntax(HashMap::from([(INJECT_KEY.to_string(), INJECT_VALUE.to_string())]))]
    fn env_entries_are_e_arguments_verbatim(
        #[case] env: HashMap<String, String>,
        #[values("exec", "run", "compose")] mode: &str,
    ) {
        let tmp = tempfile::TempDir::new().unwrap();

        let argv = docker_argv(&built(mode, &env), tmp.path());

        assert_eq!(env_args(&argv), assignments(&env), "{argv:?}");
        assert_eq!(argv[argv.len() - 3..], ["sh", "-c", "true"], "{argv:?}");
        assert_nothing_ran(tmp.path());
    }
}

/// Keys as YAML double-quoted scalars: the same text as their Debug form
#[rstest::rstest]
#[case::validate(&["validate"], "\"\": x", "\"\"")]
#[case::simple(&["--simple", "--files", "a.rs"], "\"A=B\": x", "\"A=B\"")]
#[case::list(&["--list", "--files", "a.rs"], "\"A\\0B\": x", "\"A\\0B\"")]
#[case::validate_key_twice_as_string(&["validate"], "1: x, \"1\": y", "\"1\"")]
fn invalid_key_exits_2_naming_key_location_and_file(
    #[case] args: &[&str],
    #[case] entries: &str,
    #[case] key: &str,
) {
    let config = format!("{}        env: {{{entries}}}\n", local_yaml("'true'"));
    let (_tmp, out) = run_config(&config, args);

    assert_code(&out, exit::CONFIG_ERROR);
    let err = stderr(&out);
    assert!(err.contains("checks.g.checks.c: `env`"), "{err}");
    assert!(err.contains(&format!("key {key}")), "{err}");
    assert!(err.contains("ci-tui.yaml"), "{err}");
}
