//! SARIF forms the overlay must accept: percent-encoded / `file:` /
//! absolute / base-relative artifact URIs, `results: null`, `rank: -1`, and
//! rules referenced by `ruleIndex` or `rule.id`.

mod common;

use assert_cmd::Command;
use serde_json::{json, Value};

use common::test_state_dir;

const WORKFLOW: &str =
    "name: w\non: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo\n";

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let workflows = dir.path().join(".github/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("plain.yaml"), WORKFLOW).unwrap();
        std::fs::write(workflows.join("my wf.yaml"), WORKFLOW).unwrap();
        Repo { dir }
    }

    /// Canonical root, as the IR records it.
    fn root(&self) -> String {
        self.dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    /// Run `trace push --findings` on `sarif` (which must succeed) and return
    /// the findings array.
    fn findings(&self, sarif: &Value) -> Vec<Value> {
        let file = self.dir.path().join("report.sarif");
        std::fs::write(&file, sarif.to_string()).unwrap();
        let mut cmd = Command::cargo_bin("ravelact").unwrap();
        cmd.env("NO_COLOR", "1")
            .env("XDG_STATE_HOME", test_state_dir())
            .env("HOME", test_state_dir())
            .arg("--root")
            .arg(self.dir.path())
            .args([
                "--no-cache",
                "trace",
                "push",
                "--format",
                "json",
                "--findings",
            ])
            .arg(&file);
        let out = cmd.assert().success().get_output().stdout.clone();
        let json: Value = serde_json::from_slice(&out).unwrap();
        json["findings"].as_array().cloned().unwrap_or_default()
    }
}

fn result_at(artifact_location: Value) -> Value {
    json!({
        "ruleId": "r1",
        "level": "warning",
        "message": { "text": "m" },
        "locations": [{ "physicalLocation": {
            "artifactLocation": artifact_location,
            "region": { "startLine": 7 }
        }}]
    })
}

fn run_with(results: Vec<Value>) -> Value {
    json!({ "version": "2.1.0", "runs": [{ "tool": { "driver": { "name": "t" } }, "results": results }] })
}

#[test]
fn escaped_file_and_absolute_uris_attach() {
    let repo = Repo::new();
    let root = repo.root();
    for uri in [
        ".github/workflows/my wf.yaml".to_string(),
        ".github/workflows/my%20wf.yaml".to_string(),
        format!("file://{root}/.github/workflows/my%20wf.yaml"),
        format!("{root}/.github/workflows/my wf.yaml"),
    ] {
        let findings = repo.findings(&run_with(vec![result_at(json!({ "uri": uri }))]));
        assert_eq!(findings.len(), 1, "uri {uri} was dropped");
    }
}

#[test]
fn uri_base_id_resolves_against_original_uri_base_ids() {
    let repo = Repo::new();
    let mut sarif = run_with(vec![result_at(
        json!({ "uri": "plain.yaml", "uriBaseId": "WF" }),
    )]);
    sarif["runs"][0]["originalUriBaseIds"] = json!({ "WF": { "uri": ".github/workflows/" } });
    assert_eq!(repo.findings(&sarif).len(), 1);
}

#[test]
fn null_results_is_an_empty_run() {
    let repo = Repo::new();
    let sarif = json!({ "version": "2.1.0", "runs": [{ "tool": { "driver": { "name": "t" } }, "results": null }] });
    assert!(repo.findings(&sarif).is_empty());
}

#[test]
fn unknown_rank_keeps_the_level() {
    let repo = Repo::new();
    let mut result = result_at(json!({ "uri": ".github/workflows/plain.yaml" }));
    result["level"] = json!("error");
    result["rank"] = json!(-1);
    let findings = repo.findings(&run_with(vec![result]));
    assert_eq!(findings[0]["finding"]["severity"], "error");
}

#[test]
fn rule_referenced_by_index_or_rule_id_keeps_rule_data() {
    let repo = Repo::new();
    let loc = json!({ "uri": ".github/workflows/plain.yaml" });
    let mut by_index = result_at(loc.clone());
    let mut by_rule_id = result_at(loc);
    for r in [&mut by_index, &mut by_rule_id] {
        r.as_object_mut().unwrap().remove("ruleId");
        r.as_object_mut().unwrap().remove("level");
    }
    by_index["ruleIndex"] = json!(0);
    by_rule_id["rule"] = json!({ "id": "R-ERR" });
    let mut sarif = run_with(vec![by_index, by_rule_id]);
    sarif["runs"][0]["tool"]["driver"]["rules"] = json!([{
        "id": "R-ERR",
        "shortDescription": { "text": "Serious rule" },
        "defaultConfiguration": { "level": "error" }
    }]);
    let findings = repo.findings(&sarif);
    assert_eq!(findings.len(), 2);
    for f in &findings {
        assert_eq!(f["finding"]["rule_id"], "R-ERR");
        assert_eq!(f["finding"]["title"], "Serious rule");
        assert_eq!(f["finding"]["severity"], "error");
    }
}

#[test]
fn absolute_base_from_another_machine_falls_back_to_the_relative_uri() {
    let repo = Repo::new();
    let mut sarif = run_with(vec![result_at(
        json!({ "uri": ".github/workflows/plain.yaml", "uriBaseId": "SRCROOT" }),
    )]);
    sarif["runs"][0]["originalUriBaseIds"] =
        json!({ "SRCROOT": { "uri": "file:///home/runner/work/r/r/" } });
    assert_eq!(repo.findings(&sarif).len(), 1);
}

#[test]
fn unreachable_bases_fall_back_to_the_relative_uri_chain() {
    let repo = Repo::new();
    for (bases, uri, base_id) in [
        (
            json!({ "B": { "uri": "file:///D:/a/r/r/" } }),
            ".github/workflows/plain.yaml",
            "B",
        ),
        (
            json!({ "R": { "uri": "file:///runner/" }, "B": { "uri": ".github/", "uriBaseId": "R" } }),
            "workflows/plain.yaml",
            "B",
        ),
    ] {
        let mut sarif = run_with(vec![result_at(json!({ "uri": uri, "uriBaseId": base_id }))]);
        sarif["runs"][0]["originalUriBaseIds"] = bases.clone();
        assert_eq!(repo.findings(&sarif).len(), 1, "bases {bases}");
    }
}

#[test]
fn absolute_report_paths_are_shown_repo_relative() {
    let repo = Repo::new();
    let uri = format!("file://{}/.github/workflows/plain.yaml", repo.root());
    let findings = repo.findings(&run_with(vec![result_at(json!({ "uri": uri }))]));
    assert_eq!(
        findings[0]["finding"]["location"]["path"],
        ".github/workflows/plain.yaml"
    );
}

#[test]
fn base_inside_the_repository_does_not_fall_back_to_the_unbased_uri() {
    let repo = Repo::new();
    let mut sarif = run_with(vec![result_at(
        json!({ "uri": ".github/workflows/plain.yaml", "uriBaseId": "SUB" }),
    )]);
    sarif["runs"][0]["originalUriBaseIds"] =
        json!({ "SUB": { "uri": format!("file://{}/vendor/x/", repo.root()) } });
    assert!(repo.findings(&sarif).is_empty());
}
