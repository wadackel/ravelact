use crate::expr::{context_accesses, template_expressions, Segment};
use crate::ir::*;
use crate::query::walk::{for_each_outgoing_edge, Edge, Node};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrphanResult {
    /// Reusable workflows (those with `on.workflow_call`) that no entry-point
    /// workflow transitively reaches.
    pub unused_workflows: Vec<WorkflowId>,
    /// Local action manifests (composite / JavaScript / Docker) that no caller
    /// references. The kind is carried alongside the id so downstream consumers
    /// (CLI text label, JSON output) can distinguish action kinds without
    /// re-reading the IR. Mirrors `ImpactResult.actions` shape.
    pub unused_actions: Vec<(ActionId, ActionKind)>,
    /// `(callee_id, input_name)` for declared inputs whose callee body never
    /// references them. Only callees with a `workflow_call` trigger (workflows)
    /// or `runs.using: composite` (actions) are scanned. An access that may
    /// read any input (`${{ inputs[var] }}`) counts as a use of every input.
    pub unreferenced_inputs: Vec<(String, String)>,
    /// `(callee_id, output_name)` for declared outputs that no caller
    /// references via `needs.<job>.outputs.<X>` (workflow callees) or
    /// `steps.<id>.outputs.<X>` in the callsite's own job (composite
    /// callees). A workflow callee's output also counts when the caller
    /// forwards it through `jobs.<job>.outputs.<X>` in its own
    /// `on.workflow_call.outputs`. Only callees that have at least one local
    /// callsite are scanned. Index (`outputs['X']`), filter
    /// (`needs.*.outputs.X`) and whole-object reads count too.
    pub unused_outputs: Vec<(String, String)>,
}

pub fn orphans(ir: &Ir) -> OrphanResult {
    let wf_lookup: HashMap<&str, &Workflow> =
        ir.workflows.iter().map(|w| (w.id.0.as_str(), w)).collect();
    let act_lookup: HashMap<&str, &LocalAction> =
        ir.actions.iter().map(|c| (c.id.0.as_str(), c)).collect();

    // Reachability BFS from every entry-point workflow.
    let mut reachable_wf: HashSet<String> = HashSet::new();
    let mut reachable_action: HashSet<String> = HashSet::new();

    let mut queue: VecDeque<NodeRef> = VecDeque::new();
    for wf in &ir.workflows {
        if wf.triggers.iter().any(|t| t.is_entry_point()) {
            queue.push_back(NodeRef::Workflow(wf.id.0.clone()));
            reachable_wf.insert(wf.id.0.clone());
        }
    }

    while let Some(node) = queue.pop_front() {
        let walk_node = match &node {
            NodeRef::Workflow(id) => wf_lookup.get(id.as_str()).copied().map(Node::Workflow),
            NodeRef::Action(id) => act_lookup.get(id.as_str()).copied().map(Node::Action),
        };
        let Some(walk_node) = walk_node else {
            continue;
        };
        for_each_outgoing_edge(walk_node, |ctx| match ctx.edge {
            Edge::Annotation(ann) => {
                if let AnnotationResolution::Resolved { target } = &ann.resolution {
                    if reachable_wf.insert(target.0.clone()) {
                        queue.push_back(NodeRef::Workflow(target.0.clone()));
                    }
                }
            }
            Edge::CallsWorkflow(call) => {
                if let WorkflowRef::Local(target) = &call.workflow_ref {
                    if reachable_wf.insert(target.0.clone()) {
                        queue.push_back(NodeRef::Workflow(target.0.clone()));
                    }
                }
            }
            Edge::Uses(uses) => match uses {
                UsesRef::LocalWorkflow(WorkflowId(p)) => {
                    if reachable_wf.insert(p.clone()) {
                        queue.push_back(NodeRef::Workflow(p.clone()));
                    }
                }
                UsesRef::LocalAction(ActionId(p)) => {
                    if reachable_action.insert(p.clone()) {
                        queue.push_back(NodeRef::Action(p.clone()));
                    }
                }
                UsesRef::External { .. } | UsesRef::Docker(_) => {}
            },
        });
    }

    let mut unused_workflows: Vec<WorkflowId> = ir
        .workflows
        .iter()
        .filter(|wf| {
            // Only "reusable" workflows can be orphans (entry-points are always
            // implicitly reachable via their trigger).
            wf.triggers
                .iter()
                .any(|t| t.event == EventKind::WorkflowCall)
                && !wf.triggers.iter().any(|t| t.is_entry_point())
                && !reachable_wf.contains(&wf.id.0)
        })
        .map(|wf| wf.id.clone())
        .collect();
    unused_workflows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut unused_actions: Vec<(ActionId, ActionKind)> = ir
        .actions
        .iter()
        .filter(|c| !reachable_action.contains(&c.id.0))
        .map(|c| (c.id.clone(), c.kind.clone()))
        .collect();
    unused_actions.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));

    // Declared-input / declared-output unused-detection scan phase.
    //
    // Independent of the reachability BFS above. The trigger-based filters
    // embedded in `Workflow::inputs()` / `Workflow::outputs()` (only workflows
    // that declare `on.workflow_call` expose signature) and the composite-only
    // `kind` check gate the scan with these constraints:
    //
    // - `workflow_dispatch`-only workflows are excluded (their `inputs()`
    //   returns `None`).
    // - JS / Docker actions skip the input-reference scan
    //   (`!matches!(c.kind, ActionKind::Composite)`).
    // - An access that may read any input (`inputs[var]`, `toJSON(inputs)`)
    //   counts as a use of every input of that callee.
    //
    // The references come from the `expressions` the parser collected for the
    // workflow, each job and each step (see `Workflow::expressions` for what
    // `on:` contributes), including `if:` conditions written without `${{ }}`.
    let workflow_refs: BTreeMap<&str, ExpressionRefs> = ir
        .workflows
        .iter()
        .map(|w| {
            (
                w.id.0.as_str(),
                scan_expressions(&collect_workflow_expressions(w)),
            )
        })
        .collect();
    let composite_refs: BTreeMap<&str, ExpressionRefs> = ir
        .actions
        .iter()
        .map(|c| {
            (
                c.id.0.as_str(),
                scan_expressions(&collect_composite_expressions(c)),
            )
        })
        .collect();
    // `steps.<id>` reads the steps of the job that holds them, so a composite
    // callsite is matched against its own job's expressions only.
    let job_refs: BTreeMap<(&str, &str), ExpressionRefs> = ir
        .workflows
        .iter()
        .flat_map(|w| {
            w.jobs.iter().map(move |j| {
                (
                    (w.id.0.as_str(), j.id.0.as_str()),
                    scan_expressions(&collect_job_expressions(j)),
                )
            })
        })
        .collect();
    let no_refs = ExpressionRefs::default();

    let mut unreferenced_inputs: Vec<(String, String)> = Vec::new();
    for callee in &ir.workflows {
        let Some(declared) = callee.inputs() else {
            continue;
        };
        let refs = workflow_refs.get(callee.id.0.as_str()).unwrap_or(&no_refs);
        unreferenced_inputs.extend(scan_input_refs(declared, refs, &callee.id.0));
    }
    for callee in &ir.actions {
        if !matches!(callee.kind, ActionKind::Composite) {
            continue;
        }
        let refs = composite_refs.get(callee.id.0.as_str()).unwrap_or(&no_refs);
        unreferenced_inputs.extend(scan_input_refs(&callee.inputs, refs, &callee.id.0));
    }
    unreferenced_inputs.sort();

    let mut unused_outputs: Vec<(String, String)> = Vec::new();
    for callee in &ir.workflows {
        let Some(outputs) = callee.outputs() else {
            continue;
        };
        if outputs.is_empty() {
            continue;
        }
        let callsites = collect_workflow_callsites(ir, &callee.id.0);
        if callsites.is_empty() {
            continue;
        }
        unused_outputs.extend(detect_unused_workflow_outputs(
            callee,
            outputs,
            &callsites,
            &workflow_refs,
        ));
    }
    for callee in &ir.actions {
        if !matches!(callee.kind, ActionKind::Composite) {
            continue;
        }
        if callee.outputs.is_empty() {
            continue;
        }
        let callsites = collect_composite_callsites(ir, &callee.id.0);
        if callsites.is_empty() {
            continue;
        }
        unused_outputs.extend(detect_unused_composite_outputs(
            callee,
            &callsites,
            &job_refs,
            &composite_refs,
        ));
    }
    unused_outputs.sort();

    OrphanResult {
        unused_workflows,
        unused_actions,
        unreferenced_inputs,
        unused_outputs,
    }
}

#[derive(Debug)]
enum NodeRef {
    Workflow(String),
    Action(String),
}

// ---------------------------------------------------------------------------
// Helpers for declared-but-unused signature element detection.
//
// These detect declared signature elements (inputs / outputs) that are not
// consumed across the workflow estate. They run independently of the
// reachability BFS above; iteration is over all workflows / composites in the
// IR, gated by trigger-kind filters: only workflows with `on.workflow_call`
// expose `inputs()` / `outputs()`, and only `runs.using: composite` actions
// participate in the input-reference scan (JS / Docker actions are skipped
// because their inputs are consumed outside YAML).
// ---------------------------------------------------------------------------

/// Every expression body in the workflow: workflow-level fields, each job and
/// each step.
pub(crate) fn collect_workflow_expressions(wf: &Workflow) -> Vec<String> {
    let mut out = wf.expressions.clone();
    for job in &wf.jobs {
        out.extend(collect_job_expressions(job));
    }
    out
}

/// Every expression body in one job: its own fields and each of its steps.
fn collect_job_expressions(job: &Job) -> Vec<String> {
    let mut out = job.expressions.clone();
    for step in &job.steps {
        out.extend(step.expressions.iter().cloned());
    }
    out
}

/// Every expression body in the composite action: its output values and
/// each step.
pub(crate) fn collect_composite_expressions(comp: &LocalAction) -> Vec<String> {
    let mut out = Vec::new();
    for o in &comp.outputs {
        if let Some(v) = o.value.as_ref() {
            out.extend(template_expressions(v).into_iter().map(String::from));
        }
    }
    for step in &comp.steps {
        out.extend(step.expressions.iter().cloned());
    }
    out
}

/// A property name read by an expression, or `Any` when the access may read
/// any of them (`inputs[var]`, `needs.*`, `toJSON(needs.c.outputs)`).
/// Names compare ignoring ASCII case, as the rest of the context lookups do.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Key {
    Any,
    Name(String),
}

impl Key {
    fn of(segment: Option<&Segment>) -> Key {
        match segment {
            Some(Segment::Name(n)) => Key::Name(n.to_ascii_lowercase()),
            _ => Key::Any,
        }
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Key::Any => true,
            Key::Name(n) => n.eq_ignore_ascii_case(name),
        }
    }
}

/// What a set of expressions reads from the `inputs`, `needs`, `jobs` and
/// `steps` contexts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpressionRefs {
    pub(crate) inputs: BTreeSet<Key>,
    /// `(job, output)` read through `needs.<job>.outputs.<output>`.
    pub(crate) needs_outputs: BTreeSet<(Key, Key)>,
    /// `(job, output)` read through `jobs.<job>.outputs.<output>`, which only
    /// `on.workflow_call.outputs.<id>.value` can do.
    pub(crate) jobs_outputs: BTreeSet<(Key, Key)>,
    /// `(step id, output)` read through `steps.<id>.outputs.<output>`.
    pub(crate) steps_outputs: BTreeSet<(Key, Key)>,
}

impl ExpressionRefs {
    pub(crate) fn reads_input(&self, name: &str) -> bool {
        self.inputs.iter().any(|k| k.matches(name))
    }

    pub(crate) fn reads_needs_output(&self, job: &str, output: &str) -> bool {
        self.needs_outputs
            .iter()
            .any(|(j, o)| j.matches(job) && o.matches(output))
    }

    pub(crate) fn reads_job_output(&self, job: &str, output: &str) -> bool {
        self.jobs_outputs
            .iter()
            .any(|(j, o)| j.matches(job) && o.matches(output))
    }

    pub(crate) fn reads_step_output(&self, step: &str, output: &str) -> bool {
        self.steps_outputs
            .iter()
            .any(|(s, o)| s.matches(step) && o.matches(output))
    }
}

/// Scan expression bodies (without `${{ }}`), as held in the IR's
/// `expressions` fields.
pub(crate) fn scan_expressions(exprs: &[String]) -> ExpressionRefs {
    let mut refs = ExpressionRefs::default();
    for access in exprs.iter().flat_map(|e| context_accesses(e)) {
        let root = access.root.as_str();
        if root.eq_ignore_ascii_case("inputs") {
            refs.inputs.insert(Key::of(access.path.first()));
        } else if root.eq_ignore_ascii_case("needs") {
            refs.needs_outputs.extend(output_read(&access.path));
        } else if root.eq_ignore_ascii_case("jobs") {
            refs.jobs_outputs.extend(output_read(&access.path));
        } else if root.eq_ignore_ascii_case("steps") {
            refs.steps_outputs.extend(output_read(&access.path));
        }
    }
    refs
}

/// The `(owner, output)` an access below `needs`, `jobs` or `steps` reads, where the
/// path is `<owner>.outputs.<output>`. A path that stops early or goes through
/// a dynamic index or a filter reads every output there (`toJSON(needs.c)`);
/// one that leaves through another property (`needs.c.result`) reads none.
fn output_read(path: &[Segment]) -> Option<(Key, Key)> {
    if path.is_empty() {
        return Some((Key::Any, Key::Any));
    }
    let owner = Key::of(path.first());
    match path.get(1) {
        Some(Segment::Name(n)) if !n.eq_ignore_ascii_case("outputs") => None,
        Some(Segment::Name(_)) => Some((owner, Key::of(path.get(2)))),
        _ => Some((owner, Key::Any)),
    }
}

/// Detect declared inputs that are not referenced inside the callee body.
/// Returns `Vec<(callee_id, input_name)>`.
pub(crate) fn scan_input_refs(
    declared: &[InputDecl],
    refs: &ExpressionRefs,
    callee_id: &str,
) -> Vec<(String, String)> {
    declared
        .iter()
        .filter(|d| !refs.reads_input(&d.name))
        .map(|d| (callee_id.to_string(), d.name.clone()))
        .collect()
}

pub(crate) struct WorkflowCallsite {
    pub(crate) caller: String,
    pub(crate) caller_job: String,
}

pub(crate) struct CompositeCallsite {
    pub(crate) caller: String,
    /// The job holding the step; `None` when the caller is a composite action.
    pub(crate) caller_job: Option<String>,
    pub(crate) step_id: Option<String>,
}

pub(crate) fn collect_workflow_callsites(ir: &Ir, callee_id: &str) -> Vec<WorkflowCallsite> {
    let mut out = Vec::new();
    for wf in &ir.workflows {
        for job in &wf.jobs {
            if let Some(call) = &job.calls_workflow {
                if let WorkflowRef::Local(target) = &call.workflow_ref {
                    if target.0 == callee_id {
                        out.push(WorkflowCallsite {
                            caller: wf.id.0.clone(),
                            caller_job: job.id.0.clone(),
                        });
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn collect_composite_callsites(ir: &Ir, callee_id: &str) -> Vec<CompositeCallsite> {
    let mut out = Vec::new();
    for wf in &ir.workflows {
        for job in &wf.jobs {
            for step in &job.steps {
                if let Some(UsesRef::LocalAction(action_id)) = &step.uses {
                    if action_id.0 == callee_id {
                        out.push(CompositeCallsite {
                            caller: wf.id.0.clone(),
                            caller_job: Some(job.id.0.clone()),
                            step_id: step.id.as_ref().map(|s| s.0.clone()),
                        });
                    }
                }
            }
        }
    }
    for comp in &ir.actions {
        for step in &comp.steps {
            if let Some(UsesRef::LocalAction(action_id)) = &step.uses {
                if action_id.0 == callee_id {
                    out.push(CompositeCallsite {
                        caller: comp.id.0.clone(),
                        caller_job: None,
                        step_id: step.id.as_ref().map(|s| s.0.clone()),
                    });
                }
            }
        }
    }
    out
}

/// Detect declared workflow outputs that no caller references via
/// `needs.<job>.outputs.<X>`, or forwards through its own
/// `on.workflow_call.outputs.<id>.value: ${{ jobs.<job>.outputs.<X> }}`.
/// Returns `Vec<(callee_id, output_name)>`.
pub(crate) fn detect_unused_workflow_outputs(
    callee: &Workflow,
    outputs: &[OutputDecl],
    callsites: &[WorkflowCallsite],
    workflow_refs: &BTreeMap<&str, ExpressionRefs>,
) -> Vec<(String, String)> {
    outputs
        .iter()
        .filter(|output| {
            !callsites.iter().any(|cs| {
                workflow_refs.get(cs.caller.as_str()).is_some_and(|refs| {
                    refs.reads_needs_output(&cs.caller_job, &output.name)
                        || refs.reads_job_output(&cs.caller_job, &output.name)
                })
            })
        })
        .map(|output| (callee.id.0.clone(), output.name.clone()))
        .collect()
}

/// Detect declared composite outputs that no caller references via
/// `steps.<id>.outputs.<X>`. Returns `Vec<(callee_id, output_name)>`.
/// A callsite step without an `id:` can only be read through an access that
/// reads every step (`steps.*.outputs.x`, `steps[var]`). A step id only
/// resolves within its own job, so a workflow caller is read per job.
pub(crate) fn detect_unused_composite_outputs(
    callee: &LocalAction,
    callsites: &[CompositeCallsite],
    job_refs: &BTreeMap<(&str, &str), ExpressionRefs>,
    composite_refs: &BTreeMap<&str, ExpressionRefs>,
) -> Vec<(String, String)> {
    callee
        .outputs
        .iter()
        .filter(|output| {
            !callsites.iter().any(|cs| {
                let refs = match &cs.caller_job {
                    Some(job) => job_refs.get(&(cs.caller.as_str(), job.as_str())),
                    None => composite_refs.get(cs.caller.as_str()),
                };
                refs.is_some_and(|refs| match &cs.step_id {
                    Some(id) => refs.reads_step_output(id, &output.name),
                    None => refs
                        .steps_outputs
                        .iter()
                        .any(|(s, o)| *s == Key::Any && o.matches(&output.name)),
                })
            })
        })
        .map(|output| (callee.id.0.clone(), output.name.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refs of a template value, read the way the parser stores it.
    fn refs_of(s: &str) -> ExpressionRefs {
        let exprs: Vec<String> = crate::expr::template_expressions(s)
            .into_iter()
            .map(String::from)
            .collect();
        scan_expressions(&exprs)
    }

    #[test]
    fn scanner_extracts_inputs_needs_steps() {
        let refs = refs_of(
            "echo ${{ inputs.foo }} ${{ needs.build.outputs.url }} ${{ steps.s1.outputs.bar }}",
        );
        assert!(refs.reads_input("foo"));
        assert!(!refs.reads_input("other"));
        assert!(refs.reads_needs_output("build", "url"));
        assert!(!refs.reads_needs_output("build", "other"));
        assert!(refs.reads_step_output("s1", "bar"));
        assert!(!refs.reads_step_output("s2", "bar"));
    }

    #[test]
    fn scanner_handles_multiple_refs_in_one_block() {
        let refs = refs_of("${{ format('{0}-{1}', inputs.a, inputs.b) }}");
        assert!(refs.reads_input("a"));
        assert!(refs.reads_input("b"));
        assert!(!refs.reads_input("c"));
    }

    #[test]
    fn scanner_ignores_text_outside_expression_blocks() {
        let refs = refs_of("inputs.outside should be ignored, only ${{ inputs.real }} counts");
        assert_eq!(refs.inputs, BTreeSet::from([Key::Name("real".into())]));
    }

    #[test]
    fn scanner_ignores_other_contexts_and_string_literals() {
        let refs = refs_of(
            "${{ github.event.inputs.ev }} ${{ format('inputs.lit') }} ${{ myinputs.other }}",
        );
        assert!(refs.inputs.is_empty());
    }

    #[test]
    fn scanner_reads_index_filter_and_whole_object_forms() {
        let refs = refs_of(
            "${{ needs.c.outputs['by_bracket'] }} ${{ join(needs.*.outputs.by_star) }} \
             ${{ toJSON(needs.d.outputs) }} ${{ inputs['quoted'] }} ${{ steps.s.outputs }}",
        );
        assert!(refs.reads_needs_output("c", "by_bracket"));
        assert!(!refs.reads_needs_output("c", "other"));
        assert!(refs.reads_needs_output("anyjob", "by_star"));
        assert!(refs.reads_needs_output("d", "anything"));
        assert!(refs.reads_input("quoted"));
        assert!(refs.reads_step_output("s", "anything"));
    }

    #[test]
    fn scanner_ignores_job_and_step_properties_other_than_outputs() {
        let refs = refs_of("${{ needs.c.result }} ${{ steps.s.outcome }}");
        assert!(refs.needs_outputs.is_empty());
        assert!(refs.steps_outputs.is_empty());
    }

    #[test]
    fn scanner_matches_names_ignoring_case() {
        let refs = refs_of("${{ INPUTS.Foo }} ${{ Needs.Build.Outputs.URL }}");
        assert!(refs.reads_input("foo"));
        assert!(refs.reads_needs_output("build", "url"));
    }

    #[test]
    fn scanner_treats_dynamic_inputs_access_as_reading_every_input() {
        let refs = refs_of("${{ inputs[github.event.inputs.name] }}");
        assert!(refs.reads_input("anything"));
        let refs = refs_of("${{ toJSON(inputs) }}");
        assert!(refs.reads_input("anything"));
    }

    #[test]
    fn scanner_treats_dynamic_needs_and_steps_as_any_owner() {
        let refs = refs_of("${{ needs[matrix.job].outputs.x }} ${{ steps[fmt].outputs.y }}");
        assert!(refs.reads_needs_output("anyjob", "x"));
        assert!(!refs.reads_needs_output("anyjob", "z"));
        assert!(refs.reads_step_output("anystep", "y"));
    }

    #[test]
    fn scanner_handles_unterminated_expression() {
        let refs = refs_of("${{ inputs.foo");
        assert!(refs.inputs.is_empty());
    }

    // ----- orphans() integration cases ----------------------------------------
    //
    // Inline IR-builder helpers (`mk_workflow`, `mk_job`, `mk_step`, `mk_action`)
    // construct IR fragments via direct struct literals so each test pins ONE
    // branch of `orphans()` (reachability BFS, kind filter, multi-caller
    // reachability, declared-but-unused-input scan).

    use std::path::PathBuf;

    fn empty_pos() -> SourcePos {
        SourcePos {
            file: PathBuf::new(),
            line: None,
        }
    }

    fn mk_step_uses_action(action_id: &str) -> Step {
        Step {
            index: 0,
            id: None,
            name: None,
            uses: Some(UsesRef::LocalAction(ActionId(action_id.into()))),
            run: None,
            run_line: None,
            if_expr: None,
            with: Default::default(),
            env: Default::default(),
            shell: None,
            working_directory: None,
            timeout_minutes: None,
            continue_on_error: None,
            source: empty_pos(),
            expressions: Vec::new(),
            annotations: Vec::new(),
        }
    }

    fn mk_step_uses_workflow(workflow_id: &str) -> Step {
        Step {
            index: 0,
            id: None,
            name: None,
            uses: Some(UsesRef::LocalWorkflow(WorkflowId(workflow_id.into()))),
            run: None,
            run_line: None,
            if_expr: None,
            with: Default::default(),
            env: Default::default(),
            shell: None,
            working_directory: None,
            timeout_minutes: None,
            continue_on_error: None,
            source: empty_pos(),
            expressions: Vec::new(),
            annotations: Vec::new(),
        }
    }

    fn mk_step_uses_action_with_id(action_id: &str, step_id: Option<&str>) -> Step {
        Step {
            index: 0,
            id: step_id.map(|id| StepId(id.into())),
            name: None,
            uses: Some(UsesRef::LocalAction(ActionId(action_id.into()))),
            run: None,
            run_line: None,
            if_expr: None,
            with: Default::default(),
            env: Default::default(),
            shell: None,
            working_directory: None,
            timeout_minutes: None,
            continue_on_error: None,
            source: empty_pos(),
            expressions: Vec::new(),
            annotations: Vec::new(),
        }
    }

    fn mk_run_step(run: &str) -> Step {
        Step {
            index: 1,
            id: None,
            name: None,
            uses: None,
            run: Some(run.into()),
            run_line: None,
            if_expr: None,
            with: Default::default(),
            env: Default::default(),
            shell: None,
            working_directory: None,
            timeout_minutes: None,
            continue_on_error: None,
            source: empty_pos(),
            expressions: crate::expr::template_expressions(run)
                .into_iter()
                .map(String::from)
                .collect(),
            annotations: Vec::new(),
        }
    }

    fn mk_job(wf_id: &str, id: &str, steps: Vec<Step>, calls: Option<CallsWorkflow>) -> Job {
        Job {
            id: JobId(id.into()),
            workflow: WorkflowId(wf_id.into()),
            needs: vec![],
            permissions: None,
            steps,
            calls_workflow: calls,
            runs_on: None,
            outputs: Default::default(),
            source: empty_pos(),
            environment: None,
            if_expr: None,
            strategy: None,
            defaults: None,
            env: Default::default(),
            concurrency: None,
            container: None,
            services: Default::default(),
            expressions: Vec::new(),
            annotations: Vec::new(),
        }
    }

    fn workflow_call_trigger(inputs: Vec<InputDecl>, outputs: Vec<OutputDecl>) -> TriggerSpec {
        TriggerSpec {
            event: EventKind::WorkflowCall,
            branches: RefFilter::None,
            tags: RefFilter::None,
            paths: RefFilter::None,
            types: None,
            extras: Some(EventExtras::WorkflowCall {
                inputs,
                outputs,
                secrets: vec![],
            }),
        }
    }

    fn output(name: &str) -> OutputDecl {
        OutputDecl {
            name: name.into(),
            value: Some(format!("${{{{ steps.build.outputs.{name} }}}}")),
        }
    }

    fn mk_workflow(id: &str, triggers: Vec<TriggerSpec>, jobs: Vec<Job>) -> Workflow {
        Workflow {
            id: WorkflowId(id.into()),
            source: empty_pos(),
            name: None,
            run_name: None,
            triggers,
            jobs,
            permissions: None,
            defaults: None,
            env: Default::default(),
            concurrency: None,
            expressions: Vec::new(),
            annotations: Vec::new(),
            jobs_end_line: None,
        }
    }

    fn mk_action(
        id: &str,
        kind: ActionKind,
        inputs: Vec<InputDecl>,
        steps: Vec<Step>,
    ) -> LocalAction {
        LocalAction {
            id: ActionId(id.into()),
            source: empty_pos(),
            name: None,
            kind,
            inputs,
            outputs: vec![],
            steps,
            annotations: Vec::new(),
        }
    }

    fn ir(workflows: Vec<Workflow>, actions: Vec<LocalAction>) -> Ir {
        Ir {
            schema_version: 1,
            root: PathBuf::from("/tmp/test"),
            workflows,
            actions,
            external_actions: vec![],
        }
    }

    #[test]
    fn orphans_marks_unreachable_reusable_workflow() {
        // build.yml is workflow_call-only and no entry-point reaches it.
        let ci = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![],
        );
        let build = mk_workflow(
            ".github/workflows/build.yml",
            vec![TriggerSpec::bare(EventKind::WorkflowCall)],
            vec![],
        );
        let result = orphans(&ir(vec![ci, build], vec![]));
        assert_eq!(
            result.unused_workflows,
            vec![WorkflowId(".github/workflows/build.yml".into())],
        );
    }

    #[test]
    fn orphans_annotation_edge_marks_reusable_workflow_reachable() {
        let mut ci = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![],
        );
        ci.annotations.push(Annotation {
            verb: AnnotationVerb::Dispatches,
            resolution: AnnotationResolution::Resolved {
                target: WorkflowId(".github/workflows/build.yml".into()),
            },
            source_line: 1,
        });
        let build = mk_workflow(
            ".github/workflows/build.yml",
            vec![TriggerSpec::bare(EventKind::WorkflowCall)],
            vec![],
        );

        let result = orphans(&ir(vec![ci, build], vec![]));

        assert!(
            result.unused_workflows.is_empty(),
            "annotation-reached workflow must not be orphan: {:?}",
            result.unused_workflows
        );
    }

    #[test]
    fn orphans_local_workflow_step_marks_reusable_workflow_reachable() {
        let ci = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![mk_job(
                ".github/workflows/ci.yml",
                "call-build",
                vec![mk_step_uses_workflow(".github/workflows/build.yml")],
                None,
            )],
        );
        let build = mk_workflow(
            ".github/workflows/build.yml",
            vec![TriggerSpec::bare(EventKind::WorkflowCall)],
            vec![],
        );

        let result = orphans(&ir(vec![ci, build], vec![]));

        assert!(
            result.unused_workflows.is_empty(),
            "local workflow step must mark callee reachable: {:?}",
            result.unused_workflows
        );
    }

    #[test]
    fn orphans_excludes_reachable_reusable_workflow() {
        // ci.yml (entry) calls build.yml (workflow_call) → build.yml is reached.
        let ci = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![mk_job(
                ".github/workflows/ci.yml",
                "call-build",
                vec![],
                Some(CallsWorkflow {
                    workflow_ref: WorkflowRef::Local(WorkflowId(
                        ".github/workflows/build.yml".into(),
                    )),
                    with: Default::default(),
                    secrets: SecretsPass::Inherit,
                }),
            )],
        );
        let build = mk_workflow(
            ".github/workflows/build.yml",
            vec![TriggerSpec::bare(EventKind::WorkflowCall)],
            vec![],
        );
        let result = orphans(&ir(vec![ci, build], vec![]));
        assert!(
            result.unused_workflows.is_empty(),
            "build.yml is reached, must not be orphan: {:?}",
            result.unused_workflows
        );
    }

    #[test]
    fn orphans_treats_dynamic_needs_access_as_workflow_output_usage() {
        let callee = mk_workflow(
            ".github/workflows/build.yml",
            vec![workflow_call_trigger(vec![], vec![output("artifact")])],
            vec![],
        );
        let caller = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![
                mk_job(
                    ".github/workflows/ci.yml",
                    "call-build",
                    vec![],
                    Some(CallsWorkflow {
                        workflow_ref: WorkflowRef::Local(WorkflowId(
                            ".github/workflows/build.yml".into(),
                        )),
                        with: Default::default(),
                        secrets: SecretsPass::Inherit,
                    }),
                ),
                mk_job(
                    ".github/workflows/ci.yml",
                    "consume",
                    vec![mk_run_step(
                        "echo ${{ needs[matrix.job].outputs.artifact }}",
                    )],
                    None,
                ),
            ],
        );

        let result = orphans(&ir(vec![caller, callee], vec![]));

        assert!(
            result.unused_outputs.is_empty(),
            "dynamic needs access should conservatively cover workflow outputs: {:?}",
            result.unused_outputs
        );
    }

    #[test]
    fn orphans_treats_dynamic_steps_access_as_composite_output_usage() {
        let mut action = mk_action(
            ".github/actions/build",
            ActionKind::Composite,
            vec![],
            vec![],
        );
        action.outputs = vec![output("artifact")];
        let caller = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![mk_job(
                ".github/workflows/ci.yml",
                "build",
                vec![
                    mk_step_uses_action_with_id(".github/actions/build", Some("build")),
                    mk_run_step("echo ${{ steps[matrix.step].outputs.artifact }}"),
                ],
                None,
            )],
        );

        let result = orphans(&ir(vec![caller], vec![action]));

        assert!(
            result.unused_outputs.is_empty(),
            "dynamic steps access should conservatively cover composite outputs: {:?}",
            result.unused_outputs
        );
    }

    #[test]
    fn orphans_step_without_id_cannot_satisfy_composite_output_usage() {
        let mut action = mk_action(
            ".github/actions/build",
            ActionKind::Composite,
            vec![],
            vec![],
        );
        action.outputs = vec![output("artifact")];
        let caller = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![mk_job(
                ".github/workflows/ci.yml",
                "build",
                vec![
                    mk_step_uses_action_with_id(".github/actions/build", None),
                    mk_run_step("echo ${{ steps.build.outputs.artifact }}"),
                ],
                None,
            )],
        );

        let result = orphans(&ir(vec![caller], vec![action]));

        assert_eq!(
            result.unused_outputs,
            vec![(".github/actions/build".to_string(), "artifact".to_string(),)],
        );
    }

    /// `orphans` over an estate parsed from `files` (`(relative path, YAML)`),
    /// so the test covers what the parser collects as well as the scan.
    fn orphans_of_estate(files: &[(&str, &str)]) -> OrphanResult {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        orphans(&crate::ir::build_ir(dir.path(), &globset::GlobSet::empty()).unwrap())
    }

    fn pairs(id: &str, names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| (id.to_string(), n.to_string()))
            .collect()
    }

    const ENTRY_CALLS_CALLEE: &str = "on: push
jobs:
  c:
    uses: ./.github/workflows/callee.yaml
";

    #[test]
    fn orphans_reads_inputs_in_every_job_and_step_field() {
        let callee = "on:
  workflow_call:
    inputs:
      runner: {type: string}
      jname: {type: string}
      tmo: {type: number}
      coe: {type: boolean}
      ffast: {type: boolean}
      mpar: {type: number}
      mx: {type: string}
      dwd: {type: string}
      cports: {type: string}
      cvols: {type: string}
      sports: {type: string}
      csec: {type: string}
      cip: {type: boolean}
      sname: {type: string}
      swd: {type: string}
      sshell: {type: string}
      stmo: {type: number}
      realunused: {type: string}
concurrency:
  group: g
  cancel-in-progress: ${{ inputs.cip }}
jobs:
  j:
    name: ${{ inputs.jname }}
    runs-on: ${{ inputs.runner }}
    timeout-minutes: ${{ inputs.tmo }}
    continue-on-error: ${{ inputs.coe }}
    strategy:
      fail-fast: ${{ inputs.ffast }}
      max-parallel: ${{ inputs.mpar }}
      matrix:
        v: ${{ fromJSON(inputs.mx) }}
    defaults:
      run:
        working-directory: ${{ inputs.dwd }}
    container:
      image: alpine
      ports: ['${{ inputs.cports }}']
      volumes: ['${{ inputs.cvols }}']
    services:
      db:
        image: postgres
        ports: ['${{ inputs.sports }}']
    steps:
      - name: ${{ inputs.sname }}
        working-directory: ${{ inputs.swd }}
        shell: ${{ inputs.sshell }}
        timeout-minutes: ${{ inputs.stmo }}
        run: echo
  k:
    uses: ./.github/workflows/leaf.yaml
    secrets:
      tok: ${{ inputs.csec }}
";
        let leaf = "on: {workflow_call: {secrets: {tok: {required: false}}}}
jobs:
  j:
    runs-on: x
    steps: [{run: echo}]
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", callee),
            (".github/workflows/leaf.yaml", leaf),
            (".github/workflows/entry.yaml", ENTRY_CALLS_CALLEE),
        ]);
        assert_eq!(
            result.unreferenced_inputs,
            pairs(".github/workflows/callee.yaml", &["realunused"])
        );
    }

    #[test]
    fn orphans_reads_outputs_in_job_fields_and_call_secrets() {
        let callee = "on:
  workflow_call:
    outputs:
      o_matrix: {value: '${{ jobs.a.outputs.x }}'}
      o_runson: {value: '${{ jobs.a.outputs.x }}'}
      o_name: {value: '${{ jobs.a.outputs.x }}'}
      o_sec: {value: '${{ jobs.a.outputs.x }}'}
      o_unused: {value: '${{ jobs.a.outputs.x }}'}
    secrets:
      tok: {required: false}
jobs:
  a:
    runs-on: x
    outputs: {x: '1'}
    steps: [{run: echo}]
";
        let entry = "on: push
jobs:
  c:
    uses: ./.github/workflows/callee.yaml
  m:
    needs: c
    name: ${{ needs.c.outputs.o_name }}
    runs-on: ${{ needs.c.outputs.o_runson }}
    strategy:
      matrix:
        v: ${{ fromJSON(needs.c.outputs.o_matrix) }}
    steps: [{run: echo}]
  s:
    needs: c
    uses: ./.github/workflows/callee.yaml
    secrets:
      tok: ${{ needs.c.outputs.o_sec }}
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", callee),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert_eq!(
            result.unused_outputs,
            pairs(".github/workflows/callee.yaml", &["o_unused"])
        );
    }

    #[test]
    fn orphans_does_not_count_other_contexts_or_literals_as_input_uses() {
        let callee = "on:
  workflow_call:
    inputs:
      ev: {type: string}
      lit: {type: string}
      other: {type: string}
      real: {type: string}
jobs:
  j:
    runs-on: x
    steps:
      - run: echo ${{ github.event.inputs.ev }}
      - run: echo ${{ format('inputs.lit') }}
      - run: echo ${{ myinputs.other }}
      - run: echo ${{ inputs.real }}
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", callee),
            (".github/workflows/entry.yaml", ENTRY_CALLS_CALLEE),
        ]);
        assert_eq!(
            result.unreferenced_inputs,
            pairs(".github/workflows/callee.yaml", &["ev", "lit", "other"])
        );
    }

    #[test]
    fn orphans_reads_if_conditions_written_without_braces() {
        let callee = "on:
  workflow_call:
    inputs:
      flag: {type: string}
    outputs:
      wf_bare: {value: '${{ jobs.a.outputs.x }}'}
jobs:
  a:
    if: inputs.flag == 'yes'
    runs-on: ubuntu-latest
    outputs:
      x: ${{ steps.q.outputs.v }}
    steps:
      - id: q
        run: echo
";
        let comp = "name: comp
inputs:
  mode: {description: d}
  unused_in: {description: d}
outputs:
  out_bare: {description: d, value: '${{ steps.s.outputs.v }}'}
  out_unused: {description: d, value: '${{ steps.s.outputs.v }}'}
runs:
  using: composite
  steps:
    - if: inputs.mode == 'fast'
      shell: bash
      run: echo fast
    - id: s
      shell: bash
      run: echo
";
        let entry = "on: push
jobs:
  c:
    uses: ./.github/workflows/callee.yaml
    with: {flag: 'yes'}
  d:
    needs: c
    runs-on: ubuntu-latest
    steps:
      - if: needs.c.outputs.wf_bare == 'ok'
        run: echo
      - id: k
        uses: ./.github/actions/comp
        with: {mode: fast}
      - if: steps.k.outputs.out_bare == 'ok'
        run: echo
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", callee),
            (".github/actions/comp/action.yaml", comp),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert_eq!(
            result.unreferenced_inputs,
            pairs(".github/actions/comp", &["unused_in"])
        );
        assert_eq!(
            result.unused_outputs,
            pairs(".github/actions/comp", &["out_unused"])
        );
    }

    const CALLEE_WITH_FOUR_OUTPUTS: &str = "on:
  workflow_call:
    outputs:
      by_bracket: {value: '${{ jobs.a.outputs.x }}'}
      by_star: {value: '${{ jobs.a.outputs.x }}'}
      by_dot: {value: '${{ jobs.a.outputs.x }}'}
      o_unused: {value: '${{ jobs.a.outputs.x }}'}
jobs:
  a:
    runs-on: ubuntu-latest
    outputs: {x: '1'}
    steps: [{run: echo}]
";

    #[test]
    fn orphans_reads_outputs_through_index_and_filter() {
        let entry = "on: push
jobs:
  c:
    uses: ./.github/workflows/callee.yaml
  d:
    needs: c
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ needs.c.outputs['by_bracket'] }}
      - run: echo ${{ join(needs.*.outputs.by_star) }}
      - run: echo ${{ needs.c.outputs.by_dot }} ${{ needs.c.result }}
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", CALLEE_WITH_FOUR_OUTPUTS),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert_eq!(
            result.unused_outputs,
            pairs(".github/workflows/callee.yaml", &["o_unused"])
        );
    }

    #[test]
    fn orphans_reads_every_output_through_the_whole_outputs_object() {
        let entry = "on: push
jobs:
  c:
    uses: ./.github/workflows/callee.yaml
  d:
    needs: c
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ toJSON(needs.c.outputs) }}
";
        let result = orphans_of_estate(&[
            (".github/workflows/callee.yaml", CALLEE_WITH_FOUR_OUTPUTS),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert!(
            result.unused_outputs.is_empty(),
            "{:?}",
            result.unused_outputs
        );
    }

    #[test]
    fn orphans_counts_output_forwarded_through_jobs_context() {
        let inner = "on:
  workflow_call:
    outputs:
      passed: {value: '${{ jobs.a.outputs.x }}'}
      direct: {value: '${{ jobs.a.outputs.x }}'}
      by_index: {value: '${{ jobs.a.outputs.x }}'}
      dropped: {value: '${{ jobs.a.outputs.x }}'}
jobs:
  a:
    runs-on: ubuntu-latest
    outputs: {x: '1'}
    steps: [{run: echo}]
";
        let outer = "on:
  workflow_call:
    outputs:
      o: {value: '${{ jobs.c.outputs.passed }}'}
      p: {value: \"${{ jobs.c.outputs['by_index'] }}\"}
      q: {value: '${{ jobs.other.outputs.dropped }}'}
jobs:
  c:
    uses: ./.github/workflows/inner.yaml
  d:
    needs: c
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ needs.c.outputs.direct }}
";
        let entry = "on: push
jobs:
  m:
    uses: ./.github/workflows/outer.yaml
  n:
    needs: m
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ needs.m.outputs.o }} ${{ needs.m.outputs.p }} ${{ needs.m.outputs.q }}
";
        let result = orphans_of_estate(&[
            (".github/workflows/inner.yaml", inner),
            (".github/workflows/outer.yaml", outer),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert_eq!(
            result.unused_outputs,
            pairs(".github/workflows/inner.yaml", &["dropped"])
        );
    }

    #[test]
    fn orphans_reads_step_outputs_of_a_composite_within_its_own_job() {
        let comp = "name: comp
outputs:
  never_read: {description: d, value: '${{ steps.s.outputs.v }}'}
  read_here: {description: d, value: '${{ steps.s.outputs.v }}'}
runs:
  using: composite
  steps:
    - id: s
      shell: bash
      run: echo
";
        let entry = "on: push
jobs:
  one:
    runs-on: ubuntu-latest
    steps:
      - id: k
        uses: ./.github/actions/comp
      - run: echo ${{ steps.k.outputs.read_here }}
  two:
    runs-on: ubuntu-latest
    steps:
      - id: k
        run: echo
      - run: echo ${{ steps.k.outputs.never_read }}
";
        let result = orphans_of_estate(&[
            (".github/actions/comp/action.yaml", comp),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert_eq!(
            result.unused_outputs,
            pairs(".github/actions/comp", &["never_read"])
        );
    }

    #[test]
    fn orphans_reads_composite_output_through_job_outputs() {
        let comp = "name: comp
outputs:
  via_job: {description: d, value: '${{ steps.s.outputs.v }}'}
runs:
  using: composite
  steps:
    - id: s
      shell: bash
      run: echo
";
        let entry = "on: push
jobs:
  one:
    runs-on: ubuntu-latest
    outputs:
      r: ${{ steps.k.outputs.via_job }}
    steps:
      - id: k
        uses: ./.github/actions/comp
";
        let result = orphans_of_estate(&[
            (".github/actions/comp/action.yaml", comp),
            (".github/workflows/entry.yaml", entry),
        ]);
        assert!(
            result.unused_outputs.is_empty(),
            "{:?}",
            result.unused_outputs
        );
    }

    #[test]
    fn orphans_lists_unused_actions_with_kind_label() {
        // setup composite + js Docker action: neither has a caller.
        let setup = mk_action(
            ".github/actions/setup",
            ActionKind::Composite,
            vec![],
            vec![],
        );
        let js = mk_action(
            ".github/actions/notify",
            ActionKind::JavaScript {
                node_version: "20".into(),
            },
            vec![],
            vec![],
        );
        let result = orphans(&ir(vec![], vec![setup, js]));
        assert_eq!(result.unused_actions.len(), 2);
        // Sorted by id.
        assert_eq!(result.unused_actions[0].0 .0, ".github/actions/notify");
        assert!(matches!(
            result.unused_actions[0].1,
            ActionKind::JavaScript { .. }
        ));
        assert_eq!(result.unused_actions[1].0 .0, ".github/actions/setup");
        assert_eq!(result.unused_actions[1].1, ActionKind::Composite);
    }

    #[test]
    fn orphans_action_used_by_three_workflows_is_not_orphan() {
        // Multi-caller scenario: 3 entry-point workflows all use the same
        // composite. Reachability must register the action across all callers.
        let setup = mk_action(
            ".github/actions/setup",
            ActionKind::Composite,
            vec![],
            vec![],
        );
        let mk_caller = |id: &str| -> Workflow {
            mk_workflow(
                id,
                vec![TriggerSpec::bare(EventKind::Push)],
                vec![mk_job(
                    id,
                    "run",
                    vec![mk_step_uses_action(".github/actions/setup")],
                    None,
                )],
            )
        };
        let result = orphans(&ir(
            vec![
                mk_caller(".github/workflows/a.yml"),
                mk_caller(".github/workflows/b.yml"),
                mk_caller(".github/workflows/c.yml"),
            ],
            vec![setup],
        ));
        assert!(
            result.unused_actions.is_empty(),
            "action with 3 callers must not be orphan: {:?}",
            result.unused_actions
        );
    }

    #[test]
    fn orphans_reports_unreferenced_input_in_composite() {
        // Composite declares input `unused_param` but no `${{ inputs.unused_param }}`
        // reference appears anywhere in its body.
        let action = mk_action(
            ".github/actions/setup",
            ActionKind::Composite,
            vec![InputDecl {
                name: "unused_param".into(),
                required: false,
                default: None,
                input_type: None,
            }],
            vec![],
        );
        let result = orphans(&ir(vec![], vec![action]));
        assert_eq!(
            result.unreferenced_inputs,
            vec![(
                ".github/actions/setup".to_string(),
                "unused_param".to_string(),
            )],
        );
    }

    #[test]
    fn orphans_skips_input_scan_for_javascript_actions() {
        // JS / Docker actions consume inputs outside YAML; we must not flag
        // their declared inputs even when no reference appears in the manifest.
        let js = mk_action(
            ".github/actions/probe",
            ActionKind::JavaScript {
                node_version: "20".into(),
            },
            vec![InputDecl {
                name: "endpoint".into(),
                required: false,
                default: None,
                input_type: None,
            }],
            vec![],
        );
        // Reference the action so it isn't flagged as unused.
        let wf = mk_workflow(
            ".github/workflows/ci.yml",
            vec![TriggerSpec::bare(EventKind::Push)],
            vec![mk_job(
                ".github/workflows/ci.yml",
                "run",
                vec![mk_step_uses_action(".github/actions/probe")],
                None,
            )],
        );
        let result = orphans(&ir(vec![wf], vec![js]));
        assert!(
            result.unreferenced_inputs.is_empty(),
            "JS action input must not be flagged as unreferenced: {:?}",
            result.unreferenced_inputs
        );
    }
}
