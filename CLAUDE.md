# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

CI-TUI is a terminal UI application for running CI checks on changed files. It detects git changes, determines which checks to run based on file patterns, and executes them in Docker containers (or on the host with `runner: local`), reporting progress via lifecycle events.

## Code Validation (REQUIRED)

**IMPORTANT:** After writing or modifying code, ALWAYS run these commands to validate.

Requires the dev image — build it once with `make build-dev`.

### Step 1: Auto-fix (before commits)

```bash
make fmt
```

This runs `cargo fmt` to fix formatting issues automatically.

### Step 2: Iterate and gate commits (dogfood)

```bash
HOST_PWD=$PWD ci-tui --simple --no-color
```

Runs this repo's own `ci-tui.yaml` in the dev image: fmt, clippy (`--all-targets --all-features`), unit, integration and doc tests, the same commands as `make ci`. Only files changed vs `master` (incl. untracked) select checks (any crate file selects all 5; docs-only changes run nothing, nothing to check), and checks unchanged since their last pass are skipped (`✓ cached`). Must pass before every commit. Exit 0 pass, 1 checks failed, 2 config, 3 docker/git.
- Narrow: `--only fmt,clippy,unit,integration,doctests` (one parallel group `all`)
- `--list` shows what would run and why
- `--fix` runs `cargo fmt` on changed files and re-runs fmt to verify
- `--format json` for a machine-readable report (failed check output in `checks[].output`)
- `ci-tui` on PATH runs the published image `ghcr.io/michalschroeder/ci-tui:latest` (a wrapper, not a host binary): the latest release, not the code under change. The checks are plain cargo commands, so they test the current code; only a runner fix shows there after its release. Update with `docker pull ghcr.io/michalschroeder/ci-tui:latest`

### Step 3: Before push

```bash
HOST_PWD=$PWD ci-tui --simple --no-color --no-cache
```

A cached pass is keyed on the changed files' contents only, but clippy and the tests build the whole crate: after a rebase / merge of `master`, `make build-dev` (new toolchain, new lints) or edits to unchanged files, a `✓ cached` can hide a real failure. `--no-cache` runs every selected check. Required before every push and after any of those events.

**Fallback:** `ci-tui` not on PATH → `make ci` instead of steps 2 and 3 (same checks, every time, regardless of what changed).

**Workflow:** `make fmt`, `ci-tui --simple` while iterating and before each commit, `ci-tui --simple --no-cache` before push. GitHub CI is the final gate.

These are the ONLY commands Claude should use to validate code changes. Do not use `cargo test`, `cargo clippy`, or other commands directly.

### Failure Handling

If validation commands fail or do not pass after **3 attempts**, STOP and ask the user:

1. **Continue with 3 more retries?** - Keep trying to fix the issue
2. **Need more context?** - User provides additional information about the problem
3. **Stop here?** - Abandon the current approach and discuss alternatives

Do not keep retrying indefinitely. After 3 failed attempts, always pause and ask for guidance.

## Other Development Commands

```bash
# Build dev image (required for make ci/fmt/test/clippy)
make build-dev

# Build production Docker image locally
make build

# Run individual checks
make test        # Run tests only
make fmt-check   # Check formatting without fixing
make clippy      # Run clippy only

# Run with local cargo (requires Rust installed)
cargo run -- --config <path-to-config.yaml>
cargo run -- -c <config> --files src/main.rs src/lib.rs  # bypass git, check specific files
```

## Versioning (Release Please)

This project uses [Release Please](https://github.com/googleapis/release-please) for automated versioning and changelog generation.

**How it works:**
1. Push commits to `master` with [Conventional Commits](https://www.conventionalcommits.org/) format
2. CI runs → Release Please creates/updates a release PR
3. Merging the release PR triggers version bump, CHANGELOG.md update, and Docker image build

**Version bumps based on commit types:**
- `feat:` → Minor version bump (0.1.x → 0.2.0)
- `fix:` → Patch version bump (0.1.8 → 0.1.9)
- `feat!:` or `BREAKING CHANGE:` → Major version bump (0.x → 1.0.0)

**Do NOT:**
- Manually create git tags (Release Please manages them)
- Edit `Cargo.toml` version field directly
- Edit `CHANGELOG.md` directly

**Config files:**
- `release-please-config.json` - Release Please configuration
- `.release-please-manifest.json` - Current version tracking

## Test Fixtures

Test configs are centralized in `tests/common/configs.rs`:

- **Fixtures**: Use `minimal_config()`, `php_project_config()`, `rust_project_config()` for common scenarios
- **Builder**: Use `ConfigBuilder::new().with_*().build()` for custom configs
- **Inline**: Keep truly unique edge-case configs inline with `// Edge case: ...` comment

New tests should require <10 lines of config setup.

### Test Architecture Note

**Integration tests** (`tests/*.rs`): Import shared fixtures from `tests/common/configs.rs`

**Library tests** (`src/*.rs #[cfg(test)]`): Use inline structured fixtures. Cannot import from `tests/common/` due to cargo fmt limitations in Docker - the `#[path = "..."]` directive breaks when cargo fmt runs inside containers. This is a known Rust tooling limitation.

The inline fixtures in `src/config.rs` and `src/checks.rs` mirror the structure of `tests/common/configs.rs` but are defined locally. When adding new library tests, follow the existing inline fixture pattern in that module.

## Architecture

### Core Flow
1. **main.rs** - CLI entry point using clap. Loads config, detects git changes (or accepts `--files` to bypass git), determines checks, launches UI or simple mode
2. **config.rs** - YAML config parsing with `CiConfig` as the root type. Uses `IndexMap` to preserve YAML key ordering for group execution order
3. **git.rs** - Git change detection comparing against base branch: `resolve_base_ref` runs `git rev-parse --verify` on `origin/{base}`, `{base}`, fallback in order, moving on only for exit 1 (`GitFailed`, ref does not exist; none left → `BaseRefNotFound`, the only error `main` adds a hint to); every other failure, and any diff error once a ref resolved (e.g. no merge base), propagates (exit 3). Path listings run in the exec root (main and TUI refresh) with `-z` (no C-quoting), `diff --relative` / plain `ls-files`: only its subtree, paths relative to it (local: repo root → whole repo, repo-relative; docker: project root → its files, project-relative; a user's `diff.relative` changes nothing); no `--diff-filter`, `--no-renames` (a rename's old path is listed; a user's `diff.renames` changes nothing); `stat_listed` + `split_listed` (one `symlink_metadata` per path, default and `--staged`; `IndexInfo` from one `ls-files -z -s -t`, read only when a path is absent or a dir, errors propagate): a symlink to a dir is dropped (like `watch::keep_paths`), a dir when the index holds it as a gitlink (mode 160000: submodules / `git add`ed nested repos; untracked nested repos' `dir/` entries by their trailing `/`), else deleted (a file replaced by a dir, a removed gitlink); absent paths (not found / not a dir; a dangling symlink is present) deleted unless skip-worktree (tag `S`, sparse checkout: a change); `ChangedFiles::listed` (watch) has no index info: every dir deleted. Deleted paths go to `ChangedFiles::deleted` (#270; never `--files`): they fire triggers like `files_filter`-dropped matches (`FilePatternEval::deleted`; `DiscoveryEval::deleted` discover tests; `ChangedFiles::matching` returns both halves), never reach `{files}`, `--list` `Deleted files`, headers `N files changed, M deleted` (`report::deleted_suffix`); non-UTF-8 output → `NonUtf8Output`, exit 3. `resolve_cli_files` (main, once): `--files` via `to_relative` (root canonicalised once; `..` with OS semantics: path up to the last `..` canonicalised (existing prefix), rest lexical; symlinked root retried physically; `RelativePath::Inside` / `Root` / `Outside`), outside / root dropped and missing kept, each with a warning, deduped; none inside → exit 2
4. **checks/** - `determine_checks()` matches changed files against file patterns and test discovery rules to build `CheckToRun` list (`mod.rs` + `determine.rs`)
5. **runner.rs** - `CheckRunner` executes checks via `ExecTarget` (docker exec / docker run, or host shell in local mode) with event streaming through mpsc channels
6. **ui/mod.rs** - Main TUI event loop using ratatui. Keyboard input runs on dedicated OS thread for responsiveness under high CPU load

### Key Design Patterns

**Check Execution Groups**: Groups defined in config execute sequentially. Within a group, `parallel: true` runs checks concurrently. Groups can have `pre_commands` (e.g., DB init) that run before checks.

**Test Discovery**: Two strategies for finding related tests when source files change:
- `path_mapping`: Maps source paths to test paths (e.g., `src/{path}.php` → `tests/{path}Test.php`)
- `grep_search`: Searches test directories for content patterns with placeholders (`{basename}`, `{filename}`, etc.): Rust `regex` syntax, in-process (no `grep`), values inserted as escaped literal groups, invalid patterns rejected at load (exit 2)

**On-Demand Checks**: Checks marked `on_demand: true` never run automatically (nor in `--simple`), whatever their triggers match (`Selection::into_check_files` makes them `CheckFiles::OnDemand`) - user triggers with 't' key, which runs the full command (`{files}` empty). Used for expensive checks kept out of the fast loop.

**Event-Driven UI**: Main loop uses `tokio::select!` (biased, keyboard first) over runner/input/stats/task channels (plus a live-timer tick while a check runs, and `--watch` batches), redrawing when `needs_redraw` is set.

### Module Responsibilities

- **config.rs**: All config structs (`CiConfig`, `GroupConfig`, `CheckDefinition`, `TestDiscoveryConfig`), YAML deserialization, pattern compilation caching. `load_config` merges `ci-tui.local.yaml` next to the config file (`LOCAL_CONFIG_FILE`; keys validated by `LocalOverrides`: `docker.service`, `docker.env` / `local.env` map merge, `max_parallel`, `notify`; errors name the file) only to check the mode rules (`validate_merged`, result dropped); the config is the typed parse of the base text with the `applicable_overrides` (no `notify`, `docker` only with a `docker:` section) applied onto it (`LocalOverrides::apply_to`: `max_parallel`, compose `docker.service` / `docker.env` under `runner: docker`, `local.env` under `runner: local`; never via the merged `Value`, which rewrites plain scalars, #311), `notify` set after. Cache hash (`source_hash`): base text as written minus a line-cut top-level `notify` entry (`cache_text`: plain / quoted key, comment lines in it kept; full text when the cut does not parse as the config minus `notify`) + YAML of the applicable overrides (none: like no file), never `Value`-normalized YAML (#312). Both files go through `parse_unique`: typed parse from the text, plus a `serde_yaml::Value` parse that is discarded, only to reject duplicate mapping keys (typed maps keep the last one; never build the config from that value, #311). String fields / env values take only YAML strings (`strict` module: `deserialize_with = "strict::string"` / `option` / `some` / `vec`, env maps' values via `EnvEntries`; a number / bool / null is exit 2 with a hint to quote; `option` resolves null by value, so `!!null "null"` unsets; scalars serde_yaml hands over as strings (`010`, `1e400`, `!!binary`) load as text; map keys untouched; `TestDiscoveryStrategy` loads through the plain `RawStrategy` (a derived tagged enum is buffered: errors would lose path + line); `timeout` stays lenient so `30` reports the missing unit); a schema test walks every `type: string` path and injects an integer, so a new `String` field without it fails (#338). `docker:` parses as `RawDockerConfig` (schema shape), converted at parse time (after the `version` check) to `DockerConfig { mode: DockerMode::Compose(ComposeConfig) | Image(ImageConfig), shell, env }`; wrong-mode keys rejected there, check / pre-command `service` outside compose in `validate_and_compile` (exit 2). Every `env` map (`LocalConfig`, `RawDockerConfig`, `CheckDefinition`, `PreCommand`: `deserialize_env`; `DockerOverrides` / `EnvOverrides`: `deserialize_env_override`) is checked while deserializing, whatever the runner (#318): key non-empty, no `=` / NUL, value no NUL, no key twice after string conversion (`EnvEntries` keeps file order, so `1` and `"1"` are caught) (anything else passes: the runner single-quotes the whole `'K=V'`, `env --` locally); serde_yaml adds path + line, `load_config` / `read_overrides` the file (exit 2). A typed error wins over a duplicate key (`parse_unique` typed pass first)
- **checks/**: `CheckToRun` struct (`mod.rs`), `determine_checks()` logic (`determine.rs`), `group_checks()` for execution grouping
- **runner.rs**: `CheckRunner`, `CheckResult`, `CheckStatus` enum, `ExecTarget` (docker/local dispatch) command execution, `RunnerEvent` variants. `execute_command_with_executor` (checks, TUI `x` / `X`, `--fix`) runs with a sink derived by `OutputSink::for_command`: Docker warning lines (`is_docker_warning`) dropped from stderr in compose mode only (live chunks and result); under a timeout the chunks are also captured (`append_output`, `max_output_lines`), so a `TimedOut` result keeps the output streamed until expiry, the reason appended after the cap as stderr's last line (the TUI no longer joins streamed output to a timeout result, only to a cancel). `CancelRegistry::register` is synchronous (TUI runs register before showing `Running`); `CancelSwitch::run` is biased to a received cancel, so a pre-start cancel never starts the command. `resolve_service()` is the only docker placement path (checks, pre-commands, fix, preflight; `match` on `DockerMode`; default `docker.service` applied here via `ComposeConfig::service_for` (preflight's per-service dedup too), not at selection: `CheckToRun::service()` is the check's own `service`): plain image (`docker.image`) → `docker run`; compose → `CommandExecutor::running_container` (`docker compose ps --status running <service>`, first non-one-off id) → `docker exec <id>`, else `docker compose run --rm -T --name ci-tui-<process token>-<n> <service>`. `CachingExecutor` caches the lookup per service for one run (each `CheckRunner`, simple, fix). `host: true` pre-commands (docker mode, `run_pre_command`): `build_host_command` = `exec env -- 'K=V' .. "$(command -v sh)" -c '<cmd>'` with `merged_env` (raw command when none; `sh` resolved before a `docker.env` `PATH` applies; `exec`: values not left in any process's args); `runner: local` ignores `host` (`CiConfig::host_pre_command_warnings`, load warning before narrowing: console stderr, TUI in-app, `validate` stderr). Pre-command `on_failure`: `PreCommandFinished { outcome: PreCommandOutcome::{Passed, Ignored, Failed { aborts }} }`; `run_all_pre_commands` → `Err(SetupFailure)` on `Failed`: rest of group sent as `PreCommandSkipped` + `CheckFinished` `CheckResult::blocked` (reason texts all on `SetupFailure`; on-demand not reported); `aborts` also reports later groups. Group `stop_on_failure`: `RunStop::after` (check of such a group ran, `Severity::Error`, not `not_run`) from `run_sequential` / `run_parallel` (group finishes first; first stop in input order, not finish order); `execute_group` → `Option<RunStop>` (`Aborted(SetupFailure)` / `CheckFailed`); `run_check_groups` starts each group after the first only once the receiver took every queued event (`events_taken`: `reserve_many(max_capacity)`; callers must drain while the run goes on, tests via `common::run_collecting`), sends `RunnerEvent::RunStopped` for `CheckFailed` right after `GroupFinished` (TUI footer in `App::handle_runner_event`), then `report_stopped` (later groups' pre-commands skipped, checks blocked with `RunStop::reason`; `group_pre_commands` = none when all on-demand). `run_group_setup` (single runs) returns the same `SetupFailure`; single runs never stop
- **test_discovery.rs**: `find_related_tests()`, path mapping, grep search, placeholder expansion. `grep_search` matches in-process (`regex::bytes::RegexSet`s, multi-line, each line its own haystack: a match never spans lines, `\A`/`\z`, `(?-m)` `^`/`$` and `(?R)` anchors per line; whole-chunk prefilter only when the parsed pattern has no haystack / CRLF anchor, `Template::chunk_prefilter` from the HIR look set). `Template::parse` (regex-syntax, each placeholder parsed as an empty named probe group, only the five names): an atom gets the value as `literal` = `(?-x:<regex::escape>)` (quantifier repeats the whole value, empty value compiles, spaces kept under `(?x)`), one in an `(?x)` comment stays text, one in a class is an error; syntax only (AST + HIR translate, bytes `utf8(false)`), the compiled size is checked per run: distinct expanded patterns compiled together, a set over the size limit rebuilt per pattern (one failing alone dropped with a warning naming its source). One walk per search dir (`ignore::WalkBuilder`, `standard_filters(false)`, no symlinks, regular files only: FIFOs never opened, binaries listed) on a worker thread, root `metadata` included (missing → nothing, not a dir / unreadable → warning): `search_tree` stops waiting at `SEARCH_TIMEOUT` (30 s, deadline checked before each receive; walk told to stop, checked between reads too, a stuck read abandoned) keeping matches so far + warning; files streamed in `chunk_size` reads, lines matched as they complete (a longer line grows the buffer up to `line_limit`, 8 MiB: past it the file is not searched, warning); unreadable entries one warning per dir. `SearchOptions` (timeout, chunk size, line limit, size limit, `open`) is the test seam. `validate_pattern` (`Template::parse`, so validity never depends on a value) is called by `CiConfig::validate_and_compile` (`check_discovery_patterns`): invalid → config error naming `checks.<g>.checks.<c>.triggers.test_discovery.strategies[<i>].pattern`
- **ui/app.rs**: `App` state struct with all UI state (selected check, results, filters, etc.)
- **ui/dashboard.rs**: Rendering logic using ratatui widgets; one-row header (`fit_header`: elapsed, CPU/MEM figures, files, branch dropped in that order, status gets compact wording, markers shortened, status clipped last; figures `CPU x% · MEM y%` right-aligned, none before the first stats sample). CPU/MEM graph panel opt-in (`ViewState::stats_visible`: `m`, `--stats`; kept by `R`). Footer hints (state-specific first, generic last) pack into 1 or 2 rows by width (`pack_hints`, `footer_rows`; independent of status / search lines); `z` zoom (`ViewState::output_zoomed`, `render_zoomed`: output above the footer, checks layout cleared, `ZOOM_MIN_WIDTH`x`ZOOM_MIN_HEIGHT` minimum instead of the two-column one); `cli::VERSION_INFO` shows in the help overlay border and `--version`
- **ui/external.rs**: `o`/`O` output in `$PAGER`/`$EDITOR` (plain text in private session temp dir; main loop stops keyboard thread, runs viewer on blocking pool, keeps draining events) and `w` log save to `.ci-tui/logs/<id>.log` (writes `.ci-tui/.gitignore`). Helper processes use `utils::own_process_group` so pager Ctrl-C spares them
- **cache.rs**: Result cache (#150) — `select_checks(.., keyed)` (`ResultCache::keys_checks`: not disabled) sets `CheckToRun::cache_key` (`KEY_VERSION`, bumped when how commands are built or run changes, so older builds' passes stop matching + id + command + matched/discovery-source file contents + `CheckToRun::trigger_inputs` (set at selection: discovery sources, `files_filter`-dropped and deleted matches; listed deletions hash as `InputHash::Deleted` while absent) + config hash; `None` without concrete files or with another missing / unreadable one; every file read under the exec root, where changed, `--files` and discovered paths all resolve). `ResultCache` in `<git dir>/ci-tui/results.json`: latest pass per check, stored only if the key still matches at finish; `record` ignores cached and `not_run` results (blocked / panicked: the pass stands). Each change re-reads the file under a lock (concurrent runs). Initial run serves `CheckResult::cached`; TUI records on a background thread (`Recorder`, not for `a` all-files runs); single runs of a skipped group run its `pre_commands` first, wait while the runner owes them (`App::claim_group_setup`). Details in module doc
- **color.rs**: `--color auto|always|never` (`ColorChoice`; `--no-color` = `never`, conflicts with `--color`, checked in `cli::color_with_no_color` too) decision `should_color(choice, stdout_tty, NO_COLOR)`: `auto` off when stdout not a TTY or non-empty `NO_COLOR`, `always` beats `NO_COLOR`; console modes print via `cprintln!` / `ceprint!` (strips ANSI CSI + OSC when off; process-wide switches per stream set in main from `ConsoleColor::decide`, stderr by its own TTY); the macros never panic: `cprintln!` / `cprint!` write + flush and return `Printed` (`Err(StdoutError)`: closed pipe / full disk; `closed_pipe_ok` turns `BrokenPipe` into Ok), `ceprint!` ignores a write error; `panic_hook` builds color-eyre's hook from the stderr switch (`Theme::new()`, no ANSI, when off); TUI resets cell fg/bg after drawing (`App::color`)
- **ui/dashboard.rs finished text**: `finished_status_text` (header, notification, quit summary): `StatusCounts::nothing_ran` → `nothing_ran_text` (gray), else `not_run_suffix` replaces the old ` +N on-demand` (kept while running / preparing)
- **ui/notify.rs**: End-of-run notification (`TuiOptions::notify` = config `notify` or `--notify`; `notify` is left out of the cache config hash): BEL + OSC 9 (DCS passthrough under tmux `$TMUX` / screen `$STY`) with the dashboard's finished-status text. The main loop sends it once per full run (`report_run_end`) when the run settled (`run_settled`: runner's `AllFinished`, not `App::busy` with retries / fixes / `R` refresh, no viewer open), then `--exit-on-finish` quits (`exit_due`; exit code `App::exit_code`, 1 also for a check a failed pre-command blocked)
- **watch.rs**: `--watch` (TUI only; conflicts with `--simple` / `--list` / `--fix` / `--exit-on-finish`) — `notify` watcher, non-recursive per dir (`walk`, `ignore` crate: exec root (canonical; parent `.gitignore`s apply) minus gitignored dirs, `.git/`, `.ci-tui/`, nested repos / submodules; dirs created later watched by the batch thread, their existing files count as saved), started in `ui::run` before the terminal (failure → exit 3). Its thread debounces saves (`next_batch`: 300 ms quiet, 2 s cap even under a flood), keeps exec-root-relative paths (`keep_paths`: drops saves outside it, `.git/`, `.ci-tui/`, editor temp files, dirs, `ignore_patterns`, `git check-ignore`; a failing check-ignore in a repo drops the batch; tracked removals kept past the dir / check-ignore drops: `tracked_removals`, one `git diff --diff-filter=D HEAD` when a saved path is absent or a dir, entries equal to a saved path or under an absent one (a dir moved out), git failure → none), sends `WatchBatch` (`affected_checks`: `select_checks` on the saved set (`ChangedFiles::listed`: a removed path or a dir is a deletion), `Decision::Run`, plus `SkippedNoMatch` whose `trigger_inputs` hold a batch deletion (its refresh decides), each `SavedCheck` with its saved paths per check, `cache::saved_inputs`: the check's inputs, all of them when it has none; built by `watch_batch` on the watch thread). Main loop: `Message::Watch` → `App::queue_watch` (queues `WatchRun` with the check's saved paths; same id replaced, paths unioned). Each run start (runner, `r`, `t`, watch, verification; `--watch` only, `App::watch_root`: the exec root) snapshots content hashes of the check's `cache::input_paths` from the list it was selected from (`CheckToRun::selected_from`, set by `select_checks`, not the app-wide `changed_files` a sibling's refresh moves; `RunState::run_snapshots`): what a runner run takes; `r` / watch re-runs snapshot before their refresh, plus their saved paths (`App::snapshot_saved`; the safe direction). A run taking no file list (`CheckToRun::takes_file_list`) adds the saved paths queued for it (it reads the tree); `start_watch_runs` only on `Message::Watch`, task events (not output chunks) and runner check / pre-command / group / all finished: nothing while `App::fixing` (fix, fix-all, verification), runner-owed (pending in unfinished run / queued) kept through the runner's run, which the entry does not cancel (a later batch replaces it and takes the running path), until that finished (then compared like a finished one: its command predates the save, so a newly matched file re-runs; still pending at run end → started), running / finished dropped when every saved path hashes as in its latest run-start snapshot (own writes / touch, `App::own_writes`; missing from snapshot → differs; skipped once cancel sent), running cancelled once (`WatchRun::cancel_sent`) and kept until its result lands (no stale overwrite), group full (`App::group_slot_free`: `parallel: false` → 1, else `group_parallel_limit`; running checks plus, until the run ended, siblings the runner still owes) or setup-busy kept queued, else `spawn_refreshed_run(.., auto_only)` with the saved check (refresh fails → that runs, unless not `Decision::Run`: previous result kept; refreshed on-demand / skipped → shown, not run); unlisted check dropped (app lists every check the config can select). Header shows `watching`
- **cli.rs**: clap `Cli` / `Command` definitions, `init`/`validate` config-path resolution (`validate` uses run discovery), run config discovery (`run_config`: `--config` → cwd root; else nearest `ci-tui.yaml` from cwd up to the git top-level (cwd only outside a repo), `RunConfig::root` = its dir = project root; cwd-relative `--files` rewritten relative to the exec root in main (docker: it, local: repo root; `git::resolve_cli_files`)), `Cli::override_config` (`--jobs` / `--notify` over config) (main.rs stays thin)
- **commands.rs**: `init` / `validate` subcommands — starter config template (round-trip tested against `load_config`; `detect_base_branch` fills `git.base_branch` (resolving origin/HEAD, local main / master, current branch, `main`; full refs, prefix stripped; written as a YAML scalar, quoted when needed); first line links the versioned release schema)
- **schema.rs**: `ci-tui schema` — config JSON Schema via `schemars` (root `RawCiConfig`); committed at `schema/ci-tui.schema.json`, drift-guarded by a test (`make schema` regenerates), uploaded as a release asset
- **exit.rs**: Process exit code constants (0 pass, 1 checks failed, 2 config, 3 git/env (incl. a stdout write error other than a closed pipe), 130 Ctrl-C); `ConfigError` marker + `code_for()` map errors escaping `run()` to 2 or 3
- **filter.rs**: `--only` / `--group` — narrows `CiConfig` right after load (so TUI refresh, simple, fix, list share the subset); unknown ids → exit 2 listing valid ones; empty groups dropped (no `pre_commands`); triggers still apply
- **fix.rs**: Auto-fix mode (`--fix` flag) — runs fix commands for matched checks (`run_fix_command_with_executor` → `runner::execute_command_with_executor` with the check's `service` / `env` / `timeout`, same as TUI `x`; a failed / timed-out fix prints `✗ <id> failed|timed out <duration>` + `simple::format_failed_check`: stdout, then stderr; `Fix command '<id>' failed with no output` when both hold only whitespace / the runner's truncation marker, `runner::is_truncation_marker`; a timeout where `ExecTarget::runs_in_exec` (compose, running container: `docker exec` cannot be stopped) sets `FixSummary::stopped_by`: ⚠ warning, remaining fixes `⊘ not run` (`not_run_count`, later groups too), no verification, exit 1); after all fixes, passing fixes' checks that `select_checks` selected as non-on-demand re-run via `CheckRunner::run_checks` (`--no-verify` skips). No fix ran → `no_fix_message` (yellow, exit 0): config has none / selection has none (`fix::run`'s `filtered_out`: `--only` / `--group` left out every fix command the loaded config has; main counts before and after `filter::apply`) / `N check(s) with a fix command, no eligible files for {files}` (`FixSummary::fix_checks`, counted after narrowing; only `{files}` fixes are skipped: no match, or only deleted / `files_filter`-dropped matches). `run` returns the exit code; a failed print stops the run (`?` on `Printed`; verify `try_join!` drops the runner run, killing its checks): closed pipe → 0 / 1 from the fixes / verifications counted so far (`VerifyTally` counts each event before it prints; after a failed print it counts what `rx` still holds and the result-less checks of groups with a `Failed` pre-command as not run), else `StdoutError` → exit 3. TUI `x`/`X` verify one at a time, no git refresh (`verify_fixes` in ui/mod.rs)
- **list.rs**: `--list` / `--dry-run` — per-check run/on-demand/skipped decision plus reason, from the same `Selection` evaluation `determine_checks` uses; executes nothing
- **preflight.rs**: Docker startup checks (`run_with`, executor-injectable). Fatal (Err → exit 3, not `ConfigError`), only when non-on-demand checks / fix commands would run in docker mode (`docker_needed`), in order: plain image `mount_vars_set` (`ImageConfig::non_utf8_mount_vars`: `${VAR}`s with a non-UTF-8 value, any section, checked first; `ImageConfig::blank_mount_vars`: unset / empty `${VAR}`s of `volume_mount` sections (split on `:`) they leave empty, all named; `NAME=$PWD` hint only for a var that is the whole source; no docker command), `docker_reachable()` — `docker version` probe (10s timeout), compose `compose_services` — `docker compose --project-directory <dir> --profile '*' config --services` in the exec root (same timeout; failure → `docker compose config` failed + first stderr line, cause not assumed; profiled services count) must list every service of the selected checks (on-demand too) and their groups' non-`host` pre-commands. Non-fatal: `docker_warnings()` when changed files won't resolve where selected checks run (`runner::resolve_service` once per service: running → exec probe of exec-root-relative path vs container WORKDIR; stopped → none, compose supplies volumes; plain image without `volume_mount` or mounted away from `docker.work_dir`)
- **simple.rs**: Non-TUI console output mode for CI pipelines; takes `report::ReportOptions`. `SimpleRun` (shared by `run` / test-facing `run_with_executor`): per group cache split, then group setup via `CheckRunner::run_group_setup` (only with a non-on-demand, non-cached check; checks run through the runner's executor) → `Err(SetupFailure)` blocks the group's runnable checks (`CheckResult::blocked`, `group_reason`; line `⊘ <id> not run`), `run_group` sets `stopped: Option<RunStop>` (`Aborted` on `aborts`, or the first `RunStop::after` of a ran check in input order) → later groups' checks blocked with `RunStop::reason`, their pre-commands printed skipped; groups with nothing cached or runnable print no header (no `::group::`); summary (`format_summary`): nothing ran (`results` empty, checks selected) → neutral `report::nothing_ran_text` (`0 of N checks ran (S skipped, O on-demand) — see --list`, exit 0), else `report::not_run_suffix` appended to the outcome line; pre-command lines from `report::format_pre_command_event` (shared with `--fix` verify) on stdout, stderr (`ceprint!`) when no text there. Every stdout print returns `Printed`; the first failure stops the run (noticed at the next write, not while checks run; `setup` `try_join!` drops the running pre-command (a `docker exec` one keeps running in its container), unless a `Failed` pre-command outcome was received: then its `SetupFailure` is awaited, events drained unprinted, the group's checks recorded blocked; no later group, no summary): `exit_code` → closed pipe: 0 / 1 from the results so far, else `StdoutError` (exit 3); the `--output` report is still written, `Summary::cut_off` (`incomplete`, `not_run`: `Decision::Run` checks without a result, JSON status `not_run`, JUnit skipped). Stderr via `ceprint!` / `main`'s `stderr_line!` (never panics). `--list` / `init` / `validate` / `schema` print via `main::print_stdout` (closed pipe → 0, else exit 3)
- **report.rs**: `--format text|json|junit` (json / junit imply simple; conflict with `--list` / `--fix` / `--watch` / `--exit-on-finish`, checked in `cli::report_flag_error`) and `--output <file>` (needs json / junit; then stdout keeps text; `ReportOptions::new` removes an old file up front). `Summary` also counts selected checks by `CheckToRun::decision()` (`skipped`, `on_demand`; `total` = results; JUnit unaffected); `Report::json` (`version: 1`, `deleted_files`, `status_name` snake_case statuses, per-check `allow_failure`, `summary.warnings`) / `Report::junit` (hand-rolled XML, `xml()` escapes + drops invalid control chars; allowed failure → `<skipped message="allowed failure: ..">`, counted as skipped), written by `ReportOptions::write`; `simple::run` returns the exit code (failed checks → 1 even if the write fails; a panicked parallel check task counts as failed); `Summary::cut_off` after a stdout write error: `summary.incomplete` / `not_run`, result-less `Decision::Run` checks listed as `not_run` (JUnit `<skipped message="not run: ..."/>`, in `tests` / `skipped`). `GITHUB_ACTIONS=true` + text on stdout → `::group::` per group, `::error title=<id>::` per failed check (`::warning` for allowed) in the summary
- **utils/**: Shared helpers — `docker.rs` (Docker command building), `time.rs` (duration formatting), `process.rs` (`run_with_timeout`: helper process with stdin, killed after a timeout; `--watch`'s `git check-ignore` and `git diff`)

## Config File Structure

The tool expects a YAML config with:
- `runner`: `docker` (default) or `local` — where checks execute
- `docker.project_dir`: Path for `docker compose --project-directory` (required in compose mode, i.e. without `docker.image`)
- `docker.service`: Default compose service (compose mode only; default `app`; checks / pre-commands override with `service`)
- `docker.image`: plain-image mode — every command is `docker run` of it (with `volume_mount` / `work_dir` / `user`, allowed only here); mount (`${VAR}` expanded by ci-tui, unset → empty, non-UTF-8 → exit 3), work_dir and image shell-quoted: one argument each, no other shell expansion (#313); no compose; `docker.project_dir` / `docker.service` and check / pre-command `service` rejected
- `docker.user`: plain-image only, `docker run --user`; `host` = ci-tui's real uid:gid (`utils::docker::host_user`)
- `local.shell` / `local.env`: Shell and env vars for `runner: local` (docker section optional/ignored in this mode, but validated if present)
- `git.base_branch` / `git.fallback_branch`: For change detection
- `file_patterns`: Named regex patterns with optional colors
- `checks`: Groups containing check definitions with triggers
- `ignore_patterns`: Regex patterns for files to exclude from change detection
- Pre-command `on_failure`: `abort` (default; group + later groups not run), `skip_group`, `continue` (ignored: TUI `PreCommandStatus::Ignored`, yellow ⚠, no warning / jump target, setup counts done). TUI, `--simple` and `--fix`. Blocked checks fail `not_run` (`ResultCache::record` skips them: cached pass stays), exit code from check results only, rows not run `Skipped` with the reason; footer set by `handle_message` (runner `Failed` outcome: run aborted / group skipped) or on a single run's not-run result (check not run). `--watch`: runner-owed save of a blocked check starts at run end
- Group `stop_on_failure: true`: a check of the group that ran and failed as `Severity::Error` (not `allow_failure`, cancelled or blocked) stops the run after the group finishes (parallel siblings finish); later groups blocked like `on_failure: abort` (reason `Not run: run stopped by failed check ...`, TUI footer `Check `<id>` (<group>) failed: run stopped`). TUI full runs (initial, `R`), `--simple`, `--fix` verify; never single runs (`r` / `t` / watch / `x`)
- Check `allow_failure: true`: its failure / timeout is a warning (yellow, `N warning(s)` in summaries, JSON `summary.warnings`, junit skipped, `::warning`), not exit 1. Status stays `Failed` / `TimedOut` (`is_failure()`: filter, `n`/`N`, fix unchanged; run-end jump prefers real failures). Each result classified once as `checks::Severity` (`Ok` / `Warning` / `Error`; `Severity::of(result, allow_failure)`, `CheckToRun::severity`, `severity_in` looks the check up by id) and passed to counters / formatters. `CheckResult::not_run` (`CheckResult::blocked`: pre-command blocked it, fix verify never reported; simple panicked task) is always `Error`, so a check a failed group pre-command blocked still exits 1
- `max_parallel`: Cap on concurrent checks in `parallel: true` groups (top-level and per group, >= 1; group can only lower it; default CPU count)
- `--jobs N` / `-j N`: CLI override of top-level `max_parallel`
- Discovery (no `--config`): nearest `ci-tui.yaml` from cwd up to the repo root; runs from its dir (`validate` checks the same file)
- `ci-tui.local.yaml` (next to the config, user-gitignored): personal overrides of `docker.service`, `docker.env`, `local.env`, `max_parallel`, `notify` only (`docker.*` ignored without a `docker:` section); precedence base < local < CLI flags
- `notify`: TUI bell + OSC 9 desktop notification when a full run finishes (default false; `--notify` also enables). `--exit-on-finish`: TUI quits after the run, exit 0 / 1
- `--format json|junit` / `--output <file>` (CLI only): simple-mode reports (see report.rs)
- `--watch` (CLI only, no config key): TUI re-runs checks affected by file saves until quit (see watch.rs)
