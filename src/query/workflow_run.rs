//! Query-layer helper: name → WorkflowId reverse index for `workflow_run` resolution.
//!
//! Per the GitHub Actions spec (Events that trigger workflows — workflow_run section),
//! `workflow_run.workflows: [Foo]` matches by the **display name** (`name:` field) of the
//! target workflow. When a workflow omits `name:`, GitHub Actions uses the relative path
//! (e.g. `.github/workflows/build.yml`) as the effective name.
//!
//! Each entry is a filter pattern (`*`, `**`, `?`, `+`, `!`, `\` escape), so one entry
//! can match several workflows. The list is evaluated like a branch filter: a later
//! `!`-prefixed entry removes names that earlier entries matched.
//!
//! Name collisions (multiple workflows sharing the same `name:`) are allowed; the index
//! therefore maps one name to a `Vec<WorkflowId>`.
//!
//! Spec sources:
//! - Events that trigger workflows —
//!   https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_run
//! - Workflow syntax — https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#onworkflow_runworkflows

use crate::ir::{compile_filter_pattern, EventExtras, EventKind, Ir, WorkflowId};
use std::collections::BTreeMap;

/// A reverse index from workflow display name → matching `WorkflowId`s.
///
/// Built lazily from an `Ir` reference via [`build_index`]. Multiple workflows
/// may share the same display name (collisions are permitted by GA), hence the
/// `Vec<WorkflowId>` value.
pub type WorkflowRunIndex<'ir> = BTreeMap<String, Vec<&'ir WorkflowId>>;

/// One dangling entry: `(declaring_workflow_id, workflows_entry)`.
pub type WorkflowRunNameRef<'ir> = (&'ir WorkflowId, &'ir str);

/// The outcome of evaluating one `workflow_run.workflows` list.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WorkflowRunResolution<'ir, 'p> {
    /// Workflows the list selects, in index (name) order.
    pub matched: Vec<&'ir WorkflowId>,
    /// Positive entries that match no local workflow name, including entries
    /// whose pattern syntax is malformed. `!` entries are never listed: they
    /// only subtract, so matching nothing is not a wiring mistake, and a
    /// malformed `!` entry subtracts nothing.
    pub unmatched: Vec<&'p str>,
}

/// Build a name → `WorkflowId` reverse index for `workflow_run` resolution.
///
/// For each workflow in `ir`:
/// - If `workflow.name` is `Some(n)`, the entry key is `n`.
/// - If `workflow.name` is `None`, the entry key is `workflow.id.0` (the
///   relative path), matching GitHub Actions' default-name behaviour.
///
/// The returned map is a `BTreeMap` so iteration order is deterministic.
pub fn build_index(ir: &Ir) -> WorkflowRunIndex<'_> {
    let mut index: WorkflowRunIndex<'_> = BTreeMap::new();
    for wf in &ir.workflows {
        let key = wf.name.as_deref().unwrap_or(&wf.id.0).to_string();
        index.entry(key).or_default().push(&wf.id);
    }
    index
}

/// Resolve one trigger's `workflow_run.workflows` list against `index`.
///
/// This is the canonical resolution helper; callers in `mermaid` and `wiring`
/// should call this rather than re-implementing name matching.
pub fn resolve_workflows<'ir, 'p>(
    index: &WorkflowRunIndex<'ir>,
    patterns: &'p [String],
) -> WorkflowRunResolution<'ir, 'p> {
    // A malformed pattern compiles to `None` and matches nothing, which
    // surfaces it as an unmatched entry instead of a stderr warning per name.
    let compiled: Vec<(bool, &'p str, Option<regex::Regex>)> = patterns
        .iter()
        .map(|p| match p.strip_prefix('!') {
            Some(neg) => (true, p.as_str(), compile_filter_pattern(neg).ok()),
            None => (false, p.as_str(), compile_filter_pattern(p).ok()),
        })
        .collect();

    let mut out = WorkflowRunResolution::default();
    for (name, ids) in index {
        let mut hit = false;
        for (negated, _, re) in &compiled {
            if re.as_ref().is_some_and(|re| re.is_match(name)) {
                hit = !negated;
            }
        }
        if hit {
            out.matched.extend(ids.iter().copied());
        }
    }
    for (negated, raw, re) in &compiled {
        if *negated {
            continue;
        }
        let matches_any = re
            .as_ref()
            .is_some_and(|re| index.keys().any(|name| re.is_match(name)));
        if !matches_any {
            out.unmatched.push(raw);
        }
    }
    out
}

/// Collect every `workflow_run.workflows` entry across `ir` that matches no
/// local workflow, as `(declaring_workflow_id, entry)` pairs for wiring.
pub fn dangling_workflow_run_names<'ir>(
    ir: &'ir Ir,
    index: &WorkflowRunIndex<'ir>,
) -> Vec<WorkflowRunNameRef<'ir>> {
    let mut dangling: Vec<WorkflowRunNameRef<'ir>> = Vec::new();
    for wf in &ir.workflows {
        for trigger in &wf.triggers {
            if trigger.event != EventKind::WorkflowRun {
                continue;
            }
            if let Some(EventExtras::WorkflowRun { workflows }) = &trigger.extras {
                for name in resolve_workflows(index, workflows).unmatched {
                    dangling.push((&wf.id, name));
                }
            }
        }
    }
    dangling
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{EventKind, TriggerSpec, Workflow, WorkflowId};
    use crate::ir::{Ir, SourcePos};
    use std::path::PathBuf;

    fn make_ir(workflows: Vec<Workflow>) -> Ir {
        Ir {
            schema_version: 3,
            root: PathBuf::from("/tmp/test"),
            workflows,
            actions: vec![],
            external_actions: vec![],
        }
    }

    fn wf_named(id: &str, name: Option<&str>) -> Workflow {
        Workflow {
            id: WorkflowId(id.into()),
            source: SourcePos {
                file: PathBuf::new(),
                line: None,
            },
            name: name.map(|s| s.to_string()),
            run_name: None,
            triggers: vec![TriggerSpec::bare(EventKind::Push)],
            jobs: vec![],
            permissions: None,
            defaults: None,
            env: Default::default(),
            concurrency: None,
            expressions: Vec::new(),
            annotations: vec![],
            jobs_end_line: None,
        }
    }

    fn wf_workflow_run(id: &str, name: Option<&str>, upstream_names: Vec<&str>) -> Workflow {
        use crate::ir::{EventExtras, RefFilter};
        Workflow {
            id: WorkflowId(id.into()),
            source: SourcePos {
                file: PathBuf::new(),
                line: None,
            },
            name: name.map(|s| s.to_string()),
            run_name: None,
            triggers: vec![crate::ir::TriggerSpec {
                event: EventKind::WorkflowRun,
                branches: RefFilter::None,
                tags: RefFilter::None,
                paths: RefFilter::None,
                types: None,
                extras: Some(EventExtras::WorkflowRun {
                    workflows: upstream_names.into_iter().map(|s| s.to_string()).collect(),
                }),
            }],
            jobs: vec![],
            permissions: None,
            defaults: None,
            env: Default::default(),
            concurrency: None,
            expressions: Vec::new(),
            annotations: vec![],
            jobs_end_line: None,
        }
    }

    #[test]
    fn build_index_uses_name_field() {
        let ir = make_ir(vec![wf_named(".github/workflows/ci.yml", Some("CI"))]);
        let idx = build_index(&ir);
        assert!(
            idx.contains_key("CI"),
            "index must contain display name key"
        );
        assert!(
            !idx.contains_key(".github/workflows/ci.yml"),
            "path key must not appear when name is set"
        );
    }

    #[test]
    fn build_index_falls_back_to_path_when_no_name() {
        let ir = make_ir(vec![wf_named(".github/workflows/ci.yml", None)]);
        let idx = build_index(&ir);
        assert!(
            idx.contains_key(".github/workflows/ci.yml"),
            "path key must be present as fallback"
        );
    }

    #[test]
    fn build_index_handles_name_collision() {
        let ir = make_ir(vec![
            wf_named(".github/workflows/a.yml", Some("CI")),
            wf_named(".github/workflows/b.yml", Some("CI")),
        ]);
        let idx = build_index(&ir);
        assert_eq!(
            idx["CI"].len(),
            2,
            "both workflows should be in the CI bucket"
        );
    }

    fn patterns(ps: &[&str]) -> Vec<String> {
        ps.iter().map(|s| s.to_string()).collect()
    }

    fn matched_ids<'a>(r: &WorkflowRunResolution<'a, '_>) -> Vec<&'a str> {
        r.matched.iter().map(|id| id.0.as_str()).collect()
    }

    #[test]
    fn resolve_workflows_literal_name() {
        let ir = make_ir(vec![wf_named(".github/workflows/build.yml", Some("Build"))]);
        let idx = build_index(&ir);
        let ps = patterns(&["Build"]);
        let r = resolve_workflows(&idx, &ps);
        assert_eq!(matched_ids(&r), vec![".github/workflows/build.yml"]);
        assert!(r.unmatched.is_empty());
    }

    #[test]
    fn resolve_workflows_reports_unknown_name() {
        let ir = make_ir(vec![wf_named(".github/workflows/build.yml", Some("Build"))]);
        let idx = build_index(&ir);
        let ps = patterns(&["Nonexistent"]);
        let r = resolve_workflows(&idx, &ps);
        assert!(r.matched.is_empty());
        assert_eq!(r.unmatched, vec!["Nonexistent"]);
    }

    #[test]
    fn resolve_workflows_glob_matches_several_names() {
        let ir = make_ir(vec![
            wf_named(".github/workflows/build-linux.yaml", Some("Build Linux")),
            wf_named(".github/workflows/build-macos.yaml", Some("Build macOS")),
            wf_named(".github/workflows/notify.yaml", Some("Notify")),
        ]);
        let idx = build_index(&ir);
        let ps = patterns(&["Build*"]);
        let r = resolve_workflows(&idx, &ps);
        assert_eq!(
            matched_ids(&r),
            vec![
                ".github/workflows/build-linux.yaml",
                ".github/workflows/build-macos.yaml"
            ]
        );
        assert!(r.unmatched.is_empty());
    }

    #[test]
    fn resolve_workflows_negation_subtracts_earlier_matches() {
        let ir = make_ir(vec![
            wf_named(".github/workflows/build-linux.yaml", Some("Build Linux")),
            wf_named(".github/workflows/build-macos.yaml", Some("Build macOS")),
        ]);
        let idx = build_index(&ir);
        let ps = patterns(&["Build*", "!Build macOS", "!Nothing*"]);
        let r = resolve_workflows(&idx, &ps);
        assert_eq!(matched_ids(&r), vec![".github/workflows/build-linux.yaml"]);
        assert!(
            r.unmatched.is_empty(),
            "negated entries never count as unmatched"
        );
    }

    #[test]
    fn resolve_workflows_escaped_special_chars_match_literally() {
        let ir = make_ir(vec![
            wf_named(".github/workflows/cpp.yaml", Some("Build C++")),
            wf_named(".github/workflows/c.yaml", Some("Build C")),
        ]);
        let idx = build_index(&ir);
        let ps = patterns(&["Build C\\+\\+"]);
        let r = resolve_workflows(&idx, &ps);
        assert_eq!(matched_ids(&r), vec![".github/workflows/cpp.yaml"]);
    }

    #[test]
    fn resolve_workflows_malformed_pattern_is_unmatched() {
        let ir = make_ir(vec![wf_named(".github/workflows/a.yaml", Some("Build [x"))]);
        let idx = build_index(&ir);
        let ps = patterns(&["Build [x"]);
        let r = resolve_workflows(&idx, &ps);
        assert!(r.matched.is_empty());
        assert_eq!(r.unmatched, vec!["Build [x"]);
    }

    #[test]
    fn resolve_workflows_star_does_not_cross_slash_in_path_names() {
        let ir = make_ir(vec![wf_named(".github/workflows/nightly.yml", None)]);
        let idx = build_index(&ir);
        let star = patterns(&["*nightly.yml"]);
        assert!(resolve_workflows(&idx, &star).matched.is_empty());
        let globstar = patterns(&["**/nightly.yml"]);
        assert_eq!(
            matched_ids(&resolve_workflows(&idx, &globstar)),
            vec![".github/workflows/nightly.yml"]
        );
    }

    #[test]
    fn dangling_lists_only_unresolvable_entries() {
        let downstream_id = ".github/workflows/downstream.yml";
        let ir = make_ir(vec![
            wf_named(".github/workflows/trigger.yml", Some("Trigger")),
            wf_workflow_run(downstream_id, Some("Downstream"), vec!["Trigger", "Ghost"]),
        ]);
        let idx = build_index(&ir);
        let dangling = dangling_workflow_run_names(&ir, &idx);

        assert_eq!(dangling.len(), 1, "Ghost is dangling");
        assert_eq!(dangling[0].1, "Ghost");
        assert_eq!(dangling[0].0 .0, downstream_id);
    }

    #[test]
    fn resolve_workflows_via_path_fallback() {
        // When upstream has no name:, the path acts as the key.
        let upstream_path = ".github/workflows/nightly.yml";
        let ir = make_ir(vec![
            wf_named(upstream_path, None),
            wf_workflow_run(".github/workflows/consumer.yml", None, vec![upstream_path]),
        ]);
        let idx = build_index(&ir);
        let ps = patterns(&[upstream_path]);
        assert_eq!(
            matched_ids(&resolve_workflows(&idx, &ps)),
            vec![upstream_path]
        );
    }
}
