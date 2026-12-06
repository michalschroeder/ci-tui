# CI-TUI Configuration Reference

This document provides a comprehensive reference for configuring CI-TUI via YAML configuration files.

## Overview

CI-TUI uses YAML-based configuration files to define how CI checks are discovered, executed, and displayed. The configuration format is version 2, which supports advanced features like test discovery, parallel execution, and flexible Docker integration.

A configuration file defines:
- Docker container setup
- Git change detection parameters
- File pattern matching for triggers
- Check definitions with commands and execution rules
- Test discovery strategies for intelligent test selection

Run `ci-tui init` to generate a commented starter file. Run `ci-tui validate [path]` to check a config without running it. `init` sets `git.base_branch` to the default branch of the repo the file is written into: `origin/HEAD` (when it resolves), else an existing local `main` / `master`, else the current branch (`main` outside a repository), and prints it.

### Config Discovery

Without `--config`, ci-tui uses the nearest `ci-tui.yaml` from the current directory up to the git repository root (only the current directory outside a repository), and runs as if launched from that file's directory: git detection, docker commands, a relative `docker.project_dir` and cwd-relative `--files` all resolve from there. With `--config`, nothing is searched and the current directory is used. `ci-tui validate` without a path checks the same file a run would use; `ci-tui init` writes `ci-tui.yaml` in the current directory.

### Local Overrides (`ci-tui.local.yaml`)

A `ci-tui.local.yaml` next to the config file (found or given with `--config`) is merged into it, for personal settings you don't commit (add it to your `.gitignore`). Same shape as the config, but only these keys:

```yaml
docker:
  service: app-debug   # replaces docker.service (compose mode only)
  env:                 # merged into docker.env, local wins per key
    XDEBUG_MODE: debug
local:
  env:                 # merged into local.env, local wins per key
    RUST_LOG: debug
max_parallel: 2
notify: true
```

Any other key, a wrong type (an unquoted `8080` / `true` env value or `service` too: [quote them](#top-level-structure)) or invalid YAML fails startup (exit 2) naming the file; mode rules still apply to the merged config (`docker.service` with `docker.image` is rejected). `docker` keys are ignored when the config has no `docker:` section (e.g. `runner: local`). CLI flags beat both files (`--jobs` replaces `max_parallel`, `--notify` enables `notify`). Overrides count toward the result cache like the config itself (`notify` excepted); a file with nothing else that applies (only `notify`, or `docker` keys without a `docker:` section) leaves the config exactly as `ci-tui.yaml` has it. Either way, values keep their spelling as written in each file (`1.10` stays `1.10`): the overrides are applied onto the config, only the mode rules are checked on the merged YAML. `docker` keys apply only with `runner: docker` and `local.env` only with `runner: local`, as the sections they adjust.

## Top-Level Structure

A minimal CI-TUI configuration has this structure:

```yaml
version: 2

docker:
  project_dir: .
  service: app

git:
  base_branch: main
  fallback_branch: HEAD~1

file_patterns: {}

checks: {}

# Optional: default max runtime for every check, its fix_command and pre-command (see `timeout` below)
# timeout: 15m

# Optional: TUI bell + desktop notification when a run finishes (default false)
# notify: true
```

**Quote anything that looks like a number, bool or null.** Every text field (names, commands, patterns, branches, services, paths, and each `env` value) takes only a YAML string, in `ci-tui.yaml` and `ci-tui.local.yaml` alike. Unquoted `8080`, `true`, `1.10` or `~` are a number, a bool or null to YAML, not text: write `PORT: "8080"`, `DEBUG: "true"`, `VERSION: "1.10"`, and `""` for an empty value. Quote look-alikes too (`"010"`, `"0o17"`, `"1e400"`, `"yes"`, `"on"`): YAML versions disagree on them (an editor checking against the [JSON Schema](#editor-autocomplete-json-schema) may read `010` / `1e400` as a number or `yes` / `on` as a bool and flag them). ci-tui itself loads `010`, `1e400`, `yes` and `on` unquoted as their text, and values with an explicit standard tag (`!!binary ...`, `!!timestamp ...`) as the text after the tag; a custom tag (`!foo x`) fails. An unquoted number, bool or null fails startup and `ci-tui validate` (exit 2) naming the key and line:

```
local.env.PORT: expected a string, found integer `8080`: quote the value as written at line 3 column 21
```

Optional fields (`fix_command`, `color`, a check's `service`) still take a null (`~`, empty, `!!null ""`) as unset; `"null"` / `"~"` quoted are text.

## Runner Mode

```yaml
# Optional: how checks execute (default: docker)
runner: local

# Settings for runner: local
local:
  # Shell for check commands (default: bash)
  shell: bash
  # Env vars for all local checks
  env:
    APP_ENV: testing
```

With `runner: local`, checks and pre-commands run directly on the host from the git repository root (so `{files}` paths resolve from any subdirectory); changed files are detected across the whole repo, repo-relative, even with the config in a subdirectory. The `docker` section becomes optional and is ignored, but if present it must still be a valid `docker` section. Per-check / pre-command `service` is rejected at load time in local mode. `local.env` applies to every mode (TUI, `--simple`, `--fix`); for its keys see [Environment Variable Keys](#environment-variable-keys). Use this when your toolchain runs natively. It gives up CI environment parity — prefer docker mode when your CI runs in containers.

## Docker Configuration

The `docker` section configures how CI-TUI interacts with Docker containers. Required in docker mode (the default); optional and ignored when `runner: local`, though if present it must still be valid (see [Runner Mode](#runner-mode)).

It has two modes, picked by `image`:

- **Compose mode** (no `image`): every check / pre-command / fix runs in a compose service — the check's `service`, else `docker.service`. CI-TUI asks Compose for the service's running container (`docker compose --project-directory <project_dir> ps --status running <service>`, first id; paused / restarting containers don't count) and `docker exec`s into it. One-off `docker compose run` containers are never used — neither another ci-tui's check container nor your own `docker compose run <service> bash` shell; without an `up` service container, checks run in fresh ones as below. Container names are never guessed, so `container_name:`, Compose v1 names and custom project names all work. When the service has no running container, the command runs in a fresh one of that service: `docker compose --project-directory <project_dir> run --rm -T --name ci-tui-<token>-<n> [-e 'K=V' ...] <service> <shell> -c '<cmd>'` (the service's own image, volumes and working_dir from the compose file). Like any `docker compose run`, this also starts the service's `depends_on` services, which stay running afterwards. Running containers are looked up once per service per run (TUI run, `--simple`, `--fix`); a container started or stopped mid-run is noticed on the next run. Compose itself honors `COMPOSE_FILE`, `COMPOSE_PROJECT_NAME` etc. from the environment.
- **Plain-image mode** (`image` set): every command runs in `docker run --rm --name ci-tui-<token>-<n> [-v <volume_mount>] [--user <user>] [-e 'K=V' ...] -w <work_dir> -- <image> <shell> -c '<cmd>'`; `volume_mount` (expanded), `work_dir` and `image` are each passed as one argument, never evaluated by a shell (`--`: an image is never read as a docker option). No compose calls; `project_dir` and `service` (in `docker` and per check / pre-command) are config errors (exit 2).

```yaml
# Compose mode
docker:
  # Required: directory for `docker compose --project-directory`
  project_dir: ./infrastructure

  # Optional: default compose service (default: "app")
  service: php

  # Required: shell inside the container ("/bin/sh" for Alpine images)
  shell: bash

  # Optional: Environment variables passed to all docker commands
  env:
    XDEBUG_MODE: "off"
    APP_ENV: "testing"
```

```yaml
# Plain-image mode
docker:
  image: php:8.2-cli
  # Optional: repo mount; supports environment variable expansion: ${VAR_NAME}
  volume_mount: "${HOST_PWD}:/app"
  # Optional: working directory inside the container (default: "/app")
  work_dir: /app
  # Optional: `docker run --user`; "host" = ci-tui's own uid:gid (default: image's user)
  user: host
  shell: bash
```

### Field Details

**`project_dir`** (required in compose mode)
- Path used for `docker compose --project-directory` (compose looks for its compose file there)
- Absolute, or relative to the directory checks run in
- Checked at startup (`docker compose config --services`): if it fails (no compose file there, a missing directory, a compose file compose rejects, compose not installed, ...) the run stops before any check (exit 3, with compose's error)
- Not allowed in plain-image mode

**`service`** (default: `"app"`, compose mode)
- Default compose service for checks / pre-commands / fixes without their own `service`
- Every service the selected checks (on-demand ones too) and their groups' pre-commands (not `host: true`) use must be defined in the compose file, else the run stops at startup (exit 3, naming the service). Services behind a compose profile count as defined
- Not allowed in plain-image mode

**`image`** (optional; switches to plain-image mode)
- Image every command runs in via `docker run`, passed as one argument
- Use for self-hosting CI-TUI without docker-compose

**`volume_mount`** (optional, plain-image mode only)
- Volume mount specification for `docker run`: `"source:destination"`
- Supports environment variable expansion: `${HOST_PWD}`, `${HOME}`, etc., done by CI-TUI (an unset variable expands to nothing). Only `${VAR}` is expanded: other shell syntax (`$VAR`, `${VAR:-x}`, `$(...)`, a leading `~`) stays literal
- Example: `"${HOST_PWD}:/build"` expands HOST_PWD to absolute path
- The expanded value reaches `docker run` as one `-v` argument, never evaluated by a shell: spaces and shell characters in a path (`/home/me/my repo`) are fine. Do not quote inside the value (`'"${HOST_PWD}":/app'`): the quotes would be part of the path
- An unset or empty `${VAR}` that leaves a mount section (source, destination or options) empty stops the run at startup (exit 3, naming the variable, e.g. run `HOST_PWD=$PWD ci-tui` for `"${HOST_PWD}:/app"`): `docker run` would reject the empty section and fail every check. A blank variable next to other text (`"/app${OPTS}"`) is fine. A section left empty by a value holding a `:` (`/src::ro`) stops the run too, naming the expanded mount
- A `${VAR}` whose value is not valid UTF-8 also stops the run at startup (exit 3, naming the variable), even when nothing would run yet: CI-TUI could not pass the path to `docker run` unchanged
- A mount without a host source (a lone `/app`) gets a startup warning: docker mounts an empty volume there, not the project dir
- Cached passes are keyed on the expanded mount: a different `${HOST_PWD}` runs the checks again
- In compose mode the compose file supplies volumes: setting it is a config error

**`work_dir`** (optional, default: `"/app"`, plain-image mode only)
- Working directory inside the container where commands execute, passed as one argument (no shell expansion)
- In compose mode the service's `working_dir` applies: setting it is a config error

**`user`** (optional, default: the image's user, plain-image mode only)
- `docker run --user` value: `name`, `uid`, `uid:gid`, ...
- `host`: uid:gid of the ci-tui process, so files checks write into the mounted repo (caches, `cargo fmt`, fixes) are owned by the same user as ci-tui instead of the image's (often root)
- In compose mode the service's `user:` applies: setting it is a config error

**`shell`** (required)
- Shell inside the container that runs each command (`<shell> -c '<cmd>'`)

**`env`** (optional)
- Key-value pairs of environment variables; values are strings: quote numbers, bools and empty values (`"8080"`, `"true"`, `"1.10"`, `""`)
- Passed to all `docker exec` / `docker compose run` / `docker run` commands
- Individual checks can add additional env vars
- Keys: see [Environment Variable Keys](#environment-variable-keys)

## Environment Variable Keys

Every `env` map (`docker.env`, `local.env`, check and pre-command `env`, and those in `ci-tui.local.yaml`) accepts any non-empty key without `=` or a NUL character, with any string value without a NUL character, whatever the `runner`; a key given twice is rejected too, also as `1` and `"1"` (the same env key). Anything else fails the load (exit 2), naming the file, where the map is (e.g. ``checks.<group>.checks.<id>: `env` ``, with the line) and the key. Keys need not be shell identifiers: `A.B`, `A-B`, `1A`, `-A` or `A B` are passed to the command as written. Each `KEY=value` is single-quoted as a whole (`env -- 'K=V' <shell> -c ...` locally, `exec env -- 'K=V' <host sh> -c ...` for docker-mode `host: true` pre-commands, `docker ... -e 'K=V' ...`), so no key or value can inject shell syntax.

Whether a non-identifier key reaches the tool depends on the shell that runs the command (`local.shell` / `docker.shell`; for a docker-mode `host: true` pre-command always the host's `sh`, whatever `docker.shell`): bash and Alpine's busybox `ash` keep such variables, but dash (`/bin/sh` on Debian / Ubuntu) and some busybox builds drop them before running the command. With such a shell, those keys never reach the tool: use bash or a key that is an identifier (for a host pre-command where `sh` is dash, only an identifier key works).

## Git Configuration

The `git` section controls change detection.

```yaml
git:
  # Primary branch to compare against for detecting changes
  base_branch: development

  # Fallback if base_branch remote doesn't exist
  fallback_branch: HEAD~1
```

CI-TUI detects changed files by comparing the working tree against the base branch. It tries:
1. `origin/{base_branch}` (e.g., origin/development)
2. `{base_branch}` (local branch)
3. `{fallback_branch}` (e.g., HEAD~1 for last commit)

A candidate is skipped only if it does not exist. Once a ref resolves, git failures stop the run (exit 3) instead of trying the next one, including when the ref has no merge base with `HEAD`. Shallow clones therefore need enough history to reach the merge base, e.g. `fetch-depth: 0` in `actions/checkout`, or bypass git with `--files`.

**Use cases:**
- Feature branch workflow: `base_branch: main`, `fallback_branch: HEAD~1`
- Multiple environments: `base_branch: development`, `fallback_branch: staging`
- Local testing: Use `HEAD~1` to check only recent commit

## File Patterns

The `file_patterns` section defines named regex patterns for matching files. These patterns are referenced by check triggers and test discovery rules.

```yaml
file_patterns:
  # Simple pattern
  php:
    pattern: '\.php$'

  # Pattern with UI color
  php_src:
    pattern: '^src/.*\.php$'
    color: blue

  php_tests:
    pattern: '^tests/.*\.php$'
    color: green

  blade:
    pattern: '\.blade\.php$'
    color: magenta
```

**Pattern syntax:** Standard regex (Rust regex crate)

**Color support:** Optional `color` field affects UI display. Supported colors:
- `blue`, `green`, `yellow`, `red`, `magenta`, `cyan`, `white`

**Purpose:** File patterns serve two functions:
1. **Check triggers:** Determine which checks run when files change
2. **UI highlighting:** Color-code changed files in the interface

## Untracked Files

Change detection includes untracked files (new files not yet `git add`ed), excluding anything matching `.gitignore`. This matches the mental model "files I changed locally" — a brand-new source file is checked the moment it lands on disk. If a path needs to be excluded beyond `.gitignore`, add it to `ignore_patterns` below.

Submodules and nested git repos never reach the changed files (default mode and `--staged`): git lists a submodule pointer bump, a dirty submodule or a nested repo as one directory entry, which is dropped (by its gitlink index entry; any other directory git lists, e.g. a tracked file replaced by one, is a deletion). Their files belong to the other repo's CI.

## Ignore Patterns

The `ignore_patterns` section excludes files from change detection.

```yaml
ignore_patterns:
  - '\.md$'                    # Markdown files
  - '^vendor/'                 # Vendor directory
  - '^node_modules/'           # Node modules
  - '^storage/'                # Laravel storage
  - '\.log$'                   # Log files
```

**Pattern syntax:** Standard regex

**Use cases:**
- Exclude dependencies (`vendor/`, `node_modules/`)
- Ignore generated files (`storage/`, `cache/`, `build/`)
- Skip documentation when it doesn't affect checks

## Checks Configuration

The `checks` section defines execution groups and their checks. Groups execute sequentially in YAML key order. Within a group, checks can run in parallel.

```yaml
checks:
  # Group 1: Fast linting (parallel)
  lint:
    name: Code Linting
    parallel: true
    stop_on_failure: false
    checks:
      php-syntax:
        name: PHP Syntax Check
        command: php -l {files}
        triggers:
          file_pattern: php

      php-cs-fixer:
        name: PHP CS Fixer
        command: vendor/bin/php-cs-fixer fix --dry-run --diff {files}
        fix_command: vendor/bin/php-cs-fixer fix {files}
        triggers:
          file_pattern: php

  # Group 2: Tests (sequential, after lint)
  tests:
    name: Test Suite
    parallel: false
    pre_commands:
      - name: Migrate database
        command: php artisan migrate --env=testing
        service: php
    checks:
      phpunit:
        name: PHPUnit
        command: vendor/bin/phpunit {files}
        service: php
        on_demand: false
        triggers:
          file_pattern: php_tests
          test_discovery:
            source_pattern: php_src
            strategies:
              - type: path_mapping
                rules:
                  - source: "src/{path}.php"
                    tests:
                      - "tests/Unit/{path}Test.php"
                      - "tests/Feature/{path}Test.php"
      mutation:
        name: Mutation tests
        command: vendor/bin/infection --only-covered
        service: php
        allow_failure: true  # informational: a failure is a warning, not a failed run
```

### Group Options

**`name`** (optional)
- Display name for the group
- Falls back to YAML key if not provided

**`parallel`** (default: `false`)
- If `true`, checks in this group run concurrently
- If `false`, checks run sequentially

**`stop_on_failure`** (default: `false`)
- If `true`, a check of this group that ran and failed (non-zero exit or timeout) stops the run once the group finishes: later groups don't run
- The group itself finishes: its other checks (sequential, or running / queued in a `parallel` group) still run and report real results
- Doesn't stop: a failure of an `allow_failure: true` check (a warning), a cancelled check, checks a failed pre-command kept from running (`on_failure: skip_group`; `abort` stops the run on its own)
- Later groups' checks fail as not run (red `⊘`) with the reason (``Not run: run stopped by failed check `<id>` of group `<group>` (stop_on_failure)``), their `pre_commands` are skipped, on-demand checks stay on-demand; exit code 1
- TUI, `--simple` (every `--format`) and `--fix` verification; the TUI footer says ``Check `<id>` (<group>) failed: run stopped``
- Full runs only (initial run, `R`): a single run (`r`, `t`, `--watch` re-runs, `x` / `X` verification) never stops other groups
- Useful for critical validation that blocks further checks

**`pre_commands`** (optional)
- List of commands to run before checks in this group
- See [Pre-Commands](#pre-commands) section

**`checks`** (required)
- Map of check definitions (YAML key is check ID)

### Check Options

**`name`** (required)
- Display name in UI

**`command`** (required)
- Shell command to execute
- Supports `{files}` placeholder (see below)

**`service`** (optional, compose mode only)
- Compose service to run this check (and its fix) in
- Overrides `docker.service`
- Config error in plain-image mode (`docker.image`) and with `runner: local`

**`fix_command`** (optional)
- Command that automatically fixes issues
- Runs when CI-TUI is invoked with `--fix` flag (or `x` / `X` in the TUI); the check is then re-run to verify the fix unless `--no-verify`
- Typically used for formatters and auto-fixable linters

**`triggers`** (optional)
- Defines when this check runs (see [Triggers](#triggers-configuration))
- If omitted, check always runs

**`on_demand`** (default: `false`)
- If `true`, the check never runs automatically, whatever its `triggers` match (or with none): it waits for the `t` key in the TUI and never runs in `--simple` or as a `--watch` re-run
- `t` runs the full command, with `{files}` expanded to nothing, even when the triggers matched files or discovered tests (`--list` still shows those matches)
- On-demand runs are never cached (no concrete files to key them on)
- A check with an empty `triggers: {}` block still never shows up
- `--fix` (CLI) still runs its `fix_command` on the matched files, then reports it `not verified (on-demand)`
- In the TUI, `x` after a `t` run applies `fix_command` with `{files}` empty, like the command it fixes; its verification re-runs the full command
- Useful for expensive checks you want one keypress away but out of your fast loop

**`allow_failure`** (default: `false`)
- If `true`, a failure or timeout of this check's command is a **warning**: it doesn't fail the run, and the exit code stays `0` if nothing else failed
- Only when the command ran: a check that never ran (a group pre-command failure kept it from running, its task crashed, its `--fix` verification never reported) is a real failure
- Shown with a yellow `⚠` (TUI list, `⚠ FAILED (allowed)` / `⚠ TIMED OUT (allowed)` in the output panel, `⚠ <id> ... allowed failure` in `--simple`, `⚠ <id> still failing (allowed)` in `--fix`) and counted apart: `3/4 passed, 1 warning in 12s`
- Still a failure for the TUI's `f` filter, `n` / `N` and `x` / `X`; never cached as a pass. At run end the TUI jumps to the first real failure, to an allowed one only when nothing else failed
- Reports: JSON `checks[].allow_failure` and `summary.warnings` (not in `summary.failed`); JUnit `<skipped message="allowed failure: failed">` (counted as skipped); GitHub Actions `::warning` instead of `::error`
- `--fix`: a failing verification re-run of it doesn't fail the run (a failing fix command still does); the summary turns yellow with `N warning(s)`
- A check a failed group pre-command keeps from running still fails the run (exit `1`)
- For informational or flaky checks (mutation tests, audits)

**`env`** (optional)
- Additional environment variables for this check (string values: quote `"8080"`, `"true"`, `""`)
- Merged over `docker.env` / `local.env` (the check's value wins per key)
- Also set for the check's `fix_command` (`--fix`, `x` / `X` in the TUI)
- Keys: see [Environment Variable Keys](#environment-variable-keys)

**`timeout`** (optional)
- Max runtime as `<n>s`, `<n>m` or `<n>h` (e.g. `30s`, `10m`, `1h`); must be > 0
- On expiry the check process is killed and reported as **timed out** (counts as a failure); what it printed until then is kept (stdout, and stderr with `timed out after <d>` as its last line)
- Falls back to the top-level `timeout:`; if neither is set the check runs unbounded
- Also bounds the check's `fix_command` (`--fix`, `x` / `X` in the TUI): a fix that runs out of time is a failed fix, cleaned up like a check (see below, including the `docker exec` limitation: the fix may keep editing files inside the container, so `--fix` then stops, see [Fix Mode](#fix-mode))
- The command's whole local process tree is killed (it runs in its own process group), and a `docker compose run` / `docker run` container (started with a unique `--name ci-tui-<token>-<n>`, `<token>` random per ci-tui process) gets `docker kill`. The same cleanup applies to cancel (`s`), quit, Ctrl-C and rerun
- Limitation: with `docker exec` (container already running) only the local client is killed; the command keeps running inside the container until it exits

**`error_pattern`** (optional)
- Regex marking error lines in this check's output (e.g. `'^E\d+|FAILED'`)
- In the TUI, a failed check's matching lines are highlighted and selecting it (or it failing while selected) scrolls to the first match (follow off); with no match it opens as usual, at the top of its output
- Only the command's output (stdout + stderr) is scanned, not ci-tui's header or `── stderr ──` separator
- Default (case-sensitive): `error:` / `Error:` / `error[E0308]:`, whole-word `ERROR`, `FAIL`, `FAILED`, `panicked`, `Traceback`, and `*Exception` followed by `:`, a space or end of line — paths like `src/Error.php` or counts like `0 error(s)` don't match
- Invalid regex is rejected at config load

### The `{files}` Placeholder

Commands can use `{files}` placeholder, which expands to space-separated list of changed files:

```yaml
command: php-cs-fixer fix --dry-run {files}
# Expands to: php-cs-fixer fix --dry-run src/Foo.php src/Bar.php
```

Paths (and the `file_patterns` / test discovery rules matching them) are relative to the directory checks run from:

- Docker mode: the project dir (the config's directory, or the cwd with `--config`). Only changed files under it are detected: with `svc/ci-tui.yaml`, a change to `svc/src/Foo.php` is `src/Foo.php`, and a change outside `svc/` is not listed (it could not resolve in a container whose WORKDIR is the project dir).
- `runner: local`: the git repository root. Changed files of the whole repo, repo-relative (`svc/src/Foo.php`), wherever the config sits.

`--files` paths are given relative to the cwd (or absolute) and rewritten relative to that directory, normalised (`.` dropped, `..` resolved as the OS does, i.e. after a symlinked directory it is the parent of the link target; a path through a symlinked directory resolved): from `tools/`, `--files ../src/a.rs` is `src/a.rs`. A path outside it is dropped with a warning (docker mode: also an absolute container path such as `/app/src/a.rs`; give it relative instead), a missing one kept with a warning (see [Manual File Selection](#manual-file-selection)).

**Auto-skip behavior:** If a command contains `{files}` but no files match the trigger pattern, CI-TUI automatically skips the check to prevent accidentally running against entire codebase.

**Deleted files.** Paths deleted on the branch, in the working tree or in the index (anything git lists as changed that no longer exists on disk, or is a directory now: a tracked file replaced by one; a dangling symlink still exists; a path a sparse checkout leaves off disk is a change, not a deletion) fire the triggers they match, but never go into `{files}`: a check whose only matches are deletions runs its full command if it has no `{files}`, else it is skipped (as when `files_filter` drops every match); with other matching files it runs on those only. A deleted `test_discovery` source discovers tests like an existing one. Deletions count for the result cache (deleting a matched file re-runs a cached check; a check only deletions triggered is never cached unless test discovery gives it an existing test to key on), are listed under `Deleted files` in `--list` (each check's reason names its deleted matches), counted as `N files changed, M deleted` in `--simple` / `--fix` headers, `deleted_files` in the JSON report, and shown dimmed with a `−` marker in the TUI files panel (title `Files (N, M deleted)`). `ignore_patterns` apply to them too. `--files` paths are never treated as deletions (a missing one is kept as given). The old path of a rename is a deletion too (git's rename detection is turned off for listing, whatever `diff.renames` says), and so is a removed submodule or nested-repo gitlink: its path fires the triggers that match it.

**Manual override:** Skipped checks remain visible in UI and can be manually triggered with 't' key.

## Triggers Configuration

Triggers determine when a check runs based on file changes.

```yaml
triggers:
  # Simple: run when any PHP file changes
  file_pattern: php

# Or with test discovery
triggers:
  # Run when PHP test files change
  file_pattern: php_tests
  # Also discover tests when source files change
  test_discovery:
    source_pattern: php_src
    strategies:
      - type: path_mapping
        rules:
          - source: "src/{path}.php"
            tests: ["tests/Unit/{path}Test.php"]
```

### Fields

**`file_pattern`** (optional)
- References a key from `file_patterns` section
- Check runs when any file matching this pattern changes

**`test_discovery`** (optional)
- Advanced test discovery configuration
- See [Test Discovery](#test-discovery) section

**`files_filter`** (optional)
- Inline regex (not a `file_patterns` key) every path in `{files}` must match
- Applies to both `file_pattern` matches and discovered tests; non-matching paths are dropped
- If every path is dropped, the trigger still fired: the check is skipped or runs its full command per [Handling No Tests Found](#handling-no-tests-found) (an `on_demand` check waits for `t` either way)
- Also filters `{files}` of `fix_command` (TUI and `--fix`)
- Dropped paths still count for the result cache: editing only a fixture re-runs the check
- Deleted paths are not filtered: they never reach `{files}` anyway, and fire the trigger like dropped ones (see [Deleted files](#the-files-placeholder))
- `--list` shows the dropped paths as a `files_filter` reason
- Needs `file_pattern` or `test_discovery`; invalid regex or `files_filter` alone fails config load (exit 2)

**Pitfall: fixtures under `tests/`.** A pattern like `tools/linter/tests/.*\.php$` also matches fixture files (e.g. `tools/linter/tests/Rule/Fixtures/FooRule/valid_case.php`), and a `grep_search` for the class name finds them too. Test runners such as phpunit fail when given non-test files. Keep only test files with `files_filter`:

```yaml
triggers:
  file_pattern: linter_tests          # tools/linter/tests/.*\.php$
  files_filter: 'Test\.php$'          # phpunit gets only *Test.php
```

Changing only a fixture then leaves nothing for `{files}`: checks without `{files}` run their full command, others are skipped (`on_demand` checks wait for `t` either way). To run the test that uses the fixture, add a `grep_search` strategy whose `source_pattern` matches fixtures (e.g. pattern `{filename}`, if the test references the fixture by name).

## Test Discovery

Test discovery automatically finds related test files when source code changes. This enables running only relevant tests instead of the full suite.

```yaml
triggers:
  file_pattern: php_tests
  test_discovery:
    source_pattern: php_src
    strategies:
      - type: path_mapping
        rules:
          - source: "src/Services/{path}.php"
            tests:
              - "tests/Unit/Services/{path}Test.php"
              - "tests/Feature/Services/{path}Test.php"

      - type: grep_search
        search_dirs:
          - tests/Unit
          - tests/Feature
        pattern: 'class.*{basename}Test'
```

### Configuration Fields

**`source_pattern`** (required)
- References a file_pattern key
- When files matching this pattern change, CI-TUI discovers related tests

**`strategies`** (required)
- List of discovery strategies (tried in order)
- Multiple strategies can be combined

### Strategy: path_mapping

Maps source file paths to test file paths using path templates.

```yaml
- type: path_mapping
  rules:
    - source: "src/{path}.php"
      tests:
        - "tests/Unit/{path}Test.php"
        - "tests/Feature/{path}Test.php"
```

**How it works:**
1. Match changed file against `source` pattern
2. Extract the `{path}` portion
3. Expand `{path}` in each `tests` template
4. Check if resulting test files exist

**Example:**
- Changed file: `src/Services/UserService.php`
- Extracted path: `Services/UserService`
- Test candidates:
  - `tests/Unit/Services/UserServiceTest.php`
  - `tests/Feature/Services/UserServiceTest.php`
- Result: Only existing files are added to check

**Multiple rules:** All rules are checked. Every rule whose `source` pattern matches contributes its existing test files; results are unioned (duplicates removed).

### Strategy: grep_search

Searches test files for content matching a pattern. Useful when test structure doesn't mirror source structure.

```yaml
- type: grep_search
  search_dirs:
    - tests/Unit
    - tests/Feature
  pattern: 'class\s+\w*{basename}Test'
```

**How it works:**
1. Extract placeholders from changed file
2. Expand placeholders in `pattern` (values are inserted literally, see below)
3. Search `search_dirs` recursively for files with a line matching the pattern
4. Return matching test files

The search runs inside ci-tui (no `grep` process) and walks each search dir like `grep -r`: hidden files are included, `.gitignore` is not honoured, symlinks are not followed, and only regular files are read (binary files that match are listed too). A search dir that does not exist is skipped; one that is not a directory or cannot be opened adds a warning. Files are read in chunks, so a large file does not have to fit in memory. A single line is matched whole, up to 8 MiB: a file with a longer line (minified or binary) is not searched and adds a warning. An unreadable file or directory adds a warning. A search dir that takes longer than 30 seconds (a huge tree, a hung network mount) is abandoned with a warning. In both cases the tests found so far are kept.

**Available placeholders:**
- `{basename}` - Filename without extension (e.g., `UserService` from `UserService.php`)
- `{filename}` - Full filename (e.g., `UserService.php`)
- `{extension}` - File extension (e.g., `php`)
- `{dirname}` - Parent directory name (e.g., `Services`)
- `{path}` - Relative path without extension (e.g., `src/Services/UserService`)

**Example:**
- Changed file: `src/Services/UserService.php`
- Pattern: `class\s+\w*{basename}Test`
- Expanded: `class\s+\w*(?-x:UserService)Test` (the value as a literal group, see below)
- Finds: `tests/Feature/UserManagementTest.php` containing `class UserManagementUserServiceTest`

**Pattern syntax:** [Rust `regex` crate](https://docs.rs/regex/latest/regex/#syntax) syntax, not grep basic regex: `+`, `?`, `|`, `( )` and `{n}` are operators, and `\(` / `\|` match a literal `(` / `|`. Matching is per line: each line is matched on its own, so `^` / `$` (also with multi-line turned off by `(?-m)`) and `\A` / `\z` match at the start and end of each line, and a match never spans a line break. The pattern matches anywhere in the line unless you anchor it.

**Placeholder values are literal.** Each value is regex-escaped and inserted as a group, `(?-x:<escaped value>)`, so special characters in file names match only themselves: `pages/[id].tsx` gives `{basename}` = `(?-x:\[id\])`, not a character class. The same holds for `.`, `+` (`+page.svelte`), `$` (`$id.tsx`) and `( )` (`(group)/`). Because the value is a group, a quantifier after a placeholder applies to the whole value: `use {basename}?;` matches `use Foo;` and `use ;`, never `use Fo;`. An empty value (`{extension}` of `Makefile`) is an empty group, so the pattern still works. Spaces in a value count even in verbose mode `(?x)`. Only the five names above are placeholders; any other `{...}` is regex syntax. A placeholder must stand where a regex atom can: inside a character class (`[{basename}]`) the value would only add characters to the class, so ci-tui rejects it at load. A placeholder inside an `(?x)` comment is left as written.

**Invalid patterns fail at load.** ci-tui checks the syntax of each pattern when it loads the config, with every placeholder standing for a value. Because each value is a literal group, a pattern that passes parses for every file. An invalid pattern stops the run with exit code 2 before anything runs (`ci-tui validate` reports it too), naming the check and the pattern:

```
checks.tests.checks.unit.triggers.test_discovery.strategies[1].pattern: invalid regex 'class (Foo|{basename}Test': unclosed group
```

The compiled size depends on the values, so it is checked per run: a pattern that grows past the regex size limit for one file (a long `{path}`, a large repetition of a placeholder) is dropped with a warning naming the file, and the other files and strategies still find their tests.

### Combining Strategies

Strategies are tried in order. All matching tests from all strategies are combined:

```yaml
strategies:
  # First try direct path mapping
  - type: path_mapping
    rules:
      - source: "src/{path}.php"
        tests: ["tests/Unit/{path}Test.php"]

  # Then search for indirect references
  - type: grep_search
    search_dirs: [tests/Integration]
    pattern: 'use\s+.*{basename};'
```

This finds both:
1. Direct test files following naming convention
2. Integration tests that import the changed class

### Handling No Tests Found

When test discovery finds no related tests (and no `file_pattern` match runs the check):
- If the command has no `{files}`: the full command runs
- If the command uses `{files}`: the check is skipped but visible in the UI
- An `on_demand: true` check waits for the `t` key whether or not tests were found; `t` runs the full command (`{files}` empty)

## Test Discovery Limitations

Test discovery is a **heuristic**, not a dependency analysis. Know what it can and cannot catch:

**No transitive coverage.** `path_mapping` finds the test for the file you touched — not the tests of that file's *callers*. Editing a shared helper runs `HelperTest`, but not the tests of the twenty classes that use the helper. If those break, local runs stay green and full CI catches it.

**`grep_search` is a content regex.** It finds tests that literally mention the changed file's name (via `{basename}` etc.). It misses tests that exercise your code through an interface, a factory, or a DI container without naming the concrete class — and it can over-match on common names (a file called `Client.php` will pull in every test mentioning "Client").

**Renames and deletions.** A deleted source file (also the old path of a rename) still discovers tests: its mapped test path or grep matches, if they still exist, run. A renamed file's old tests are discovered only through its old path.

**What this means in practice:**

- Treat a green ci-tui run as a *fast pre-push signal*, not a replacement for full CI on the branch.
- Add a full-suite check with `on_demand: true` as a safety net — it stays out of your fast loop but is one `t` keypress away:

```yaml
checks:
  tests:
    checks:
      unit-related:
        name: Related Unit Tests
        command: vendor/bin/phpunit {files}
        triggers:
          test_discovery:
            source_pattern: php
            strategies:
              - type: path_mapping
                rules:
                  - source: "src/{path}.php"
                    tests: ["tests/{path}Test.php"]
      unit-full:
        name: Full Unit Suite (on demand)
        command: vendor/bin/phpunit
        on_demand: true
        triggers:
          file_pattern: php
```

- Prefer `path_mapping` over `grep_search` where your project's layout allows it — it is precise and cheap. Use `grep_search` as the fallback strategy, ordered second.

## Pre-Commands

Pre-commands run before checks in a group. Useful for setup tasks like database initialization. They (and their `on_failure`) apply in the TUI, `--simple` / `--format` and `--fix` verification.

```yaml
checks:
  tests:
    name: Test Suite
    pre_commands:
      - name: Migrate test database
        command: php artisan migrate --env=testing
        service: php
        env:
          DB_CONNECTION: testing

      - name: Seed database
        command: php artisan db:seed --class=TestSeeder
        service: php
        on_failure: skip_group   # skip only this group's tests

      - name: Ensure local cache dir
        command: mkdir -p .cache/tests
        host: true
        on_failure: continue     # nice to have
    checks:
      # ... test checks
```

### Pre-Command Fields

**`name`** (required)
- Display name for the command

**`command`** (required)
- Shell command to execute

**`service`** (optional, compose mode only)
- Compose service to run in
- Falls back to `docker.service`
- Config error in plain-image mode (`docker.image`) and with `runner: local`

**`host`** (default: `false`)
- If `true`, runs the command directly on the host machine via `sh -c` instead of in Docker, with `docker.env` and the pre-command's own `env` on top (`exec env -- 'K=V' ... "$(command -v sh)" -c '<command>'`, so every command of `a && b` sees them; `sh` is found with ci-tui's `PATH`, so a container `PATH` in `docker.env` still starts it, and the script sees that `PATH`)
- When `true`, `service` is ignored
- No effect with `runner: local` (every command already runs on the host, with `local.shell` and `local.env`); the load warns about it (stderr, also from `validate`; in-app in the TUI), naming the pre-command (`` `<group>.pre_commands[<i>]` ``)

**`env`** (optional)
- Additional environment variables (string values: quote `"8080"`, `"true"`, `""`)
- Merged over `docker.env` / `local.env` (the pre-command's value wins per key)
- Keys: see [Environment Variable Keys](#environment-variable-keys)

**`timeout`** (optional)
- Same format and fallback as the check `timeout`
- Expiry counts as a pre-command failure (handled per `on_failure`); it is cleaned up like a timed-out check (same `docker exec` limitation: it may keep running inside the container). What it printed until then is kept (stdout lines, then stderr lines, an unfinished last line too, capped by `max_output_lines`), with `timed out after <d>` as its last line

**`on_failure`** (default: `abort`)
- What a failure (non-zero exit or timeout) of this pre-command does:
  - `abort`: the group's remaining pre-commands and checks don't run, nor do later groups
  - `skip_group`: the group's remaining pre-commands and checks don't run; later groups run normally
  - `continue`: the failure is ignored; the next pre-commands and the group's checks run as if it passed
- Any other value is a config error (exit `2`)

### Execution

Pre-commands run sequentially before any checks in the group:
1. Pre-commands execute in order (a group whose checks are all on-demand runs none; in `--simple` neither does one whose checks are all cached)
2. A failing one acts per its `on_failure`: `abort` / `skip_group` stop the group (`abort` the run too), `continue` goes on
3. Then checks execute according to group's parallel setting

Checks a failed pre-command kept from running fail without running, their output saying why: ``Not run: pre-command `migrate` of group `tests` failed``, or for later groups after an `abort`, ``Not run: run aborted by failed pre-command `migrate` of group `tests` ``. They count as failed (also with `allow_failure`); on-demand checks stay on-demand. In the TUI, blocked checks show a red `⊘` (`⊘ NOT RUN` in the output panel, apart from a failure's `✗`), pre-commands not run a grey `⊘` with the same reason, and the footer says ``Pre-command `migrate` (tests) failed: group skipped`` / `: run aborted`. An ignored (`continue`) failure shows a yellow `⚠` (`FAILED (ignored: on_failure: continue)`), keeps its group unfolded and shows under the `f` filter, but doesn't fail the run (not counted as a warning, and the run-end jump passes it by). `--simple` and `--fix` print a failed pre-command as `✗ pre-command X failed` (an ignored one as a yellow `⚠ pre-command X failed (ignored: on_failure: continue)`) with its output, and pre-commands not run as `⊘ pre-command X skipped (reason)`, under the group header (`--simple` prints the blocked checks as `⊘ <id> not run`); with a `--format json|junit` report on stdout these lines go to stderr (the report lists the blocked checks with the reason, not the pre-commands). A single run (`r`, `t`, `a`, `x` / `X` verification, `--watch`) that runs its group's pre-commands first follows the same rules: a blocking failure fails just that check (``Not run: pre-command ... failed``, footer `: check not run`); after an ignored one the group's setup counts as done.

## Execution Modes

CI-TUI supports three execution modes, plus a `--files` option to bypass git detection:

### Normal Mode (default)

```bash
ci-tui --config ci-tui.yaml
```

Full TUI interface with:
- Real-time check execution
- Interactive output viewing
- Hotkeys for filtering, retrying, cancelling (`s`), expanding output
- Color-coded file display

End-of-run notification: `notify: true` (top-level config key) or `--notify` rings the terminal bell and sends an OSC 9 desktop notification with the run summary (e.g. `ci-tui: ✗ 12/13 passed, 1 failed in 1m 5s`) when a full run finishes — the initial run, `R` and `a`; single-check reruns (`r`, `t`) and fixes don't notify. Terminals without OSC 9 support ignore it. Inside tmux or GNU screen the notification is sent through DCS passthrough (tmux needs `set -g allow-passthrough on`). It waits while `$PAGER` / `$EDITOR` is open, and while a single rerun, fix or `R` refresh started during the run is still going. Toggling `notify` doesn't invalidate cached results.

`--exit-on-finish` quits the TUI when the run finishes (after the notification, if enabled) and exits `0` if all run checks passed, `1` if any check failed (checks a failed group pre-command kept from running included). Not with `--simple`, `--list` or `--fix`.

### Simple Mode

```bash
ci-tui --config ci-tui.yaml --simple
```

Non-interactive mode for CI pipelines:
- Plain text output
- No TUI, suitable for CI logs
- Runs each group's `pre_commands` before its checks (see [Pre-Commands](#pre-commands)): failed / skipped ones print under the group header, passing ones print nothing
- Exit code 0 if all checks pass, 1 if any fail (also when a failed pre-command kept one from running)
- Useful in GitHub Actions, GitLab CI, etc.

### Fix Mode

```bash
ci-tui --config ci-tui.yaml --fix
```

Runs `fix_command` entries, verifying each fix:
- Executes auto-fixers (formatters, auto-fixable linters), with the check's `service`, `env` and `timeout` (as `x` / `X` in the TUI)
- Skips checks without fix_command
- A fix that fails prints `✗ <id> failed <duration>` and then its stdout and stderr in the box of a failed `--simple` check (`Fix command '<id>' failed with no output` when it printed nothing); one that runs out of `timeout` prints `✗ <id> timed out <duration>` with what it printed until then and `timed out after <d>`, and is a failed fix. When that fix ran as `docker exec` (compose mode, service container running) it may still be editing files inside the container: `--fix` prints a `⚠` warning, reports every remaining fix (later groups too) as `⊘ <id> not run`, skips the verification and exits `1`. In the TUI, `X` shows the last 5 lines of each stream of a failed or timed-out fix
- Useful before committing to auto-format code
- Once all fixes ran, re-runs the checks whose fix passed (so a later fix cannot undo an earlier verification) and prints `verified` or `still failing` with the check's output. Only checks the run would select are re-run; on-demand / skipped ones print `not verified`. Re-runs go like a normal run: group order, `pre_commands` once per group, `parallel` / `max_parallel`; a failing pre-command acts per its `on_failure` and the re-runs it kept from running count as failed
- Summary lists fixes and verifications; exit `1` if a fix or a verification failed, else `0`
- `--no-verify` skips the re-runs (fix commands only). It also applies to `x` / `X` in the TUI, which otherwise re-run each check whose fix passed, one at a time and without `r`'s git refresh (output streams, `s` cancels). Not with `--list`

**Workflow:**
```bash
# Auto-fix issues
ci-tui --config ci-tui.yaml --fix

# Validate all checks pass
ci-tui --config ci-tui.yaml --simple
```

### Manual File Selection

```bash
ci-tui --config ci-tui.yaml --files src/foo.rs src/bar.rs
```

Bypass git change detection and run checks on specific files:
- Useful when you want to check files regardless of git state
- Paths are relative to the cwd (or absolute), rewritten relative to the directory checks run from (docker: the project dir, local: the repo root): `.` dropped, `..` resolved as the OS does (`tools/gen/../x.rs` with `tools/gen` a symlink is `x.rs` next to the link target), a path through a symlinked directory (or naming the directory itself) resolved, duplicates listed once
- A path outside that directory (or naming the directory itself) is dropped with a warning (`ignoring --files path outside the project: <path>`); a missing one is kept with a warning (`--files path does not exist: <path>`), e.g. a path that only exists in the container
- No path inside that directory: exit 2 (`no --files path is inside the project (<dir>)`), in every mode
- Warnings go to stderr in `--simple`, `--fix` and `--list`, the TUI shows them in-app
- Ignore patterns still apply, to the rewritten paths (dropping every path this way is not an error)
- Can be combined with `--simple`, `--fix` or `--list`

### Staged Files Only

```bash
ci-tui --config ci-tui.yaml --staged --simple   # e.g. in .git/hooks/pre-commit
```

Checks only files staged in the git index (`git diff --cached`):
- Every change type: incl. file ↔ symlink type changes and unmerged paths; a staged path missing on disk (staged `git rm`, or staged then deleted) is a deletion (fires triggers, never in `{files}`), a `git rm --cached` file still on disk a change
- No base-branch diff, unstaged changes, or untracked files
- Ignore patterns still apply
- Headers show `vs --staged (git index)`; TUI refresh (`r` / `R`) re-reads the index
- Can be combined with `--simple` or `--list`; not with `--files`, `--base` or `--fix` (fixes edit the working tree but are never re-staged, so the commit would keep the unfixed content)
- Checks run against the working tree, so unstaged edits in a partially staged file are still seen

### Subset: `--only` / `--group`

```bash
ci-tui --config ci-tui.yaml --only phpstan,phpunit   # check ids (keys under a group's `checks`)
ci-tui --config ci-tui.yaml --group fast --simple    # group ids (keys under `checks`)
```

Restricts the run to a subset of checks for fast iteration:
- Both flags take a comma-separated list and can be repeated; together they intersect (a check must match both). Spaces around ids and empty items are ignored (`--only ""` = no filter)
- Filters only: triggers still apply, so a selected check with no matching changed file stays skipped / on-demand
- Groups left without checks are dropped, including their `pre_commands`
- Unknown ids exit `2` with the valid ids listed (both flags reported at once); filters that select nothing exit `2` naming each `--only` check's groups
- `--simple`, `--fix` and `--list` print `Filtered: --only … --group …` to stderr and the TUI shows it in its header, so a green run can't hide excluded checks
- Works in the TUI (incl. refresh), `--simple`, `--fix` and `--list`; cannot be combined with a subcommand

### List / Dry Run

```bash
ci-tui --config ci-tui.yaml --list      # alias: --dry-run
```

Prints the base ref used (or that `--files` bypassed git / `--staged` read the git index), the changed files after `ignore_patterns`, and every configured check grouped in config order as `run` / `on-demand` / `skipped` with its reason (matched `file_pattern` files, discovered tests, paths dropped by `files_filter`, or no match; an `on_demand: true` check adds `on_demand: manual trigger only`). Nothing executes — no checks, pre-commands, or docker commands. Works with `--files`, `--base` and `--staged`; cannot be combined with `--simple`, `--fix`, or a subcommand.

## Best Practices

### Start Simple

Begin with basic file pattern triggers:

```yaml
checks:
  lint:
    parallel: true
    checks:
      phpstan:
        name: PHPStan
        command: vendor/bin/phpstan analyse {files}
        triggers:
          file_pattern: php
```

Add test discovery after validating basics work.

### Use File Patterns for Highlighting

Color-code files by purpose:

```yaml
file_patterns:
  source:
    pattern: '^src/'
    color: blue
  tests:
    pattern: '^tests/'
    color: green
  config:
    pattern: '^config/.*\.(php|yaml)$'
    color: yellow
```

Colors help quickly identify what changed.

### Group Related Checks

Run fast checks in parallel:

```yaml
checks:
  fast:
    name: Quick Checks
    parallel: true
    checks:
      syntax:
        # ...
      lint:
        # ...

  slow:
    name: Heavy Analysis
    parallel: false
    checks:
      phpstan:
        # ...
      tests:
        # ...
```

### Use on_demand for Expensive Checks

`on_demand: true` keeps a check out of every automatic run (TUI, `--simple`, `--watch`),
whatever its triggers match, even when they match nothing; it waits for the `t` key, which
runs the full command (`{files}` stripped). Only an empty `triggers: {}` block hides it;
`--list` lists what its triggers matched:

```yaml
checks:
  tests:
    checks:
      phpunit-full:
        name: PHPUnit (full suite)
        command: vendor/bin/phpunit
        on_demand: true  # never automatic: press 't'
        triggers:
          file_pattern: php
```

For related tests that run automatically, drop `on_demand`: with no tests found, a
`test_discovery` check runs its full command if it has no `{files}`, else it is skipped.

### Leverage fix_command

Add fix commands for auto-fixable issues:

```yaml
checks:
  lint:
    checks:
      php-cs-fixer:
        name: PHP CS Fixer
        command: vendor/bin/php-cs-fixer fix --dry-run --diff {files}
        fix_command: vendor/bin/php-cs-fixer fix {files}
        triggers:
          file_pattern: php
```

Workflow:
```bash
# Fix formatting
ci-tui --fix

# Verify all checks pass
ci-tui --simple
```

## Complete Example

See `docs/examples/php-symfony.yaml` for a complete working configuration demonstrating:
- Multi-group execution (lint → analysis → tests)
- Parallel linting with fix commands (PHP CS Fixer)
- Pre-commands for Doctrine migrations and fixtures
- Advanced test discovery with both strategies
- Symfony-specific patterns (src/, bin/console, Twig templates)
- Proper use of file patterns and colors

## Schema Validation

CI-TUI validates configuration at load time using strict schema:
- Unknown fields are rejected (prevents typos)
- Required fields are enforced
- Type checking for all values: text fields and `env` values take only YAML strings, so an unquoted number, bool or null there is an error asking to quote it (see [Top-Level Structure](#top-level-structure))
- Duplicate keys in any mapping (a check id twice in one group, a group, a `file_patterns` key, an `env` var) are rejected naming the file, the key and the line where that mapping starts, in `ci-tui.yaml` and `ci-tui.local.yaml` alike (exit 2)

**Example validation errors:**

```
Error: unknown field `base_branc` at line 7 column 3
Expected one of: base_branch, fallback_branch
```

This catches configuration mistakes early before running checks.

### Editor autocomplete (JSON Schema)

A JSON Schema generated from the config structs gives editors autocomplete, hover docs and inline validation. Get it from:

- `ci-tui schema` (prints it for the installed version)
- [`schema/ci-tui.schema.json`](../schema/ci-tui.schema.json) in the repo
- the `ci-tui.schema.json` asset on each GitHub release

`ci-tui init` adds the reference as the first line; for an existing config, add it yourself (replace the version with yours):

```yaml
# yaml-language-server: $schema=https://github.com/michalschroeder/ci-tui/releases/download/v0.4.0/ci-tui.schema.json
```

Works with any editor using [yaml-language-server](https://github.com/redhat-developer/yaml-language-server) (VS Code YAML extension, Neovim, Helix, JetBrains). The schema covers structure, types, enums and `timeout` format; semantic checks (regex validity, undefined pattern references, version) still need `ci-tui validate`.

After changing config structs, regenerate the committed file with `make schema` (a test fails while it is stale).

## Version History

**Version 2** (current)
- Added: `docker.image` (plain-image mode), `docker.volume_mount`, `docker.work_dir`, `docker.user`
- Plain-image mode rejects `docker.project_dir` / `docker.service` (exit 2)
- `runner: local`: an ignored `docker` section must still follow its mode rules (exit 2)
- Compose services resolved via `docker compose ps` / `docker compose run` (no `container` setting)
- Removed: `container` (docker section, checks, pre-commands) and pre-command `exec`
- Added: `docker.env` and per-check `env`
- Added: Test discovery with path_mapping and grep_search
- Added: `{files}` placeholder auto-skip behavior
- Added: `on_demand` check flag
- Added: `fix_command` and `--fix` mode
- Added: `--files` flag for manual file selection (bypasses git detection)
- Added: `timeout` (top-level default, per check, per pre-command)
- Added: `allow_failure` check flag
- Added: pre-command `on_failure` (`abort` / `skip_group` / `continue`)

**Version 1** (legacy, not documented)
- Basic docker-compose integration
- Simple file pattern triggers
