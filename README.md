# ci-tui

**Local CI that only runs what your diff touches — in your real CI containers, with a live terminal UI.**

Stop pushing to find out CI is red. `ci-tui` detects your changed files against the base branch, figures out which checks and which *tests* are relevant, and runs them in the same Docker containers your CI uses (or directly on the host with `runner: local`) — live per-check status in a TUI, output shown as each check completes.

## Why

The usual loop is: push → wait for CI → red → fix → push again. Pre-commit hooks help, but they run on your host toolchain (≠ CI environment) and they don't know which *tests* your change affects.

`ci-tui` closes both gaps:

- **Change-aware**: file-pattern triggers decide which checks run for this diff.
- **Test discovery**: maps changed sources to their tests (`src/Foo.php` → `tests/FooTest.php`) or searches test dirs for references — so it runs the *related* tests, not the whole suite.
- **CI parity**: checks execute in your compose service's container (`docker exec` when it runs, `docker compose run` when not). Green here predicts green in CI.

## Features

- Live TUI (ratatui) with per-check status, output shown on completion, and timing
- Jump to failure: when the run ends the first failed check is selected and opened at its first error line; error lines are highlighted (per-check `error_pattern` regex overrides the default)
- Sequential check groups, parallel checks within a group, group `pre_commands` (e.g. DB init) with per-command `on_failure: abort | skip_group | continue`, group `stop_on_failure: true` (a failed check stops later groups); checks kept from running fail, showing why
- Test discovery via `path_mapping` and `grep_search` strategies
- On-demand checks (`t` key): `on_demand: true` keeps a check out of automatic runs (and `--simple`) whatever its triggers match, `t` runs its full command; also checks without `{files}` whose triggers matched nothing
- `allow_failure: true` per check: its failure or timeout is a yellow warning (`1/2 passed, 1 warning`) that doesn't fail the run or the exit code
- `--fix` mode runs each check's `fix_command` (formatters, etc.), then re-runs each check whose fix passed to confirm it passes now (`--no-verify` skips this; also for `x` / `X` in the TUI)
- `--simple` console mode for CI pipelines — auto-selected when stdout is not a TTY
- `--format json|junit` (implies `--simple`) prints a JSON or JUnit XML report of the run on stdout instead of the text (warnings stay on stderr); `--output <file>` writes it to the file and keeps the text on stdout (truncated at start and written at the end, both in place: a symlink stays a link and its target gets the report, hard links and the file mode are kept; a run that stops early leaves an empty file, not a stale report; a path that cannot be opened, or a named pipe, fails before any check runs (exit `3`); the file, under any name (symlink target, hard link), never counts as a changed file; if writing it fails at the end, failed checks still exit `1`). JSON: `version: 1`, `base_ref`, `changed_files`, `deleted_files` (paths deleted, counted apart, `0` when none), `duration_ms`, `summary` (`total` / `passed` / `failed` / `warnings` / `cached` count results; `failed` excludes `allow_failure` checks, `warnings` counts them; `skipped` / `on_demand` count selected checks that did not run, as `--list` decides them, so `checks[]` lacks them; `incomplete` is `true` when a stdout write error (closed pipe, full disk) stopped the run, and `not_run` counts the checks it left without a result, which `checks[]` lists last with status `not_run`, not in `total`) and `checks[]` (`id`, `name`, `group`, `status` e.g. `timed_out`, `allow_failure`, `duration_ms`, `cached`, ANSI-stripped `output` (empty when cached) / `error_output`, `fix_command` or `null`). JUnit: one `<testsuite>` per group, one `<testcase>` per check (`<failure>` with the output for failed / timed out, `<skipped message="allowed failure: ...">` with the output for an `allow_failure` check, `<skipped/>` for cancelled, `<skipped message="not run: stdout failed before it ran"/>` for a check a stdout write error left without a result; `tests` / `failures` / `errors` / `skipped` counts; `time` in seconds: `<testsuites>` the whole run's wall time, `<testsuite>` the group's wall time including its pre-commands (parallel checks overlap, so it can be less than the sum of its testcases; about 0 for a group of only cached checks), `<testcase>` the check's own duration, 0 when cached or not run). Not with `--list` / `--fix` / `--watch` / `--exit-on-finish`
- Under GitHub Actions (`GITHUB_ACTIONS=true`), text output folds each group into `::group::` / `::endgroup::` and annotates each failed check with `::error title=<id>::` (`::warning` for `allow_failure` checks) plus its output (not when stdout holds a `--format` report)
- `--files` to bypass git detection and check specific paths (normalised to the project; paths outside it dropped with a warning)
- `--base <ref>` to diff against any ref (stacked branch, tag) instead of `git.base_branch`
- `--staged` checks only files staged in the git index (`git diff --cached`) — for pre-commit hooks; checks still read the working tree, so unstaged edits in staged files are included
- `--only <id>[,<id>]` / `--group <id>[,<id>]` run a subset of checks for fast iteration (TUI, `--simple`, `--fix`, `--list`); unknown ids error with the valid ones listed
- Result cache: a check whose inputs (id, resolved command, content of its matched files and test-discovery sources, deleted files its triggers match, config file text as written except `notify`, so a comment or formatting edit counts too, and `ci-tui.local.yaml` overrides except `notify`) are unchanged since its last passing run is skipped and shown as `✓ cached` (counts as passed). Stored per check in `.git/ci-tui/` (per linked worktree); checks without concrete files (always-run, run-all, on-demand, or triggered only by deletions without an existing discovered test) are never cached, `r` / `R` / `t` in the TUI always run (a skipped group's `pre_commands` run first); `--list` marks cached checks. Only those inputs count: edits elsewhere (`Cargo.toml`, unchanged files the changed ones use, a new base ref, the docker image, env) don't invalidate a pass — use `--no-cache` then. `--no-cache` runs everything (passes are still recorded). Check ids must be unique across groups and within a group (duplicate keys are a config error)
- Simple-mode summaries say what did not run: `✓ All 3 checks passed in 4s (4 skipped, 1 on-demand)` (zero counts left out; same suffix on failure / warning lines, the TUI header, notification and quit summary), and a run that executed nothing prints `0 of 7 checks ran (5 skipped, 2 on-demand) — see --list` (exit 0, e.g. a docs-only change; also `--only <on-demand check>`). Groups with nothing to run print no header (and no `::group::` with `GITHUB_ACTIONS`). *Skipped*: triggers matched nothing for a `{files}` command; *on-demand*: `on_demand: true`, or triggered without `{files}` and unmatched
- `--list` (alias `--dry-run`) prints changed files, base ref, and which checks would run / wait on-demand / skip and why — executes nothing
- Compose services are resolved via `docker compose ps` (no guessed container names: `container_name:`, Compose v1 and custom project names work); a stopped service runs via `docker compose run --rm` with its own image and volumes. Without compose, `docker.image` runs every check in `docker run` of that image (`docker.volume_mount` mounts your working tree)
- `runner: local` runs checks directly on the host when you don't use Docker
- `--color auto|always|never` (TUI, `--simple`, `--fix`): `auto` (default) colors only when stdout is a terminal and `NO_COLOR` is unset or empty ([no-color.org](https://no-color.org)), so piped / redirected output carries no ANSI escapes; `always` colors even then (also with `NO_COLOR` set); `--no-color` is the same as `--color never`
- `--notify` (or top-level `notify: true`) rings the bell and sends a desktop notification (OSC 9; tmux needs `allow-passthrough on`; GNU screen works as is) when a TUI run finishes; `--exit-on-finish` quits the TUI then, exiting `0` / `1` like `--simple`
- `--watch` (TUI only: needs stdout to be a terminal, so `ci-tui --watch | cat` or `> file` is a usage error: `ci-tui` itself exits `2`, before the config is read; a shell pipeline reports `cat`'s status unless `set -o pipefail`, or read `${PIPESTATUS[0]}` in Bash) keeps the TUI running and re-runs the checks a file save affects, like `r` (git refresh first; a running one restarts, one the current run still runs finishes that run first, then re-runs unless the run took the saved files, so a newly matched file missing from its `{files}` is still checked). Re-runs wait while a fix or its verification runs and keep a group's concurrency (`parallel: false` one at a time, else `max_parallel`); a check is not re-run when the saved files' content is what its latest run started with (a touch, or files it or its fix wrote itself once that run saw them). Watches the dirs checks run from (local mode: the repo; docker mode: the project dir) except gitignored ones, `.git/`, `.ci-tui/` and nested repos / submodules (new dirs are picked up); saves are debounced (300 ms quiet, 2 s cap), and files matching `ignore_patterns`, gitignored files and editor temp files (vim swap / `4913`, `*~`, emacs `.#*` / `#*#`) are skipped. A save selects checks like a run on just the saved files, so always-run checks (no `triggers`) re-run on every save. A removal is a deletion (fires the checks its path matches, never in `{files}`): a removed file, a tracked file replaced by a directory, a `git rm`'d tracked file even when gitignored, a directory moved out (its tracked files); a `{files}` check that only removals matched re-runs on the changed files the refresh still lists, or shows skipped when none are left
- The header shows `CPU x% · MEM y%` at its right edge once the first stats sample arrived, when the row has room (on a narrow terminal the figures give way after the elapsed time, before the changed files and branch); `--stats` (TUI only; ignored by `--simple` / `--fix` / `--list`) starts the TUI with the CPU/MEM graph panel open (`m` toggles it). Terminals smaller than 60x13 (60x19 with the graph panel) show a "terminal too small" notice instead of a clipped layout (a zoomed output panel, `z`, works down to 20x5)
- `ci-tui init` scaffolds a commented starter config (`git.base_branch` detected from the repo); `ci-tui validate` checks one (unknown fields, bad regexes, triggers naming undefined patterns)
- JSON Schema for editor autocomplete / validation: `ci-tui schema`, [`schema/ci-tui.schema.json`](schema/ci-tui.schema.json), and a `ci-tui.schema.json` asset on each release

## Install

From source:

```bash
git clone https://github.com/michalschroeder/ci-tui && cd ci-tui
cargo install --path . --locked
```

`runner: local` needs ci-tui installed on the host (from source / cargo), not the Docker image, since checks use the host toolchain.

Docker image (published to GHCR on each release):

```bash
docker pull ghcr.io/michalschroeder/ci-tui:latest

# needs the docker socket (to run checks) and your project mounted at its host
# path: the docker daemon reads bind-mount sources (compose `./:/app`,
# `volume_mount`) as host paths, and compose names the project after the dir.
docker run --rm -it \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$PWD":"$PWD" -w "$PWD" \
  ghcr.io/michalschroeder/ci-tui:latest
```

The entrypoint drops root to the owner of the mounted project (with the socket's group), so files ci-tui writes (cache, logs, reports) are yours, not root's. It stays root when the project is root-owned inside the container (rootless Docker) or the owner can't reach the socket; Docker Desktop maps writes to you either way. `--user` works too. Rootless Docker: mount `"$XDG_RUNTIME_DIR/docker.sock"` instead of `/var/run/docker.sock`. Upgrading from an image that ran as root: `sudo rm -rf .git/ci-tui .ci-tui` once (root-owned cache / logs).

Plain-image checks (`docker.image`) run as the image's user; set `docker.user: host` to write files as you (see [docs/configuration.md](docs/configuration.md)).

Add `-e COMPOSE_PROJECT_NAME=<name>` when your project name is not the directory name and not set by `name:` in the compose file, and `-e HOST_PWD="$PWD"` when `volume_mount` uses `${HOST_PWD}`.

## Quickstart

1. Scaffold a config in your project root and edit its `checks` section (full reference: [docs/configuration.md](docs/configuration.md)):

```bash
ci-tui init          # writes a commented ci-tui.yaml (never overwrites); git.base_branch from origin/HEAD, else local main / master, else the current branch
ci-tui validate      # checks it without running anything
```

The generated file starts with a `# yaml-language-server: $schema=...` line pointing at this version's release schema, so editors using yaml-language-server (VS Code YAML extension, Neovim, Helix, JetBrains) autocomplete and validate it. For an existing config, add that line yourself (see [Schema Validation](docs/configuration.md#schema-validation)).

Or let an AI agent generate it from your existing CI tools: copy [skills/ci-tui-setup](skills/ci-tui-setup/SKILL.md) into your project's `.claude/skills/` and run `/ci-tui-setup` (other agents: paste the file as a prompt).

The starter's placeholder check fails on purpose until you replace its `command`. A real config looks like this:

```yaml
version: 2

docker:
  project_dir: .  # where your compose file lives
  service: app    # exec'd into when running, else `docker compose run`
  shell: bash

git:
  base_branch: main
  fallback_branch: HEAD~1

file_patterns:
  rust:
    pattern: '\.rs$'
    color: yellow

checks:
  quality:
    name: Code Quality
    parallel: true
    checks:
      fmt:
        name: Format Check
        command: cargo fmt -- --check {files}
        fix_command: cargo fmt -- {files}
        triggers:
          file_pattern: rust
      clippy:
        name: Clippy Lints
        command: cargo clippy -- -D warnings
        triggers:
          file_pattern: rust
```

2. Run it:

```bash
ci-tui                     # nearest ci-tui.yaml from cwd up to the repo root
ci-tui --config other.yaml # or any path
```

ci-tui runs from the found config's directory, so it works from any subdirectory. In docker mode changed files are listed relative to the config's directory (or the cwd with `--config`) and only from under it (a `svc/ci-tui.yaml` sees `svc/src/a.rs` as `src/a.rs`); `runner: local` lists the whole repo, repo-relative. Personal settings (`docker.service`, `docker.env`, `local.env`, `max_parallel`, `notify`) go in a gitignored `ci-tui.local.yaml` next to the config (see [Local Overrides](docs/configuration.md#local-overrides-ci-tuilocalyaml)).

Changed files are detected against `origin/{base_branch}`, then `{base_branch}`, then `{fallback_branch}`.

## Keybindings

| Key | Action |
|-----|--------|
| `Ctrl-C` | Quit, from anywhere (help overlay, search prompt) |
| `q` | Quit; closes the help overlay when it is open, and is text while typing a search |
| `j`/`k`, `↓`/`↑` | Select check or group header |
| `Space` / `Enter` | Fold / unfold selected group (fully passed groups fold automatically) |
| `PgUp`/`PgDn` | Scroll output |
| `f` | Toggle failed-only filter |
| `a` | Show all checks |
| `r` | Retry selected check (also cancelled ones) |
| `s` | Cancel selected running check (others keep running; not a failure) |
| `R` | Re-detect changes and rerun all |
| `t` | Trigger on-demand check |
| `A` | Run selected check on all files |
| `x` | Fix selected check, then re-run it (unless `--no-verify`) |
| `X` | Fix all failed checks, then re-run those whose fix passed (unless `--no-verify`) |
| `c` | Copy check command to clipboard (OSC 52 terminals) |
| `e` | Toggle full command display |
| `o` | Open selected check's output in `$PAGER` (default `less`; TUI suspended until it exits) |
| `O` | Open selected check's output in `$EDITOR` (default `vi`) |
| `w` | Save selected check's output to `.ci-tui/logs/<check>.log` (plain text, overwritten) |
| `z` | Zoom the output panel to the full terminal (above the footer); `Esc` or `z` leaves. Output keys and check selection keep working |
| `m` | Show / hide CPU/MEM graph panel |

Cancel, timeout, quit and rerun kill the check's whole process tree, and `docker kill` the container of a `docker compose run` / `docker run`. Limitation: for `docker exec` into a running container only the local client is killed; the command keeps running inside the container until it exits.

A check or pre-command may start background processes (`redis-server &`): it finishes with its shell's exit status when the shell exits (after a 200 ms grace period for late output; `timeout` applies to the shell only), and the background process keeps running (its later output is discarded; once ci-tui exits its next write kills it, SIGPIPE, unless it redirects its output). This applies to `runner: local` and `host: true` pre-commands. In docker mode a `docker run` / `docker compose run` container stops with its shell, taking its background processes with it; a `docker exec` into a running container finishes about 2 s after its shell exits (Docker then closes the streams), and a background process there survives only if it redirects its output (`redis-server >/dev/null 2>&1 &`).

Info messages (e.g. "Command copied") auto-dismiss after 3s; errors stay until a keypress; progress messages ("Refreshing changed files...") stay until the work finishes. Any keypress dismisses the message and still performs its action.

## CI / scripting usage

```bash
ci-tui --simple            # plain console output, exit code reflects results
ci-tui --fix               # run fix commands, re-run fixed checks to verify
ci-tui --fix --no-verify   # run fix commands only
ci-tui --files src/a.rs    # bypass git detection
ci-tui --base v1.2.0       # diff against a ref instead of git.base_branch
ci-tui --staged -s         # staged files only (pre-commit hook)
ci-tui --list              # explain check selection, run nothing (alias --dry-run)
ci-tui --only fmt,clippy   # only these check ids (--group <id> for whole groups)
ci-tui -s --color never    # no ANSI escapes (same as --no-color; piped output has none by default)
ci-tui -s --color always | less -R  # keep colors when piping
ci-tui -s --no-cache       # run every check, even ones cached as unchanged
ci-tui --format json > report.json            # JSON report only on stdout
ci-tui --format junit --output junit.xml      # JUnit file, text on stdout
ci-tui --notify --exit-on-finish  # TUI: notify when done, quit with the exit code
ci-tui --watch             # TUI: re-run affected checks on every file save
ci-tui validate            # lint the config in CI (non-zero exit if invalid)
```

The exit code tells scripts why a run failed, so `ci-tui && git push` is safe:

| Code | Meaning |
|------|---------|
| `0` | All selected checks passed (also `--list`, and runs with nothing to check). Stdout closed mid-run (`ci-tui --simple \| head`): the run stops at the first line it prints after the reader went away (not the instant it goes: while a group's checks run `--simple` prints nothing, so a sequential group may start its next check until its results print), kills the running commands (except one run via `docker exec` in an already running Compose container: only the local client is killed, the command finishes inside the container), starts nothing later, prints no summary, and the exit code is `0` / `1` from the checks (`--fix`: fixes and verifications) that finished before; checks a failed pre-command blocked count as failed even when printing that failure hit the closed pipe. A `--output` report then lists the checks left without a result as `not_run` (`summary.incomplete: true`) |
| `1` | A check without `allow_failure` failed (TUI, `--simple`; also one a failed group pre-command kept from running), or a fix command or its verification re-run failed (`--fix`; not for `allow_failure` checks) |
| `2` | Config error: missing / unparsable / invalid config (also `ci-tui validate`), `ci-tui init` refusing to overwrite, bad flag value (e.g. unknown `--only` id, no `--files` path inside the project), conflicting flags (e.g. `--watch --simple`, or `--watch` without a terminal) |
| `3` | Git or environment error: base ref / `--staged` detection failed (also a base ref with no merge base with `HEAD`, e.g. in a shallow clone), Docker setup that cannot start a container when non-on-demand checks / fix commands would run in docker mode (Docker unreachable or not answering within 10s, an unset or empty variable leaving a `docker.volume_mount` section empty or a section empty after expansion, a `docker.volume_mount` variable whose value is not valid UTF-8 even when nothing would run, `docker compose config` failing for `docker.project_dir` (e.g. no or an invalid compose file), a service the checks use missing from the compose file), `--watch` file watcher failed to start (e.g. inotify watch limit), stdout write failed other than by a closed pipe (e.g. full disk: the run stops at once), a `--format json` / `junit` report that cannot be written (on stdout also when it is closed: `--format json \| head`) when no check failed (a failed check exits `1`, the write error is still reported), other runtime errors |
| `130` | Interrupted: Ctrl-C in `--simple` / `--fix`; in the TUI, quitting (`q` / `Ctrl-C` / `kill -INT`) before the run settled (a check, pre-command, retry, fix or `R` refresh still in flight). A check that already failed makes it `1`. Ctrl-C in `$PAGER` / `$EDITOR` (`o` / `O`) never quits ci-tui; a `kill -INT` sent while one is open quits once it exits |

Simple mode is auto-enabled when stdout is not a terminal, so `ci-tui` works as a CI runner. This repo dogfoods it: its own [`ci-tui.yaml`](ci-tui.yaml) runs fmt, clippy and tests in the dev image (`make build-dev`, then `HOST_PWD=$PWD ci-tui`).

## How check selection works

1. `git diff` against the base ref lists changed files, plus uncommitted and untracked files (minus `ignore_patterns`). Submodules and nested repos are skipped (git lists them as directories): their files belong to the other repo's CI.
2. A check with no `triggers` key always runs. A check with a `triggers` block but neither `file_pattern` nor `test_discovery` set never runs.
3. `triggers.file_pattern` is matched against the list; if it's set and nothing matches, the check is skipped if the command uses `{files}`, else it becomes `t`-triggerable.
4. `triggers.test_discovery` maps changed sources to test files; if none are found, it runs the full command if the command has no `{files}`, else it's skipped.
5. `on_demand: true` overrides 2–4 (except the never-running empty `triggers` block): the check never runs automatically, nor in `--simple`, whatever its triggers match; press `t` to run its full command (`{files}` empty).

Test discovery is heuristic (path conventions + content regex) — it does not do dependency analysis, so a passing run is a fast pre-push signal, not a replacement for full CI. See [limitations](docs/configuration.md#test-discovery-limitations).

## Development

```bash
make build-dev   # build the dev image (once)
make fmt         # auto-format
make ci          # fmt-check + clippy + tests, in Docker
```

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
