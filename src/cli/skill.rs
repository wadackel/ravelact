//! `ravelact skill list` / `ravelact skill get <name>...`: agent-facing
//! guidance embedded in the binary, so it always matches the installed
//! version. The published `skills/ravelact/SKILL.md` is a thin wrapper that
//! points agents here.

use clap::{Subcommand, ValueEnum};

const OVERVIEW: &str = include_str!("skill/overview.md");

/// Printed between pages when `get` is given several names. Every page
/// starts with a `# ` heading, so the boundaries stay visible.
const PAGE_SEPARATOR: &str = "\n---\n";

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// List the page names with a one-line summary each
    List,
    /// Print the named pages in the order given
    Get {
        /// Pages to print: `overview`, a command, or a guide
        #[arg(required = true, value_name = "NAME")]
        names: Vec<Page>,
    },
}

/// A page printed by `ravelact skill get <name>`. Command pages are named
/// after their subcommand (a test in `cli/mod.rs` keeps the two sets equal);
/// guide pages cover material that spans commands. Each variant's doc comment
/// is its one-line summary in the page list, `ravelact skill get --help`, and
/// shell completion.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// Conventions, global flags, output formats, exit codes, and the page list
    Overview,
    /// Forward walk from a trigger event (push, pull_request, ...)
    Trace,
    /// Summarize trigger events declared by workflows
    Triggers,
    /// List call sites that reference a workflow / action
    Callers,
    /// Reverse impact: which entry-points are affected by changed files
    Impact,
    /// Declared-but-unused report (workflows / actions / inputs / outputs)
    Orphans,
    /// Effective permissions scope across caller -> callee chains
    Permissions,
    /// Secrets propagation across reusable-workflow chains
    Secrets,
    /// Workflow dependency wiring consistency
    Wiring,
    /// Composite-action extraction candidates from duplicated step sequences
    Extract,
    /// Near-duplicate workflow clusters
    Dedup,
    /// Print IR as JSON
    Dump,
    /// Render the call graph as Mermaid
    Graph,
    /// Launch a local server that renders the workflow graph in a browser
    Browse,
    /// Build the IR and persist the cache
    Build,
    /// Generate a shell completion setup snippet
    Completion,
    /// Overlay SARIF findings (zizmor / actionlint) onto the call graph
    Findings,
    /// CI recipes that combine several commands
    Recipes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageKind {
    Overview,
    Command,
    Guide,
}

impl Page {
    pub(super) fn kind(self) -> PageKind {
        match self {
            Page::Overview => PageKind::Overview,
            Page::Findings | Page::Recipes => PageKind::Guide,
            _ => PageKind::Command,
        }
    }

    fn body(self) -> String {
        let body = match self {
            Page::Overview => return format!("{OVERVIEW}\n{}", page_list()),
            Page::Trace => include_str!("skill/trace.md"),
            Page::Triggers => include_str!("skill/triggers.md"),
            Page::Callers => include_str!("skill/callers.md"),
            Page::Impact => include_str!("skill/impact.md"),
            Page::Orphans => include_str!("skill/orphans.md"),
            Page::Permissions => include_str!("skill/permissions.md"),
            Page::Secrets => include_str!("skill/secrets.md"),
            Page::Wiring => include_str!("skill/wiring.md"),
            Page::Extract => include_str!("skill/extract.md"),
            Page::Dedup => include_str!("skill/dedup.md"),
            Page::Dump => include_str!("skill/dump.md"),
            Page::Graph => include_str!("skill/graph.md"),
            Page::Browse => include_str!("skill/browse.md"),
            Page::Build => include_str!("skill/build.md"),
            Page::Completion => include_str!("skill/completion.md"),
            Page::Findings => include_str!("skill/findings.md"),
            Page::Recipes => include_str!("skill/recipes.md"),
        };
        body.to_string()
    }
}

pub(super) fn run(action: &Action) {
    print!("{}", render(action));
}

fn render(action: &Action) -> String {
    match action {
        Action::List => page_list(),
        Action::Get { names } => names
            .iter()
            .map(|page| page.body())
            .collect::<Vec<_>>()
            .join(PAGE_SEPARATOR),
    }
}

/// Generated from `Page` rather than written into `overview.md`, and shared
/// by `list` and the overview, so neither can go stale or drift apart.
fn page_list() -> String {
    let mut out = String::from(
        "## Topics\n\nRun `ravelact skill get <name>...` to print one or more pages.\n\n",
    );
    for (heading, kind) in [
        (None, PageKind::Overview),
        (Some("Commands"), PageKind::Command),
        (Some("Guides"), PageKind::Guide),
    ] {
        if let Some(heading) = heading {
            out.push_str(&format!("\n### {heading}\n\n"));
        }
        for value in Page::value_variants()
            .iter()
            .filter(|page| page.kind() == kind)
            .filter_map(|page| page.to_possible_value())
        {
            let help = value
                .get_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            out.push_str(&format!("- `{}` — {help}\n", value.get_name()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(names: &[Page]) -> String {
        render(&Action::Get {
            names: names.to_vec(),
        })
    }

    #[test]
    fn every_page_starts_with_a_top_level_heading() {
        for page in Page::value_variants() {
            let body = get(&[*page]);
            assert!(body.starts_with("# "), "{page:?}: {body}");
            assert!(body.ends_with('\n') && !body.ends_with("\n\n"), "{page:?}");
        }
    }

    #[test]
    fn page_list_names_every_page_with_its_summary() {
        let out = render(&Action::List);
        for page in Page::value_variants() {
            let value = page.to_possible_value().unwrap();
            let help = value.get_help().unwrap();
            let line = format!("- `{}` — {help}\n", value.get_name());
            assert!(out.contains(&line), "missing {line:?}");
        }
        let commands = out.find("### Commands").unwrap();
        let guides = out.find("### Guides").unwrap();
        assert!(out.find("- `overview`").unwrap() < commands);
        assert!(commands < out.find("- `trace`").unwrap());
        assert!(guides < out.find("- `findings`").unwrap());
    }

    #[test]
    fn overview_ends_with_the_page_list() {
        let out = get(&[Page::Overview]);
        assert!(out.starts_with(OVERVIEW));
        assert!(out.ends_with(&format!("\n{}", render(&Action::List))));
    }

    #[test]
    fn get_prints_pages_in_order_given_with_repeats() {
        let out = get(&[Page::Impact, Page::Callers, Page::Impact]);
        let pages: Vec<&str> = out.split(PAGE_SEPARATOR).collect();
        assert_eq!(
            pages,
            [
                Page::Impact.body(),
                Page::Callers.body(),
                Page::Impact.body()
            ]
        );
    }
}
