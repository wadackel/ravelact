//! Smoke tests for the `skill` subcommand against the built binary.
//!
//! Per-topic content checks live in the unit tests of `src/cli/skill.rs`,
//! which iterate every `Topic` variant; repeating the topic list here would
//! be a second copy to keep in sync.

use assert_cmd::Command;

mod common;
use common::test_state_dir;

fn bin() -> Command {
    let mut c = Command::cargo_bin("ravelact").expect("binary should be built");
    c.env("XDG_STATE_HOME", test_state_dir());
    c.env("HOME", test_state_dir());
    c
}

#[test]
fn skill_get_overview_prints_overview_and_topic_list() {
    let out = bin().args(["skill", "get", "overview"]).output().unwrap();
    assert!(out.status.success(), "skill get overview should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("# ravelact\n"),
        "overview heading: {stdout}"
    );
    for topic in ["overview", "callers", "findings", "recipes"] {
        assert!(
            stdout.contains(&format!("`{topic}`")),
            "topic list should name {topic}: {stdout}"
        );
    }
}

#[test]
fn skill_list_prints_the_topic_list_that_ends_the_overview() {
    let list = bin().args(["skill", "list"]).output().unwrap();
    assert!(list.status.success(), "skill list should succeed");
    let list = String::from_utf8_lossy(&list.stdout);
    assert!(list.starts_with("## Topics\n"), "list heading: {list}");
    let overview = bin().args(["skill", "get", "overview"]).output().unwrap();
    let overview = String::from_utf8_lossy(&overview.stdout);
    assert!(overview.ends_with(&*list), "overview: {overview}");
}

#[test]
fn skill_get_prints_each_named_topic_in_order() {
    let out = bin()
        .args(["skill", "get", "impact", "callers", "impact"])
        .output()
        .unwrap();
    assert!(out.status.success(), "skill get should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let headings: Vec<&str> = stdout
        .split("\n---\n")
        .map(|page| page.lines().next().unwrap_or_default())
        .collect();
    assert_eq!(
        headings,
        ["# `impact`", "# `callers <target>...`", "# `impact`"]
    );
}

#[test]
fn skill_get_with_unknown_topic_is_a_usage_error_listing_topics() {
    let out = bin().args(["skill", "get", "nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "unknown topic exits 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("possible values") && stderr.contains("overview"),
        "stderr should list topics: {stderr}"
    );
}

#[test]
fn skill_without_action_or_name_is_a_usage_error() {
    for args in [&["skill"][..], &["skill", "get"], &["skill", "impact"]] {
        let out = bin().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?} exits 2");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("Usage:"), "{args:?} prints usage: {stderr}");
    }
}

#[test]
fn skill_runs_outside_a_repository() {
    let dir = tempfile::tempdir().unwrap();
    let out = bin()
        .current_dir(dir.path())
        .args(["skill", "get", "findings"])
        .output()
        .unwrap();
    assert!(out.status.success(), "skill should not need a repository");
    assert!(
        std::fs::read_dir(dir.path()).unwrap().next().is_none(),
        "skill must not write into the working directory"
    );
}

#[test]
fn help_lists_skill_subcommand() {
    let out = bin().arg("--help").output().unwrap();
    assert!(out.status.success(), "--help should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|l| l.trim_start().starts_with("skill ")),
        "--help should list skill: {stdout}"
    );
}
