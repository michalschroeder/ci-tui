//! JSON Schema for `ci-tui.yaml`, derived via `schemars` from the config structs.
//!
//! Printed by `ci-tui schema`, committed at `schema/ci-tui.schema.json` and attached to each
//! release; the `init` template points editors at it via a
//! `# yaml-language-server: $schema=...` line.

/// Config JSON Schema (root: the on-disk config shape).
fn schema() -> schemars::Schema {
    schemars::schema_for!(crate::config::RawCiConfig)
}

/// Config JSON Schema as pretty-printed JSON with a trailing newline.
pub fn generate() -> String {
    let json = serde_json::to_string_pretty(&schema()).expect("schema serializes to JSON");
    format!("{json}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Repo-relative path of the committed schema.
    const SCHEMA_FILE: &str = "schema/ci-tui.schema.json";

    fn manifest_path(rel: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
    }

    fn validator() -> &'static jsonschema::Validator {
        static VALIDATOR: std::sync::OnceLock<jsonschema::Validator> = std::sync::OnceLock::new();
        VALIDATOR.get_or_init(|| {
            jsonschema::validator_for(schema().as_value())
                .expect("generated schema must be a valid JSON Schema")
        })
    }

    /// Schema errors for `yaml` (empty = valid), YAML converted via serde_json.
    fn schema_errors(yaml: &str) -> Vec<String> {
        let value: serde_json::Value = serde_yaml::from_str(yaml).unwrap();
        validator()
            .iter_errors(&value)
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect()
    }

    fn load_config_accepts(yaml: &str) -> Result<(), String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ci-tui.yaml");
        std::fs::write(&path, yaml).unwrap();
        crate::commands::validate(&path)
            .map(drop)
            .map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn test_committed_schema_matches_generated() {
        let committed = std::fs::read_to_string(manifest_path(SCHEMA_FILE)).unwrap_or_default();
        assert!(
            committed == generate(),
            "{SCHEMA_FILE} is out of date with the config structs; regenerate with \
             `make schema` (or `cargo run -q -- schema > {SCHEMA_FILE}`)"
        );
    }

    #[rstest::rstest]
    #[case::init_template(crate::commands::TEMPLATE.to_string())]
    #[case::repo_config(std::fs::read_to_string(manifest_path("ci-tui.yaml")).unwrap())]
    #[case::php_example(
        std::fs::read_to_string(manifest_path("docs/examples/php-symfony.yaml")).unwrap()
    )]
    #[case::plain_image_without_compose_keys(
        "version: 2\ndocker: {image: img, shell: bash, volume_mount: '.:/app', work_dir: /app, user: host}\n\
         git: {base_branch: main, fallback_branch: HEAD~1}\nfile_patterns: {}\nchecks: {}\n"
            .to_string()
    )]
    #[case::env_keys_that_are_no_identifiers(
        "version: 2\nrunner: local\nlocal: {env: {A.B: x, \"-A\": y, 1.10: z, A B: w}}\n\
         git: {base_branch: main, fallback_branch: HEAD~1}\nfile_patterns: {}\nchecks: {}\n"
            .to_string()
    )]
    #[case::local_runner_without_docker(
        "version: 2\nrunner: local\ngit: {base_branch: main, fallback_branch: HEAD~1}\n\
         file_patterns: {}\nchecks: {}\n"
            .to_string()
    )]
    fn test_valid_config_passes_schema(#[case] yaml: String) {
        load_config_accepts(&yaml).expect("fixture must load");
        let errors = schema_errors(&yaml);
        assert!(errors.is_empty(), "{errors:#?}");
    }

    const MINIMAL: &str = "version: 2\n\
        docker: {project_dir: ., shell: bash}\n\
        git: {base_branch: main, fallback_branch: HEAD~1}\n\
        file_patterns: {src: {pattern: '\\.rs$'}}\n\
        checks:\n  g:\n    checks:\n      c:\n        name: C\n        command: 'true'\n";

    #[rstest::rstest]
    #[case::unknown_top_level_field("not_a_field: true\n")]
    #[case::unknown_check_field("        colour: red\n")]
    #[case::wrong_type_parallel("    parallel: yes please\n")]
    #[case::bad_timeout("        timeout: 10x\n")]
    #[case::zero_timeout("        timeout: 0s\n")]
    #[case::bad_runner("runner: podman\n")]
    #[case::zero_max_parallel("max_parallel: 0\n")]
    #[case::zero_group_max_parallel("    max_parallel: 0\n")]
    #[case::empty_env_key("        env: {\"\": x}\n")]
    #[case::env_key_with_equals("        env: {\"A=B\": x}\n")]
    #[case::env_key_with_nul("        env: {\"A\\0B\": x}\n")]
    #[case::env_value_with_nul("        env: {A: \"x\\0y\"}\n")]
    #[case::unknown_strategy(
        "        triggers:\n          test_discovery:\n            source_pattern: src\n            \
         strategies:\n              - type: magic\n"
    )]
    fn test_invalid_config_fails_schema(#[case] extra: &str) {
        // Appended: indentation picks the level (top / group `g` / check `c`).
        let yaml = format!("{MINIMAL}{extra}");
        assert!(
            load_config_accepts(&yaml).is_err(),
            "load_config accepted:\n{yaml}"
        );
        assert!(!schema_errors(&yaml).is_empty(), "schema accepted:\n{yaml}");
    }

    /// One step of a path into a config value
    #[derive(Debug, Clone)]
    enum Step {
        /// That mapping key (`properties`)
        Key(String),
        /// Every value of a mapping (`additionalProperties`)
        AnyValue,
        /// Every item of a sequence (`items`)
        AnyItem,
    }

    /// Path to a string value the schema types, and whether the schema also
    /// constrains its text (`pattern`: a non-string may fail on that first)
    struct StringPath {
        steps: Vec<Step>,
        patterned: bool,
    }

    impl std::fmt::Display for StringPath {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            for (i, step) in self.steps.iter().enumerate() {
                match step {
                    Step::Key(key) if i == 0 => write!(f, "{key}")?,
                    Step::Key(key) => write!(f, ".{key}")?,
                    Step::AnyValue => write!(f, ".*")?,
                    Step::AnyItem => write!(f, "[*]")?,
                }
            }
            Ok(())
        }
    }

    impl StringPath {
        /// Why `load`, the load result of an integer at `at` (one concrete
        /// location of this path), is not the strict rejection naming `at`;
        /// `None` if it is. A patterned string may fail on its text first.
        fn problem(&self, at: &str, load: Result<(), String>) -> Option<String> {
            let error = match load {
                Ok(()) => return Some("loaded".to_string()),
                Err(error) => error,
            };
            let strict = error.contains(&format!("{at}: expected a string"));
            (!strict && !self.patterned).then(|| format!("not the strict error naming it: {error}"))
        }
    }

    /// Every free-text string the schema types (`string` or `[string, null]`,
    /// no `const` / `enum`) below `node`, through `$ref`s into `root`'s
    /// `$defs` and alternatives
    fn string_paths(
        root: &serde_json::Value,
        node: &serde_json::Value,
        steps: &mut Vec<Step>,
        out: &mut Vec<StringPath>,
    ) {
        if let Some(name) = node["$ref"].as_str() {
            let name = name.trim_start_matches("#/$defs/");
            string_paths(root, &root["$defs"][name], steps, out);
        }
        for alternatives in ["anyOf", "oneOf", "allOf"] {
            for alt in node[alternatives].as_array().into_iter().flatten() {
                string_paths(root, alt, steps, out);
            }
        }
        let children = node["properties"].as_object().into_iter().flatten();
        let children = children
            .map(|(key, sub)| (Step::Key(key.clone()), sub))
            .chain([(Step::AnyValue, &node["additionalProperties"])])
            .chain([(Step::AnyItem, &node["items"])])
            .filter(|(_, sub)| sub.is_object());
        for (step, sub) in children {
            steps.push(step);
            string_paths(root, sub, steps, out);
            steps.pop();
        }
        let types = match &node["type"] {
            serde_json::Value::Array(types) => types.iter().collect(),
            single => vec![single],
        };
        let free_text = node.get("const").is_none() && node.get("enum").is_none();
        if types.iter().any(|t| *t == "string") && free_text {
            out.push(StringPath {
                steps: steps.clone(),
                patterned: node.get("pattern").is_some(),
            });
        }
    }

    /// Values at `steps` below `value` (existing keys only), each with its
    /// path as serde_yaml names it in errors (`a.b[1].c`), `at` being
    /// `value`'s
    fn locations<'a>(
        value: &'a mut serde_yaml::Value,
        steps: &[Step],
        at: &str,
    ) -> Vec<(String, &'a mut serde_yaml::Value)> {
        let Some((step, rest)) = steps.split_first() else {
            return vec![(at.to_string(), value)];
        };
        let key_path = |key: &str| {
            if at.is_empty() {
                key.to_string()
            } else {
                format!("{at}.{key}")
            }
        };
        let children: Vec<(String, &mut serde_yaml::Value)> = match (step, value) {
            (Step::Key(key), serde_yaml::Value::Mapping(map)) => {
                let child = map.get_mut(key.as_str());
                child
                    .map(|child| (key_path(key), child))
                    .into_iter()
                    .collect()
            }
            (Step::AnyValue, serde_yaml::Value::Mapping(map)) => map
                .iter_mut()
                .map(|(key, child)| (key_path(key.as_str().expect("string keys")), child))
                .collect(),
            (Step::AnyItem, serde_yaml::Value::Sequence(items)) => items
                .iter_mut()
                .enumerate()
                .map(|(i, child)| (format!("{at}[{i}]"), child))
                .collect(),
            _ => Vec::new(),
        };
        children
            .into_iter()
            .flat_map(|(path, child)| locations(child, rest, &path))
            .collect()
    }

    /// Valid configs that together set every string field of the schema:
    /// compose mode (all but the plain-image keys), then plain-image mode
    const FULL_CONFIGS: [&str; 2] = [
        r#"version: 2
docker: {project_dir: ., service: app, shell: sh, env: {A: a}}
local: {shell: bash, env: {A: a}}
git: {base_branch: main, fallback_branch: HEAD~1}
timeout: 30s
file_patterns: {src: {pattern: '\.rs$', color: blue}}
ignore_patterns: ['\.lock$']
checks:
  g:
    name: G
    pre_commands:
      - {name: Init, command: init, service: app, env: {A: a}, timeout: 30s}
    checks:
      c:
        name: C
        command: check
        service: app
        fix_command: fix
        env: {A: a}
        timeout: 30s
        error_pattern: 'error:'
        triggers:
          file_pattern: src
          files_filter: '\.rs$'
          test_discovery:
            source_pattern: src
            strategies:
              - {type: path_mapping, rules: [{source: 'src/{path}.rs', tests: ['tests/{path}.rs']}]}
              - {type: grep_search, search_dirs: [tests], pattern: '{basename}'}
"#,
        "version: 2\n\
         docker: {image: img, shell: sh, volume_mount: '.:/app', work_dir: /app, user: host}\n\
         git: {base_branch: main, fallback_branch: HEAD~1}\nfile_patterns: {}\nchecks: {}\n",
    ];

    /// For each location of `path` in [`FULL_CONFIGS`]: that config with
    /// only that value set to an integer, and the location
    fn with_integer_at(path: &StringPath) -> Vec<(String, String)> {
        let mut inputs = Vec::new();
        for yaml in FULL_CONFIGS {
            let config: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
            let count = locations(&mut config.clone(), &path.steps, "").len();
            for i in 0..count {
                let mut config = config.clone();
                let (at, value) = locations(&mut config, &path.steps, "").swap_remove(i);
                *value = 42.into();
                inputs.push((at, serde_yaml::to_string(&config).unwrap()));
            }
        }
        inputs
    }

    /// #338: every string the schema types rejects a non-string scalar at
    /// load too, naming the field (a new `String` field without the strict
    /// deserializer fails)
    #[test]
    fn test_non_string_scalar_fails_load_and_schema_at_every_string_path() {
        for yaml in FULL_CONFIGS {
            load_config_accepts(yaml).expect("full config must load");
            assert!(schema_errors(yaml).is_empty(), "{:#?}", schema_errors(yaml));
        }
        let root = schema();
        let mut paths = Vec::new();
        string_paths(
            root.as_value(),
            root.as_value(),
            &mut Vec::new(),
            &mut paths,
        );
        let names: Vec<String> = paths.iter().map(ToString::to_string).collect();
        for expected in [
            "local.env.*",
            "checks.*.pre_commands[*].name",
            "ignore_patterns[*]",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "{expected} not in {names:#?}"
            );
        }
        let mut accepted = Vec::new();
        for path in &paths {
            let inputs = with_integer_at(path);
            if inputs.is_empty() {
                accepted.push(format!("{path}: in no FULL_CONFIGS entry, add it"));
            }
            for (at, yaml) in inputs {
                assert!(
                    !schema_errors(&yaml).is_empty(),
                    "schema accepted {at}:\n{yaml}"
                );
                if let Some(problem) = path.problem(&at, load_config_accepts(&yaml)) {
                    accepted.push(format!("{at} ({path}): {problem}"));
                }
            }
        }
        assert!(
            accepted.is_empty(),
            "integer not rejected as non-string:\n{accepted:#?}"
        );
    }

    #[rstest::rstest]
    #[case::docker_missing("docker: {project_dir: ., shell: bash}\n", "")]
    #[case::docker_null("docker: {project_dir: ., shell: bash}\n", "docker: ~\n")]
    #[case::unsupported_version("version: 2\n", "version: 3\n")]
    #[case::compose_without_project_dir(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {shell: bash}\n"
    )]
    #[case::volume_mount_without_image(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {project_dir: ., shell: bash, volume_mount: '.:/app'}\n"
    )]
    #[case::work_dir_without_image(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {project_dir: ., shell: bash, work_dir: /app}\n"
    )]
    #[case::user_without_image(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {project_dir: ., shell: bash, user: host}\n"
    )]
    #[case::project_dir_with_image(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {image: img, project_dir: ., shell: bash}\n"
    )]
    #[case::service_with_image(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {image: img, service: app, shell: bash}\n"
    )]
    #[case::docker_env_key_with_equals(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {project_dir: ., shell: bash, env: {\"A=B\": x}}\n"
    )]
    #[case::removed_docker_container(
        "docker: {project_dir: ., shell: bash}\n",
        "docker: {project_dir: ., shell: bash, container: c}\n"
    )]
    fn test_replaced_field_fails_schema(#[case] from: &str, #[case] to: &str) {
        let yaml = MINIMAL.replace(from, to);
        assert!(
            load_config_accepts(&yaml).is_err(),
            "load_config accepted:\n{yaml}"
        );
        assert!(!schema_errors(&yaml).is_empty(), "schema accepted:\n{yaml}");
    }
}
