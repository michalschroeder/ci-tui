//! `--list` / `--dry-run`: explain which checks would run and why, without
//! executing anything.
//!
//! Evaluates each check once via [`Selection`] — the same evaluation
//! `determine_checks` uses — and derives both decision and reasons from it.

use crate::cache::{stamp_keys, ResultCache};
pub use crate::checks::Decision;
use crate::checks::{
    process_check, CheckFiles, CheckToRun, DiscoveryOutcome, FilePatternEval, Selection,
};
use crate::config::{CheckDefinition, CiConfig};
use crate::git::{self, ChangedFiles};
use std::fmt::Write;
use std::path::Path;

/// Label for checks `determine_checks` drops (never shown in TUI / simple mode).
const EXCLUDED_LABEL: &str = "excluded";
/// Label for `Run` checks the result cache would serve instead
const CACHED_LABEL: &str = "cached";

/// One configured check with its decision and the reasons behind it.
#[derive(Debug, Clone)]
pub struct CheckExplanation {
    /// Group key (config order)
    pub group: String,
    /// Check key
    pub id: String,
    /// Display name
    pub name: String,
    /// `None`: excluded from the run entirely (empty `triggers` block)
    pub decision: Option<Decision>,
    /// Human-readable reasons, one per evaluated trigger
    pub reasons: Vec<String>,
    /// `Run`, but unchanged since its last pass: served from the result
    /// cache (see [`mark_cached`])
    pub cached: bool,
}

/// Explain every configured check, in config group order.
pub fn explain_checks(
    config: &CiConfig,
    changed_files: &ChangedFiles,
    project_root: &Path,
) -> Vec<CheckExplanation> {
    explain_checks_cached(
        config,
        changed_files,
        project_root,
        &ResultCache::disabled(),
    )
}

/// [`explain_checks`] with the `Run` checks `cache` finds unchanged since
/// their last pass marked cached, keyed from the same evaluation (test
/// discovery runs once per check)
pub fn explain_checks_cached(
    config: &CiConfig,
    changed_files: &ChangedFiles,
    project_root: &Path,
    cache: &ResultCache,
) -> Vec<CheckExplanation> {
    let mut checks = Vec::new();
    let mut explained: Vec<CheckExplanation> = config
        .groups()
        .flat_map(|(group, g)| g.checks.iter().map(move |(id, check)| (group, id, check)))
        .map(|(group, id, check)| {
            let (reasons, to_run) =
                explain(config, changed_files, project_root, (group, id), check);
            let explanation = CheckExplanation {
                group: group.to_string(),
                id: id.clone(),
                name: check.name.clone(),
                decision: to_run.as_ref().map(CheckToRun::decision),
                reasons,
                cached: false,
            };
            checks.extend(to_run);
            explanation
        })
        .collect();
    if cache.keys_checks() && cache.reads() {
        stamp_keys(&mut checks, config, changed_files, project_root);
        let (fresh, _) = cache.split_fresh(&checks);
        let ids: Vec<&str> = fresh.iter().map(|c| c.id()).collect();
        mark_cached(&mut explained, &ids);
    }
    explained
}

/// Mark the `Run` checks among `ids` (fresh in the result cache) as cached,
/// so the report matches what a real run executes
pub fn mark_cached(explained: &mut [CheckExplanation], ids: &[&str]) {
    let fresh = |e: &&mut CheckExplanation| {
        e.decision == Some(Decision::Run) && ids.contains(&e.id.as_str())
    };
    for e in explained.iter_mut().filter(fresh) {
        e.cached = true;
        e.reasons
            .push("unchanged since its last pass: result cached (--no-cache runs it)".to_string());
    }
}

/// One reason per configured trigger, plus the check a run would get
/// (`None`: excluded) for the `(group, id)` check
fn explain(
    config: &CiConfig,
    changed_files: &ChangedFiles,
    project_root: &Path,
    (group, id): (&str, &str),
    check: &CheckDefinition,
) -> (Vec<String>, Option<CheckToRun>) {
    let selection = Selection::evaluate(config, changed_files, project_root, check);
    let mut reasons = selection_reasons(&selection);
    let to_run = process_check(selection, group, id, check);
    let waits = |c: &&CheckToRun| c.decision() == Decision::OnDemand;
    if let Some(run) = to_run.as_ref().filter(waits) {
        // `CheckFiles::OnDemand` only comes from `on_demand: true`
        let cause = if run.files == CheckFiles::OnDemand {
            "on_demand: "
        } else {
            ""
        };
        reasons.push(format!("{cause}manual trigger only ('t' in TUI)"));
    }
    (reasons, to_run)
}

/// One reason per evaluated trigger. For an `on_demand` check (it waits for
/// `t` whatever matched) only the match facts, no run / skip fallback.
fn selection_reasons(selection: &Selection) -> Vec<String> {
    let Selection::Triggered(eval) = selection else {
        let reason = if selection.on_demand() {
            "no triggers"
        } else {
            "no triggers: always runs"
        };
        return vec![reason.to_string()];
    };
    let mut reasons = Vec::new();

    if let Some(fp) = &eval.file_pattern {
        reasons.push(file_pattern_reason(fp, eval.filter_fallback()));
    }

    if let Some(discovery) = &eval.discovery {
        reasons.push(discovery_reason(
            &discovery.config.source_pattern,
            &sources_text(&discovery.sources, &discovery.deleted),
            &discovery.outcome,
            eval.file_pattern_matched() || eval.on_demand(),
        ));
        reasons.extend(discovery.warnings.iter().map(|w| format!("warning: {w}")));
    }

    let dropped = eval.filtered_out();
    if let Some(filter) = eval.files_filter.filter(|_| !dropped.is_empty()) {
        reasons.push(format!(
            "files_filter `{}` dropped: {}",
            filter.as_str(),
            dropped.join(", ")
        ));
    }

    if reasons.is_empty() {
        reasons.push(
            "empty triggers block (no file_pattern / test_discovery): never runs".to_string(),
        );
    }
    reasons
}

/// Reason for a `file_pattern` trigger: the files kept for `{files}` (or
/// that `files_filter` dropped every changed one), the deleted matches, and
/// the no-files `fallback` when nothing is left for `{files}`
fn file_pattern_reason(fp: &FilePatternEval, fallback: Option<CheckFiles>) -> String {
    let FilePatternEval {
        key,
        kept,
        dropped,
        deleted,
    } = fp;
    let deleted = deleted.join(", ");
    let mut reason = if !kept.is_empty() {
        format!("file_pattern `{key}` matched: {}", kept.join(", "))
    } else if !dropped.is_empty() {
        format!("file_pattern `{key}`: every changed match dropped by files_filter")
    } else if !deleted.is_empty() {
        format!("file_pattern `{key}` matched deleted: {deleted}")
    } else {
        return format!("file_pattern `{key}`: no changed file matched");
    };
    if !deleted.is_empty() && !(kept.is_empty() && dropped.is_empty()) {
        reason += &format!("; deleted: {deleted}");
    }
    reason
        + match fallback {
            Some(CheckFiles::RunAll) => "; runs full command (no {files})",
            Some(CheckFiles::SkippedNoMatch) => "; command needs {files}",
            // Never a no-files fallback
            Some(CheckFiles::Files(_) | CheckFiles::OnDemand) | None => "",
        }
}

/// Discovery sources for a reason: `a, b`, deleted ones marked
/// (`a, deleted: c`)
fn sources_text(sources: &[&str], deleted: &[&str]) -> String {
    let mut parts: Vec<String> = sources.iter().map(|s| s.to_string()).collect();
    if !deleted.is_empty() {
        parts.push(format!("deleted: {}", deleted.join(", ")));
    }
    parts.join(", ")
}

/// Reason for a `test_discovery` trigger (`sources`: [`sources_text`]).
/// With `decided` (a file_pattern match or `on_demand` decides the run)
/// no-tests fallbacks don't apply.
fn discovery_reason(key: &str, sources: &str, outcome: &DiscoveryOutcome, decided: bool) -> String {
    let no_tests = |fallback: &str| match decided {
        true => "no tests found".to_string(),
        false => format!("no tests found; {fallback}"),
    };
    let detail = match outcome {
        DiscoveryOutcome::NoSources => {
            return format!("test_discovery `{key}`: no changed file matched")
        }
        DiscoveryOutcome::TestsFound(tests) => format!("discovered tests: {}", tests.join(", ")),
        DiscoveryOutcome::NoTestsRunAll => no_tests("runs full command (no {files})"),
        DiscoveryOutcome::NoTestsSkip => no_tests("command needs {files}"),
    };
    format!("test_discovery `{key}` ({sources}): {detail}")
}

/// Render the full `--list` report: base ref, changed files, deleted
/// files (when any), checks by group.
///
/// `base_override` is the `--base` value, if given.
pub fn render(
    config: &CiConfig,
    changed_files: &ChangedFiles,
    base_override: Option<&str>,
    explained: &[CheckExplanation],
) -> String {
    let mut out = String::new();
    // `write!` into a String cannot fail.
    let _ = writeln!(
        out,
        "Base ref: {}",
        base_ref_line(config, changed_files, base_override)
    );

    let files = &changed_files.files;
    if files.is_empty() {
        out.push_str("Changed files (0): none\n");
    } else {
        write_paths(&mut out, "Changed files", files);
    }
    let deleted = &changed_files.deleted;
    if !deleted.is_empty() {
        write_paths(&mut out, "Deleted files", deleted);
    }

    for (group, group_config) in config.groups() {
        let _ = writeln!(out, "\n{}", group_config.display_name(group));
        for e in explained.iter().filter(|e| e.group == group) {
            render_check(&mut out, e);
        }
    }

    let count = |d: Decision| explained.iter().filter(|e| e.decision == Some(d)).count();
    let cached = explained.iter().filter(|e| e.cached).count();
    let _ = writeln!(
        out,
        "\n{} run, {cached} cached, {} on-demand, {} skipped (nothing executed)",
        count(Decision::Run) - cached,
        count(Decision::OnDemand),
        count(Decision::Skipped)
    );
    out
}

/// `<title> (N):` and one indented line per path
fn write_paths(out: &mut String, title: &str, paths: &[String]) {
    let _ = writeln!(out, "{title} ({}):", paths.len());
    for path in paths {
        let _ = writeln!(out, "  {path}");
    }
}

/// Decision line plus one indented line per reason.
fn render_check(out: &mut String, e: &CheckExplanation) {
    let label = match e.decision {
        _ if e.cached => CACHED_LABEL.to_string(),
        Some(d) => d.to_string(),
        None => EXCLUDED_LABEL.to_string(),
    };
    let _ = writeln!(out, "  {label:<10} {}  {}", e.id, e.name);
    for reason in &e.reasons {
        let _ = writeln!(out, "      - {reason}");
    }
}

/// Base ref plus where it came from: `--files`, `--staged`, `--base`, or config resolution.
fn base_ref_line(
    config: &CiConfig,
    changed_files: &ChangedFiles,
    base_override: Option<&str>,
) -> String {
    if changed_files.is_cli_files() {
        return "none (git bypassed: --files)".to_string();
    }
    if changed_files.is_staged() {
        return "none (git index: --staged)".to_string();
    }
    let base_ref = &changed_files.base_ref;
    if base_override.is_some() {
        return format!("{base_ref} (--base)");
    }
    let branch = &config.git.base_branch;
    let [origin, local, _fallback] = git::base_ref_candidates(&config.git);
    if *base_ref == origin || *base_ref == local {
        format!("{base_ref} (git.base_branch `{branch}`)")
    } else {
        format!("{base_ref} (fallback: git.base_branch `{branch}` not found)")
    }
}
