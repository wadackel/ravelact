use crate::ir::*;
use crate::parser::action::parse_action;
use crate::parser::workflow::{parse_workflow, path_to_forward, EmptyDocument};
use anyhow::{Context, Result};
use globset::GlobSet;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

const SCHEMA_VERSION: u32 = 15;

// Pruned at any depth, not just the repository root: these names denote
// derived / VCS-internal artefacts whose semantics are depth-independent.
// `dist` and `build` are deliberately absent: they are common names for real
// action directories (e.g. `.github/actions/build`), and pruning them makes
// every `uses:` of such an action dangle.
const EXCLUDED_DIR_NAMES: &[&str] = &[".git", "target", "node_modules"];

#[derive(Debug, Clone)]
pub struct SourceInventory {
    pub root: PathBuf,
    pub workflow_files: Vec<PathBuf>,
    pub action_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebuildStats {
    pub reused_workflows: usize,
    pub reparsed_workflows: usize,
    pub reused_actions: usize,
    pub reparsed_actions: usize,
}

/// A workflow file that exists but was left out of the IR because it could
/// not be loaded (an empty or comment-only document). Skipped files never
/// enter the cache, so every run rediscovers them and the list is not part of
/// the cached document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedWorkflow {
    pub id: WorkflowId,
    /// Why the file was skipped, as the parser reports it (`empty YAML document`).
    pub reason: String,
}

/// Parse diagnostics of the sources in an IR, keyed by source path. Only a
/// source with at least one diagnostic has an entry. Workflows and actions
/// are kept apart because one file can be both: a workflow named
/// `.github/workflows/action.yml` is also found as an action manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceDiagnostics {
    #[serde(default)]
    pub workflows: BTreeMap<PathBuf, Vec<ParseDiagnostic>>,
    #[serde(default)]
    pub actions: BTreeMap<PathBuf, Vec<ParseDiagnostic>>,
}

/// An earlier build that `rebuild_ir_from_inventory` reuses for the sources
/// that did not change.
#[derive(Debug, Clone, Copy)]
pub struct CachedBuild<'a> {
    pub ir: &'a Ir,
    pub diagnostics: &'a SourceDiagnostics,
}

#[derive(Debug, Clone)]
pub struct RebuildResult {
    pub ir: Ir,
    pub stats: RebuildStats,
    /// Non-fatal diagnostics of the whole inventory, in inventory order
    /// (workflows, then actions): those `parse_workflow` / `parse_action`
    /// surfaced for a reparsed source, those `CachedBuild::diagnostics` holds
    /// for a reused one, and one per file skipped because it could not be
    /// parsed (an empty workflow, a broken `action.yaml`). Skipped files never
    /// enter the cache, so they are reparsed and reported on every run.
    pub diagnostics: Vec<ParseDiagnostic>,
    /// The diagnostics of the sources in `ir`, for the cache to store so a
    /// later run that reuses a source reports them again.
    pub source_diagnostics: SourceDiagnostics,
    /// Workflow files found in the inventory but absent from `ir`, for
    /// queries that must tell a skipped file from a missing one.
    pub skipped_workflows: Vec<SkippedWorkflow>,
}

pub fn current_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// Build the full IR rooted at `root`. Diagnostics are dropped here; callers
/// that need them should go through `rebuild_ir_from_inventory` directly (or
/// `cache::load_or_build`).
///
/// `excludes` filters local-action manifests by their workspace-relative path.
/// Workflow files under `.github/workflows/` are not affected — see
/// `collect_action_files` for the rationale.
pub fn build_ir(root: &Path, excludes: &GlobSet) -> Result<Ir> {
    let inventory = discover_sources(root, excludes)?;
    Ok(rebuild_ir_from_inventory(&inventory, None, &BTreeSet::new())?.ir)
}

pub fn discover_sources(root: &Path, excludes: &GlobSet) -> Result<SourceInventory> {
    let root_canonical = root
        .canonicalize()
        .with_context(|| format!("canonicalize root {}", root.display()))?;
    Ok(SourceInventory {
        workflow_files: collect_workflow_files(&root_canonical)?,
        action_files: collect_action_files(&root_canonical, excludes)?,
        root: root_canonical,
    })
}

pub fn rebuild_ir_from_inventory(
    inventory: &SourceInventory,
    cached: Option<CachedBuild<'_>>,
    stale_sources: &BTreeSet<PathBuf>,
) -> Result<RebuildResult> {
    let cached_workflows = cached
        .map(|c| {
            c.ir.workflows
                .iter()
                .cloned()
                .map(|wf| (wf.source.file.clone(), wf))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let cached_actions = cached
        .map(|c| {
            c.ir.actions
                .iter()
                .cloned()
                .map(|c| (c.source.file.clone(), c))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();

    let mut stats = RebuildStats::default();
    let reused_diagnostics = |pick: fn(&SourceDiagnostics) -> &DiagnosticMap, path: &PathBuf| {
        cached
            .and_then(|c| pick(c.diagnostics).get(path))
            .cloned()
            .unwrap_or_default()
    };
    let mut log = DiagnosticLog::default();
    let mut skipped_workflows = Vec::new();
    let mut workflows = Vec::new();
    for path in &inventory.workflow_files {
        if !stale_sources.contains(path) {
            if let Some(wf) = cached_workflows.get(path) {
                stats.reused_workflows += 1;
                workflows.push(wf.clone());
                log.workflow(path, reused_diagnostics(|d| &d.workflows, path));
                continue;
            }
        }

        match parse_workflow(path, &inventory.root) {
            Ok((wf, diags)) => {
                stats.reparsed_workflows += 1;
                log.workflow(path, diags);
                workflows.push(wf);
            }
            Err(err) if err.is::<EmptyDocument>() => {
                log.skipped(skipped_file_diagnostic(path, "workflow", &err));
                skipped_workflows.push(SkippedWorkflow {
                    id: workflow_id(path, &inventory.root)?,
                    reason: format!("{err:#}"),
                });
            }
            Err(err) => {
                return Err(err.context(format!("parse workflow {}", path.display())));
            }
        }
    }

    let mut actions = Vec::new();
    for path in &inventory.action_files {
        if !stale_sources.contains(path) {
            if let Some(action) = cached_actions.get(path) {
                stats.reused_actions += 1;
                actions.push(action.clone());
                log.action(path, reused_diagnostics(|d| &d.actions, path));
                continue;
            }
        }

        match parse_action(path, &inventory.root) {
            Ok((action, diags)) => {
                stats.reparsed_actions += 1;
                log.action(path, diags);
                actions.push(action);
            }
            Err(err) => log.skipped(skipped_file_diagnostic(path, "action", &err)),
        }
    }

    workflows.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    actions.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    let external_actions = collect_externals(&workflows, &actions);

    Ok(RebuildResult {
        ir: Ir {
            schema_version: SCHEMA_VERSION,
            root: inventory.root.clone(),
            workflows,
            actions,
            external_actions,
        },
        stats,
        diagnostics: log.all,
        source_diagnostics: log.by_source,
        skipped_workflows,
    })
}

fn workflow_id(path: &Path, root: &Path) -> Result<WorkflowId> {
    let rel = path.strip_prefix(root).with_context(|| {
        format!(
            "workflow {} not under root {}",
            path.display(),
            root.display()
        )
    })?;
    Ok(WorkflowId(path_to_forward(rel)))
}

#[derive(Default)]
struct DiagnosticLog {
    all: Vec<ParseDiagnostic>,
    by_source: SourceDiagnostics,
}

type DiagnosticMap = BTreeMap<PathBuf, Vec<ParseDiagnostic>>;

impl DiagnosticLog {
    /// Diagnostics of a workflow that enters the IR, and so the cache.
    fn workflow(&mut self, path: &Path, diags: Vec<ParseDiagnostic>) {
        Self::record(&mut self.all, &mut self.by_source.workflows, path, diags);
    }

    /// Diagnostics of an action that enters the IR, and so the cache.
    fn action(&mut self, path: &Path, diags: Vec<ParseDiagnostic>) {
        Self::record(&mut self.all, &mut self.by_source.actions, path, diags);
    }

    fn record(
        all: &mut Vec<ParseDiagnostic>,
        map: &mut DiagnosticMap,
        path: &Path,
        diags: Vec<ParseDiagnostic>,
    ) {
        if diags.is_empty() {
            return;
        }
        all.extend(diags.iter().cloned());
        map.insert(path.to_path_buf(), diags);
    }

    /// The diagnostic of a source left out of the IR, which the cache never
    /// holds.
    fn skipped(&mut self, diag: ParseDiagnostic) {
        self.all.push(diag);
    }
}

/// Diagnostic for a source file left out of the IR because it failed to
/// parse. The message carries the whole error chain (`{:#}`) so the YAML
/// cause is not lost, and the line comes from the YAML scanner when it
/// located the error.
fn skipped_file_diagnostic(path: &Path, kind: &str, err: &anyhow::Error) -> ParseDiagnostic {
    let line = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<saphyr::ScanError>())
        .map_or(1, |scan| scan.marker().line());
    ParseDiagnostic {
        file: path.to_path_buf(),
        line,
        message: format!("{kind} skipped: {err:#}"),
    }
}

fn collect_workflow_files(root: &Path) -> Result<Vec<PathBuf>> {
    let workflows_dir = root.join(".github").join("workflows");
    if !workflows_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&workflows_dir)
        .with_context(|| format!("read_dir {}", workflows_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "yml" && ext != "yaml" {
            continue;
        }
        out.push(path);
    }
    out.sort();
    Ok(out)
}

fn collect_action_files(root: &Path, excludes: &GlobSet) -> Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();
    // filter_entry returning false prunes the subtree, so excluded directories
    // are not descended into.
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !path_has_excluded_segment(root, e.path()))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                eprintln!("warn: walkdir: {err}");
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name != "action.yml" && name != "action.yaml" {
            continue;
        }
        candidates.push(entry.path().to_path_buf());
    }

    candidates.sort();
    let mut by_dir: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for path in candidates {
        let Some(dir) = path.parent() else {
            continue;
        };
        by_dir.entry(dir.to_path_buf()).or_insert(path);
    }

    // User-supplied `--exclude` globs are applied at file-collection time on the
    // workspace-relative path. Patterns like `tests/**` would not match the
    // `tests` directory entry itself, so prune at filter_entry time is not an
    // option; filtering after dedup-by-dir is sufficient at the scale of typical
    // repos.
    let out = by_dir
        .into_values()
        .filter(|path| match path.strip_prefix(root) {
            Ok(rel) => !excludes.is_match(rel),
            Err(_) => true,
        })
        .collect::<Vec<_>>();
    Ok(out)
}

fn path_has_excluded_segment(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    rel.components().any(|c| match c {
        Component::Normal(name) => {
            let s = name.to_string_lossy();
            EXCLUDED_DIR_NAMES.contains(&s.as_ref())
        }
        _ => false,
    })
}

fn collect_externals(workflows: &[Workflow], actions: &[LocalAction]) -> Vec<ExternalActionRef> {
    let mut set: BTreeSet<ExternalActionRef> = BTreeSet::new();
    for wf in workflows {
        for job in &wf.jobs {
            if let Some(call) = &job.calls_workflow {
                if let WorkflowRef::External {
                    owner,
                    repo,
                    path,
                    gitref,
                } = &call.workflow_ref
                {
                    set.insert(ExternalActionRef {
                        owner: owner.clone(),
                        repo: repo.clone(),
                        subpath: if path.is_empty() {
                            None
                        } else {
                            Some(path.clone())
                        },
                        gitref: gitref.clone(),
                    });
                }
            }
            for step in &job.steps {
                push_step_external(step, &mut set);
            }
        }
    }
    for action in actions {
        for step in &action.steps {
            push_step_external(step, &mut set);
        }
    }
    set.into_iter().collect()
}

fn push_step_external(step: &Step, set: &mut BTreeSet<ExternalActionRef>) {
    if let Some(UsesRef::External {
        owner,
        repo,
        subpath,
        gitref,
    }) = &step.uses
    {
        set.insert(ExternalActionRef {
            owner: owner.clone(),
            repo: repo.clone(),
            subpath: subpath.clone(),
            gitref: gitref.clone(),
        });
    }
}

// Implement Ord for ExternalActionRef so it can live in BTreeSet.
impl Ord for ExternalActionRef {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.owner.as_str(),
            self.repo.as_str(),
            self.subpath.as_deref().unwrap_or(""),
            self.gitref.as_str(),
        )
            .cmp(&(
                other.owner.as_str(),
                other.repo.as_str(),
                other.subpath.as_deref().unwrap_or(""),
                other.gitref.as_str(),
            ))
    }
}
impl PartialOrd for ExternalActionRef {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use globset::{Glob, GlobSetBuilder};
    use std::io::Write;
    use tempfile::tempdir;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path)
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
    }

    fn glob_set(patterns: &[&str]) -> GlobSet {
        let mut builder = GlobSetBuilder::new();
        for pat in patterns {
            builder.add(Glob::new(pat).unwrap());
        }
        builder.build().unwrap()
    }

    #[test]
    fn unparseable_files_become_diagnostics_and_the_rest_is_built() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join(".github/workflows/good.yml"),
            "on: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n",
        );
        write(&root.join(".github/workflows/disabled.yml"), "# on: push\n");
        write(
            &root.join(".github/actions/bad/action.yml"),
            "name: [unclosed\n",
        );

        let inventory = discover_sources(root, &GlobSet::empty()).unwrap();
        let result = rebuild_ir_from_inventory(&inventory, None, &BTreeSet::new()).unwrap();

        let ids: Vec<&str> = result
            .ir
            .workflows
            .iter()
            .map(|w| w.id.0.as_str())
            .collect();
        assert_eq!(ids, vec![".github/workflows/good.yml"]);
        assert!(result.ir.actions.is_empty());

        let mut diags: Vec<(String, usize, String)> = result
            .diagnostics
            .iter()
            .map(|d| {
                let rel = d.file.strip_prefix(&inventory.root).unwrap();
                (
                    crate::parser::workflow::path_to_forward(rel),
                    d.line,
                    d.message.clone(),
                )
            })
            .collect();
        diags.sort();
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert_eq!(diags[0].0, ".github/actions/bad/action.yml");
        assert_eq!(diags[0].1, 2, "line comes from the YAML scanner");
        assert!(
            diags[0].2.starts_with("action skipped: parse YAML ")
                && diags[0].2.contains("while parsing a flow sequence"),
            "the YAML cause is kept: {}",
            diags[0].2
        );
        assert_eq!(
            result.skipped_workflows,
            vec![SkippedWorkflow {
                id: WorkflowId(".github/workflows/disabled.yml".into()),
                reason: "empty YAML document".into(),
            }],
            "only the skipped workflow is carried; the broken action is not a workflow"
        );
        assert_eq!(
            (diags[1].0.as_str(), diags[1].1, diags[1].2.as_str()),
            (
                ".github/workflows/disabled.yml",
                1,
                "workflow skipped: empty YAML document"
            )
        );
    }

    #[test]
    fn malformed_workflow_yaml_still_aborts() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".github/workflows/bad.yml"), "jobs: [unclosed\n");
        let inventory = discover_sources(root, &GlobSet::empty()).unwrap();
        let err = rebuild_ir_from_inventory(&inventory, None, &BTreeSet::new()).unwrap_err();
        assert!(format!("{err:#}").starts_with("parse workflow "), "{err:#}");
    }

    #[test]
    fn discovers_workflows_and_local_actions() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        write(
            &root.join(".github/workflows/ci.yml"),
            "name: CI\non: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n",
        );
        write(
            &root.join(".github/workflows/build.yml"),
            "on:\n  workflow_call:\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: ./.github/actions/setup\n",
        );
        write(
            &root.join(".github/actions/setup/action.yml"),
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n",
        );
        write(
            &root.join("target/should-be-ignored/action.yml"),
            "runs:\n  using: composite\n  steps: []\n",
        );

        let ir = build_ir(root, &GlobSet::empty()).unwrap();
        assert_eq!(ir.workflows.len(), 2);
        assert_eq!(ir.actions.len(), 1);
        assert_eq!(ir.actions[0].id.0, ".github/actions/setup");
        assert!(
            ir.workflows.iter().all(|w| w.source.line.is_some()),
            "saphyr should populate source.line on all workflows",
        );
        assert!(
            ir.actions.iter().all(|a| a.source.line.is_some()),
            "saphyr should populate source.line on all local actions",
        );
        assert!(
            ir.external_actions
                .iter()
                .any(|e| e.owner == "actions" && e.repo == "checkout"),
            "expected actions/checkout in externals: {:?}",
            ir.external_actions
        );
    }

    #[test]
    fn prunes_nested_node_modules_and_target_but_keeps_dist_build() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let composite =
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n";

        write(&root.join("pkg/foo/action.yml"), composite);
        write(&root.join("pkg/foo/dist/x/action.yml"), composite);
        write(&root.join(".github/actions/build/action.yaml"), composite);
        write(&root.join("tools/dist/action.yml"), composite);
        write(
            &root.join("apps/bar/node_modules/whatever/action.yml"),
            composite,
        );
        write(&root.join("a/target/y/action.yml"), composite);

        let ir = build_ir(root, &GlobSet::empty()).unwrap();
        let ids: Vec<&str> = ir.actions.iter().map(|a| a.id.0.as_str()).collect();
        assert_eq!(
            ids,
            [
                ".github/actions/build",
                "pkg/foo",
                "pkg/foo/dist/x",
                "tools/dist",
            ],
        );
    }

    #[test]
    fn path_has_excluded_segment_recognizes_all_names() {
        let root = Path::new("/repo");
        // Every name in EXCLUDED_DIR_NAMES must be recognized at any depth.
        for name in EXCLUDED_DIR_NAMES {
            let nested = root.join("a").join("b").join(name).join("c").join("file");
            assert!(
                path_has_excluded_segment(root, &nested),
                "expected nested {name:?} to be excluded: {}",
                nested.display(),
            );
            let top = root.join(name).join("file");
            assert!(
                path_has_excluded_segment(root, &top),
                "expected top-level {name:?} to be excluded: {}",
                top.display(),
            );
        }
        // A path under a non-excluded directory must not be flagged.
        assert!(!path_has_excluded_segment(root, &root.join("src/foo.rs")));
        // `dist` and `build` are ordinary action directory names, not derived output.
        assert!(!path_has_excluded_segment(
            root,
            &root.join("a/dist/action.yml"),
        ));
        assert!(!path_has_excluded_segment(
            root,
            &root.join("a/build/action.yml"),
        ));
        // Substring containment must not match — only full path components.
        assert!(!path_has_excluded_segment(
            root,
            &root.join("node_modules-x/action.yml"),
        ));
        assert!(!path_has_excluded_segment(
            root,
            &root.join("my-target/action.yml"),
        ));
        // Path outside `root` (strip_prefix fails) must be reported as not-excluded.
        assert!(!path_has_excluded_segment(
            root,
            Path::new("/elsewhere/node_modules/action.yml"),
        ));
    }

    #[test]
    fn accepts_both_yml_and_yaml_extensions() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Mix of `.yml` and `.yaml` for both workflow and local action.
        write(
            &root.join(".github/workflows/ci.yml"),
            "name: CI\non: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n",
        );
        write(
            &root.join(".github/workflows/release.yaml"),
            "name: Release\non: push\njobs:\n  r:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n",
        );
        write(
            &root.join(".github/actions/setup-yml/action.yml"),
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n",
        );
        write(
            &root.join(".github/actions/setup-yaml/action.yaml"),
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n",
        );

        let ir = build_ir(root, &GlobSet::empty()).unwrap();
        assert_eq!(
            ir.workflows.len(),
            2,
            "both .yml and .yaml workflows must be discovered"
        );
        assert_eq!(
            ir.actions.len(),
            2,
            "both .yml and .yaml local actions must be discovered"
        );
    }

    #[test]
    fn workflow_classifier_ignores_subdirs_of_workflows() {
        // Workflow files are only valid directly under `.github/workflows/`.
        // Files in subdirectories (e.g. `.github/workflows/templates/foo.yml`)
        // are not workflows per GitHub Actions semantics.
        let dir = tempdir().unwrap();
        let root = dir.path();

        write(
            &root.join(".github/workflows/ci.yml"),
            "name: CI\non: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n",
        );
        // This file lives in a subdirectory of `.github/workflows/`. GitHub
        // Actions does not treat it as a workflow, and neither should we.
        write(
            &root.join(".github/workflows/templates/partial.yml"),
            "this: is\nnot: a workflow\n",
        );

        let ir = build_ir(root, &GlobSet::empty()).unwrap();
        assert_eq!(ir.workflows.len(), 1);
        assert!(
            ir.workflows[0]
                .source
                .file
                .ends_with(".github/workflows/ci.yml"),
            "only the top-level workflow should be discovered, got: {:?}",
            ir.workflows[0].source.file,
        );
    }

    #[test]
    fn discovers_with_user_exclude_glob() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // canonical workflow + canonical action (should always be detected)
        write(
            &root.join(".github/workflows/ci.yml"),
            "name: CI\non: push\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n",
        );
        write(
            &root.join(".github/actions/setup/action.yml"),
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n",
        );
        // test fixture action (should be excluded by `tests/**`)
        write(
            &root.join("tests/fixtures/foo/action.yml"),
            "runs:\n  using: composite\n  steps:\n    - run: echo hi\n      shell: bash\n",
        );

        // Without exclude: both actions discovered.
        let ir_all = build_ir(root, &GlobSet::empty()).unwrap();
        assert_eq!(ir_all.workflows.len(), 1);
        assert_eq!(ir_all.actions.len(), 2);

        // With `tests/**` exclude: only the canonical action remains, but the
        // workflow is unaffected (workflow files are not subject to --exclude).
        let ir_filtered = build_ir(root, &glob_set(&["tests/**"])).unwrap();
        assert_eq!(ir_filtered.workflows.len(), 1);
        assert_eq!(ir_filtered.actions.len(), 1);
        assert_eq!(ir_filtered.actions[0].id.0, ".github/actions/setup");
    }
}
