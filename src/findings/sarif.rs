//! Generic SARIF v2.1.0 reader.
//!
//! Normalizes any SARIF run into [`Finding`]s without branching on the tool
//! name (a typed [`FindingSource`] is derived from `tool.driver.name`, but
//! parsing behavior is identical for every tool). SARIF is deserialized with
//! serde structs — never parsed with regexes.
//!
//! ## Severity recovery
//!
//! SARIF's per-result `level` is coarse (`error`/`warning`/`note`/`none`), so
//! finer severity is recovered in priority order:
//!
//! 1. `properties["security-severity"]` (GitHub convention, a 0–10 number)
//! 2. `result.rank` (SARIF, 0–100; an absent or out-of-range rank means
//!    "unknown" and is skipped)
//! 3. a known per-result severity property from [`SEVERITY_PROPERTY_KEYS`]
//!    (e.g. zizmor emits `properties["zizmor/severity"] = "High"`)
//! 4. the SARIF `level`, resolving the result-level value against the rule's
//!    `defaultConfiguration.level`.

use std::collections::HashMap;
use std::path::PathBuf;

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use super::model::{Finding, FindingId, FindingSource, FindingTag, Location, Severity};

/// Per-result property keys, in preference order, that may carry a finer
/// severity than the coarse SARIF `level`. Generic across tools; extend this
/// list as new SARIF-emitting tools are adopted.
const SEVERITY_PROPERTY_KEYS: &[&str] = &["zizmor/severity", "severity"];

/// SARIF lets many array properties be `null` (notably `results`, §3.14.23);
/// read `null` the same as an absent property.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct SarifDoc {
    #[serde(default, deserialize_with = "null_as_default")]
    runs: Vec<SarifRun>,
}

#[derive(Debug, Deserialize)]
struct SarifRun {
    tool: SarifTool,
    #[serde(default, deserialize_with = "null_as_default")]
    results: Vec<SarifResult>,
    #[serde(
        default,
        rename = "originalUriBaseIds",
        deserialize_with = "null_as_default"
    )]
    original_uri_base_ids: HashMap<String, Option<SarifArtifactLocation>>,
}

#[derive(Debug, Deserialize)]
struct SarifTool {
    driver: SarifDriver,
}

#[derive(Debug, Deserialize)]
struct SarifDriver {
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    rules: Vec<SarifRule>,
}

#[derive(Debug, Deserialize)]
struct SarifRule {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "shortDescription")]
    short_description: Option<SarifText>,
    #[serde(default, rename = "defaultConfiguration")]
    default_configuration: Option<SarifDefaultConfig>,
    #[serde(default)]
    properties: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct SarifDefaultConfig {
    #[serde(default)]
    level: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SarifText {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SarifResult {
    #[serde(default, rename = "ruleId")]
    rule_id: Option<String>,
    #[serde(default, rename = "ruleIndex")]
    rule_index: Option<i64>,
    #[serde(default)]
    rule: Option<SarifRuleReference>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    rank: Option<f64>,
    #[serde(default)]
    message: Option<SarifText>,
    #[serde(default, deserialize_with = "null_as_default")]
    locations: Vec<SarifLocation>,
    #[serde(default)]
    properties: Map<String, Value>,
}

/// `result.rule` (§3.27.7): a reference to the rule descriptor, usable in
/// place of `ruleId` / `ruleIndex`.
#[derive(Debug, Deserialize)]
struct SarifRuleReference {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    index: Option<i64>,
    /// Present when the index points into an extension's rules, not the
    /// driver's.
    #[serde(default, rename = "toolComponent")]
    tool_component: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct SarifLocation {
    #[serde(default, rename = "physicalLocation")]
    physical_location: Option<SarifPhysicalLocation>,
}

#[derive(Debug, Deserialize)]
struct SarifPhysicalLocation {
    #[serde(default, rename = "artifactLocation")]
    artifact_location: Option<SarifArtifactLocation>,
    #[serde(default)]
    region: Option<SarifRegion>,
}

#[derive(Debug, Deserialize)]
struct SarifArtifactLocation {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default, rename = "uriBaseId")]
    uri_base_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SarifRegion {
    #[serde(default, rename = "startLine")]
    start_line: Option<u32>,
    #[serde(default, rename = "startColumn")]
    start_column: Option<u32>,
    #[serde(default, rename = "endLine")]
    end_line: Option<u32>,
    #[serde(default, rename = "endColumn")]
    end_column: Option<u32>,
}

/// Parse a SARIF document into normalized findings.
pub fn parse(json: &str) -> anyhow::Result<Vec<Finding>> {
    let doc: SarifDoc = serde_json::from_str(json)?;
    let mut findings = Vec::new();

    for run in &doc.runs {
        let source = FindingSource::from_driver_name(&run.tool.driver.name);
        let rules = RuleIndex::build(&run.tool.driver.rules);

        for result in &run.results {
            let rule = rules.resolve(result);
            let rule_id = result_rule_id(result, rule);

            let severity = recover_severity(result, rule);
            let location = result_location(result, &run.original_uri_base_ids);
            let message = result
                .message
                .as_ref()
                .and_then(|m| m.text.clone())
                .unwrap_or_default();
            let title = rule_title(&rule_id, rule);
            let tags = rule.map(collect_tags).unwrap_or_default();
            let id = synthesize_id(&source, &rule_id, &location);

            findings.push(Finding {
                id,
                source: source.clone(),
                rule_id,
                title,
                message,
                severity,
                location,
                tags,
            });
        }
    }

    Ok(findings)
}

/// Lookup of rule metadata within a single run.
struct RuleIndex<'a> {
    rules: &'a [SarifRule],
    by_id: HashMap<&'a str, &'a SarifRule>,
}

impl<'a> RuleIndex<'a> {
    fn build(rules: &'a [SarifRule]) -> RuleIndex<'a> {
        let by_id = rules.iter().map(|r| (r.id.as_str(), r)).collect();
        RuleIndex { rules, by_id }
    }

    /// Resolve a result's rule descriptor: by id (`ruleId`, else `rule.id`)
    /// first, then by array index (`ruleIndex`, else `rule.index`).
    fn resolve(&self, result: &SarifResult) -> Option<&'a SarifRule> {
        let by_id = result_explicit_rule_id(result).and_then(|id| self.by_id.get(id).copied());
        by_id.or_else(|| {
            if result
                .rule
                .as_ref()
                .is_some_and(|r| r.tool_component.is_some())
            {
                return None;
            }
            let index = result
                .rule_index
                .or_else(|| result.rule.as_ref().and_then(|r| r.index))?;
            let rule = self.rules.get(usize::try_from(index).ok()?)?;
            // An id that names some other rule is not made right by the index.
            match result_explicit_rule_id(result) {
                // Hierarchical ids (`CA2101/1`) extend the descriptor's id.
                Some(id) => {
                    (id == rule.id || id.starts_with(&format!("{}/", rule.id))).then_some(rule)
                }
                None => Some(rule),
            }
        })
    }
}

fn result_explicit_rule_id(result: &SarifResult) -> Option<&str> {
    result
        .rule_id
        .as_deref()
        .or_else(|| result.rule.as_ref().and_then(|r| r.id.as_deref()))
        .filter(|id| !id.is_empty())
}

/// The id a result reports: its own `ruleId` / `rule.id`, else the id of the
/// descriptor it pointed at by index.
fn result_rule_id(result: &SarifResult, rule: Option<&SarifRule>) -> String {
    result_explicit_rule_id(result)
        .map(str::to_string)
        .or_else(|| rule.map(|r| r.id.clone()))
        .unwrap_or_default()
}

/// Recover a normalized severity using the documented priority order.
fn recover_severity(result: &SarifResult, rule: Option<&SarifRule>) -> Severity {
    // 1. security-severity (result props first, then rule props).
    if let Some(sev) = security_severity(&result.properties)
        .or_else(|| rule.and_then(|r| security_severity(&r.properties)))
    {
        return sev;
    }
    // 2. SARIF rank (0–100). Absent defaults to -1.0, "unknown" (§3.27.25);
    //    that and any other out-of-range value is not a score and must not
    //    override the level.
    if let Some(rank) = result.rank.filter(|r| (0.0..=100.0).contains(r)) {
        return severity_from_rank(rank);
    }
    // 3. known per-result severity property (e.g. zizmor/severity).
    if let Some(sev) = severity_from_known_property(&result.properties)
        .or_else(|| rule.and_then(|r| severity_from_known_property(&r.properties)))
    {
        return sev;
    }
    // 4. SARIF level, with the rule's defaultConfiguration as fallback.
    let level = result
        .level
        .clone()
        .or_else(|| {
            rule.and_then(|r| r.default_configuration.as_ref())
                .and_then(|c| c.level.clone())
        })
        .unwrap_or_else(|| "warning".to_string());
    severity_from_level(&level)
}

/// `security-severity` is a 0–10 score conventionally stored as a string.
fn security_severity(props: &Map<String, Value>) -> Option<Severity> {
    let raw = props.get("security-severity")?;
    let score = match raw {
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    // GitHub convention: >=7 high (incl. critical >=9), 4–6.9 medium, >0 low.
    Some(if score >= 7.0 {
        Severity::High
    } else if score >= 4.0 {
        Severity::Medium
    } else if score > 0.0 {
        Severity::Low
    } else {
        Severity::Info
    })
}

fn severity_from_rank(rank: f64) -> Severity {
    if rank >= 80.0 {
        Severity::High
    } else if rank >= 50.0 {
        Severity::Medium
    } else if rank > 0.0 {
        Severity::Low
    } else {
        Severity::Info
    }
}

fn severity_from_known_property(props: &Map<String, Value>) -> Option<Severity> {
    for key in SEVERITY_PROPERTY_KEYS {
        if let Some(Value::String(s)) = props.get(*key) {
            return Some(severity_from_word(s));
        }
    }
    None
}

/// Map a severity word (from a tool property or SARIF level) to [`Severity`].
fn severity_from_word(word: &str) -> Severity {
    match word.trim().to_ascii_lowercase().as_str() {
        "critical" | "error" => Severity::Error,
        "high" => Severity::High,
        "medium" | "moderate" | "warning" => Severity::Medium,
        "low" | "note" => Severity::Low,
        "info" | "informational" | "none" => Severity::Info,
        _ => Severity::Medium,
    }
}

/// SARIF `level` is one of error/warning/note/none.
fn severity_from_level(level: &str) -> Severity {
    match level.trim().to_ascii_lowercase().as_str() {
        "error" => Severity::Error,
        "warning" => Severity::Medium,
        "note" => Severity::Low,
        "none" => Severity::Info,
        _ => Severity::Medium,
    }
}

fn rule_title(rule_id: &str, rule: Option<&SarifRule>) -> String {
    rule.and_then(|r| {
        r.short_description
            .as_ref()
            .and_then(|d| d.text.clone())
            .or_else(|| r.name.clone())
    })
    .unwrap_or_else(|| rule_id.to_string())
}

fn collect_tags(rule: &SarifRule) -> Vec<FindingTag> {
    rule.properties
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| FindingTag(s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Take the primary (`locations[0]`) physical location. The URI is resolved
/// against `originalUriBaseIds`, percent-decoded and reduced to a forward-slash
/// path; an absolute path is left for the attachment resolver to reconcile
/// against the repository root.
fn result_location(
    result: &SarifResult,
    bases: &HashMap<String, Option<SarifArtifactLocation>>,
) -> Location {
    let phys = result
        .locations
        .first()
        .and_then(|l| l.physical_location.as_ref());
    let artifact = phys.and_then(|p| p.artifact_location.as_ref());
    let uri = artifact
        .map(|a| resolve_uri(a, bases, 0))
        .unwrap_or_default();
    let region = phys.and_then(|p| p.region.as_ref());
    let unbased_path = artifact
        .filter(|a| a.uri_base_id.is_some())
        .map(|a| relative_tail(a, bases, 0))
        .filter(|tail| !tail.is_empty() && *tail != uri)
        .map(|tail| PathBuf::from(normalize_uri(&tail)));
    Location {
        path: normalize_uri(&uri).into(),
        unbased_path,
        start_line: region.and_then(|r| r.start_line),
        start_column: region.and_then(|r| r.start_column),
        end_line: region.and_then(|r| r.end_line),
        end_column: region.and_then(|r| r.end_column),
    }
}

/// Guards against `originalUriBaseIds` entries that refer to each other.
const MAX_URI_BASE_DEPTH: usize = 8;

/// Join a relative `uri` onto the base named by `uriBaseId` (§3.4.4). A base
/// id absent from `originalUriBaseIds` (e.g. `%SRCROOT%`) leaves the `uri`
/// relative to the repository root, which is what the resolver assumes anyway.
fn resolve_uri(
    location: &SarifArtifactLocation,
    bases: &HashMap<String, Option<SarifArtifactLocation>>,
    depth: usize,
) -> String {
    let uri = location.uri.clone().unwrap_or_default();
    if is_absolute_uri(&uri) || depth >= MAX_URI_BASE_DEPTH {
        return uri;
    }
    let base = location
        .uri_base_id
        .as_deref()
        .and_then(|id| bases.get(id)?.as_ref())
        .map(|b| resolve_uri(b, bases, depth + 1))
        .filter(|b| !b.is_empty());
    match base {
        Some(base) => join_base(&base, &uri),
        None => uri,
    }
}

/// The part of the joined URI that comes from relative references only: the
/// chain of `uri`s up to, not including, the first absolute base. Empty when
/// the location itself is absolute.
fn relative_tail(
    location: &SarifArtifactLocation,
    bases: &HashMap<String, Option<SarifArtifactLocation>>,
    depth: usize,
) -> String {
    let uri = location.uri.clone().unwrap_or_default();
    if is_absolute_uri(&uri) || depth >= MAX_URI_BASE_DEPTH {
        return String::new();
    }
    let prefix = location
        .uri_base_id
        .as_deref()
        .and_then(|id| bases.get(id)?.as_ref())
        .map(|b| relative_tail(b, bases, depth + 1))
        .unwrap_or_default();
    join_base(&prefix, &uri)
}

fn join_base(base: &str, uri: &str) -> String {
    if base.is_empty() || base.ends_with('/') {
        format!("{base}{uri}")
    } else {
        format!("{base}/{uri}")
    }
}

fn is_absolute_uri(uri: &str) -> bool {
    uri.starts_with('/') || uri.starts_with('\\') || uri.to_ascii_lowercase().starts_with("file:")
}

/// Normalize a SARIF artifact URI to a forward-slash path: `file:` URIs lose
/// their scheme (and `localhost` authority), percent-escapes are decoded.
/// The result is repo-relative unless the URI was absolute.
fn normalize_uri(uri: &str) -> String {
    let without_scheme = match uri.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("file:") => {
            let rest = &uri[5..];
            match rest.strip_prefix("//") {
                // `file:///abs` and `file://localhost/abs` are absolute;
                // `file://rel/path` is a non-standard relative form.
                Some(authority_and_path) => authority_and_path
                    .strip_prefix("localhost")
                    .filter(|path| path.starts_with('/'))
                    .unwrap_or(authority_and_path),
                None => rest,
            }
        }
        _ => uri,
    };
    let decoded = percent_decode_str(without_scheme).decode_utf8_lossy();
    let path = decoded.replace('\\', "/");
    // `file:///C:/x` decodes to `/C:/x`; drop the slash before a drive letter.
    match path.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => path[1..].to_string(),
        _ => path,
    }
}

fn synthesize_id(source: &FindingSource, rule_id: &str, location: &Location) -> FindingId {
    let line = location
        .start_line
        .map(|l| l.to_string())
        .unwrap_or_else(|| "?".to_string());
    let col = location
        .start_column
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string());
    FindingId(format!(
        "{}:{}:{}:{}:{}",
        source.label(),
        rule_id,
        location.path.to_string_lossy(),
        line,
        col,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(results: &str, rules: &str) -> String {
        format!(
            r#"{{
              "version": "2.1.0",
              "runs": [{{
                "tool": {{ "driver": {{ "name": "zizmor", "rules": [{rules}] }} }},
                "results": [{results}]
              }}]
            }}"#
        )
    }

    #[test]
    fn maps_driver_name_to_source() {
        let json = doc(
            r#"{ "ruleId": "x", "level": "error", "locations": [] }"#,
            "",
        );
        let findings = parse(&json).unwrap();
        assert_eq!(findings[0].source, FindingSource::Zizmor);
    }

    #[test]
    fn unknown_driver_name_is_external() {
        let json = r#"{"runs":[{"tool":{"driver":{"name":"customtool"}},"results":[
            {"ruleId":"r","level":"warning","locations":[]}]}]}"#;
        let findings = parse(json).unwrap();
        assert_eq!(
            findings[0].source,
            FindingSource::External("customtool".to_string())
        );
    }

    #[test]
    fn severity_from_level_only() {
        let json = doc(
            r#"
            { "ruleId": "e", "level": "error", "locations": [] },
            { "ruleId": "w", "level": "warning", "locations": [] },
            { "ruleId": "n", "level": "note", "locations": [] },
            { "ruleId": "z", "level": "none", "locations": [] }
        "#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(f[1].severity, Severity::Medium);
        assert_eq!(f[2].severity, Severity::Low);
        assert_eq!(f[3].severity, Severity::Info);
    }

    #[test]
    fn security_severity_takes_priority_over_level() {
        // level says warning, but security-severity 9.0 wins -> High.
        let json = doc(
            r#"{ "ruleId": "x", "level": "warning",
                 "properties": { "security-severity": "9.0" }, "locations": [] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::High);
    }

    #[test]
    fn security_severity_tiers() {
        let mk = |score: &str| {
            let json = doc(
                &format!(
                    r#"{{ "ruleId": "x", "level": "note",
                          "properties": {{ "security-severity": "{score}" }}, "locations": [] }}"#
                ),
                "",
            );
            parse(&json).unwrap()[0].severity
        };
        assert_eq!(mk("9.5"), Severity::High);
        assert_eq!(mk("7.0"), Severity::High);
        assert_eq!(mk("5.0"), Severity::Medium);
        assert_eq!(mk("1.0"), Severity::Low);
        assert_eq!(mk("0"), Severity::Info);
    }

    #[test]
    fn rank_used_when_no_security_severity() {
        let json = doc(
            r#"{ "ruleId": "x", "level": "note", "rank": 85.0, "locations": [] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::High);
    }

    #[test]
    fn known_property_recovers_finer_severity_than_level() {
        // zizmor: level=error but zizmor/severity=Medium should win over level.
        let json = doc(
            r#"{ "ruleId": "zizmor/x", "level": "error",
                 "properties": { "zizmor/severity": "Medium" }, "locations": [] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::Medium);
    }

    #[test]
    fn priority_order_security_severity_over_known_property() {
        // Both present: security-severity (3.0 -> Low) beats zizmor/severity High.
        let json = doc(
            r#"{ "ruleId": "x", "level": "error",
                 "properties": { "security-severity": "3.0", "zizmor/severity": "High" },
                 "locations": [] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::Low);
    }

    #[test]
    fn default_configuration_level_is_fallback() {
        // Result has no level; rule.defaultConfiguration.level = error.
        let json = doc(
            r#"{ "ruleId": "rule-1", "locations": [] }"#,
            r#"{ "id": "rule-1", "defaultConfiguration": { "level": "error" } }"#,
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::Error);
    }

    #[test]
    fn extracts_location_and_tags_and_title() {
        let json = doc(
            r#"{ "ruleId": "rule-1", "level": "error",
                 "message": { "text": "boom" },
                 "locations": [{ "physicalLocation": {
                     "artifactLocation": { "uri": ".github/workflows/ci.yml" },
                     "region": { "startLine": 12, "startColumn": 7, "endLine": 12, "endColumn": 20 }
                 }}] }"#,
            r#"{ "id": "rule-1", "shortDescription": { "text": "Rule One" },
                 "properties": { "tags": ["security", "audit"] } }"#,
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].message, "boom");
        assert_eq!(f[0].title, "Rule One");
        assert_eq!(
            f[0].location.path.to_string_lossy(),
            ".github/workflows/ci.yml"
        );
        assert_eq!(f[0].location.start_line, Some(12));
        assert_eq!(f[0].location.start_column, Some(7));
        assert!(f[0].tags.iter().any(|t| t.is_security()));
    }

    #[test]
    fn normalizes_file_uri_prefix() {
        let json = doc(
            r#"{ "ruleId": "r", "level": "warning",
                 "locations": [{ "physicalLocation": {
                     "artifactLocation": { "uri": "file://.github/workflows/ci.yml" } } }] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(
            f[0].location.path.to_string_lossy(),
            ".github/workflows/ci.yml"
        );
    }

    #[test]
    fn synthesized_id_is_stable_and_distinct() {
        let json = doc(
            r#"
            { "ruleId": "r", "level": "warning", "locations": [{ "physicalLocation": {
                "artifactLocation": { "uri": "a.yml" }, "region": { "startLine": 1, "startColumn": 2 } } }] },
            { "ruleId": "r", "level": "warning", "locations": [{ "physicalLocation": {
                "artifactLocation": { "uri": "a.yml" }, "region": { "startLine": 9, "startColumn": 2 } } }] }
        "#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].id, FindingId("zizmor:r:a.yml:1:2".to_string()));
        assert_ne!(f[0].id, f[1].id);
    }

    fn path_of(uri: &str, run_extra: &str) -> String {
        let json = format!(
            r#"{{"runs":[{{"tool":{{"driver":{{"name":"t"}}}}{run_extra},"results":[
                {{"ruleId":"r","locations":[{{"physicalLocation":{{
                    "artifactLocation":{uri}}}}}]}}]}}]}}"#
        );
        parse(&json).unwrap()[0]
            .location
            .path
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn decodes_percent_escapes_in_uri() {
        assert_eq!(
            path_of(r#"{"uri":".github/workflows/my%20wf.yaml"}"#, ""),
            ".github/workflows/my wf.yaml"
        );
    }

    #[test]
    fn file_uris_become_absolute_paths() {
        assert_eq!(
            path_of(r#"{"uri":"file:///repo/a%20b/ci.yml"}"#, ""),
            "/repo/a b/ci.yml"
        );
        assert_eq!(
            path_of(r#"{"uri":"file://localhost/repo/ci.yml"}"#, ""),
            "/repo/ci.yml"
        );
        assert_eq!(
            path_of(r#"{"uri":"file:///C:/repo/ci.yml"}"#, ""),
            "C:/repo/ci.yml"
        );
    }

    #[test]
    fn uri_base_id_is_joined_onto_original_uri_base_ids() {
        let bases = r#","originalUriBaseIds":{
            "WF":{"uri":".github/workflows/"},
            "ROOT":{"uri":"file:///repo"},
            "SUB":{"uri":"sub/","uriBaseId":"ROOT"}}"#;
        assert_eq!(
            path_of(r#"{"uri":"ci.yml","uriBaseId":"WF"}"#, bases),
            ".github/workflows/ci.yml"
        );
        assert_eq!(
            path_of(r#"{"uri":"ci.yml","uriBaseId":"SUB"}"#, bases),
            "/repo/sub/ci.yml"
        );
    }

    #[test]
    fn unknown_uri_base_id_stays_relative_to_the_root() {
        assert_eq!(
            path_of(r#"{"uri":"a/ci.yml","uriBaseId":"%SRCROOT%"}"#, ""),
            "a/ci.yml"
        );
    }

    #[test]
    fn cyclic_uri_base_ids_terminate() {
        let bases = r#","originalUriBaseIds":{
            "A":{"uri":"a/","uriBaseId":"B"},"B":{"uri":"b/","uriBaseId":"A"}}"#;
        let path = path_of(r#"{"uri":"ci.yml","uriBaseId":"A"}"#, bases);
        assert!(path.ends_with("ci.yml"));
    }

    #[test]
    fn null_results_and_rules_are_empty() {
        let json = r#"{"runs":[{"tool":{"driver":{"name":"t","rules":null}},"results":null}]}"#;
        assert!(parse(json).unwrap().is_empty());
    }

    #[test]
    fn unknown_rank_does_not_override_level() {
        let json = doc(
            r#"{ "ruleId": "a", "level": "error", "rank": -1, "locations": [] },
               { "ruleId": "b", "level": "error", "rank": 0, "locations": [] },
               { "ruleId": "c", "level": "note", "rank": 250, "locations": [] }"#,
            "",
        );
        let f = parse(&json).unwrap();
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(f[1].severity, Severity::Info);
        assert_eq!(f[2].severity, Severity::Low);
    }

    #[test]
    fn rule_resolved_by_rule_index_or_rule_id() {
        let rules = r#"{ "id": "R0", "shortDescription": { "text": "Zero" } },
            { "id": "R1", "shortDescription": { "text": "One" },
              "defaultConfiguration": { "level": "error" } }"#;
        let json = doc(
            r#"{ "ruleIndex": 1, "locations": [] },
               { "rule": { "id": "R1" }, "locations": [] },
               { "rule": { "index": 1 }, "locations": [] },
               { "ruleId": "R1", "ruleIndex": 0, "locations": [] },
               { "ruleIndex": 7, "locations": [] },
               { "ruleIndex": -1, "locations": [] }"#,
            rules,
        );
        let f = parse(&json).unwrap();
        for finding in &f[..3] {
            assert_eq!(finding.rule_id, "R1");
            assert_eq!(finding.title, "One");
            assert_eq!(finding.severity, Severity::Error);
        }
        // An explicit ruleId wins over a disagreeing index.
        assert_eq!(f[3].title, "One");
        // Out-of-range or negative indexes resolve nothing.
        for finding in &f[4..] {
            assert_eq!(finding.rule_id, "");
            assert_eq!(finding.severity, Severity::Medium);
        }
    }

    #[test]
    fn unbased_uri_is_kept_when_a_base_was_joined() {
        let json = r#"{"runs":[{"tool":{"driver":{"name":"t"}},
            "originalUriBaseIds":{"ROOT":{"uri":"file:///runner/work/"},"NULL":null},
            "results":[
              {"ruleId":"a","locations":[{"physicalLocation":{"artifactLocation":
                {"uri":"ci%20x.yml","uriBaseId":"ROOT"}}}]},
              {"ruleId":"b","locations":[{"physicalLocation":{"artifactLocation":
                {"uri":"ci.yml","uriBaseId":"NULL"}}}]},
              {"ruleId":"c","locations":[{"physicalLocation":{"artifactLocation":
                {"uri":"ci.yml"}}}]}]}]}"#;
        let f = parse(json).unwrap();
        assert_eq!(
            f[0].location.path.to_string_lossy(),
            "/runner/work/ci x.yml"
        );
        assert_eq!(
            f[0].location
                .unbased_path
                .as_deref()
                .map(|p| p.to_string_lossy()),
            Some("ci x.yml".into())
        );
        assert_eq!(f[1].location.path.to_string_lossy(), "ci.yml");
        assert_eq!(f[1].location.unbased_path, None);
        assert_eq!(f[2].location.unbased_path, None);
    }

    #[test]
    fn rule_index_does_not_override_an_unmatched_rule_id() {
        let rules = r#"{ "id": "R0", "shortDescription": { "text": "Zero" } }"#;
        let json = doc(
            r#"{ "ruleId": "other", "ruleIndex": 0, "locations": [] },
               { "ruleId": "other", "ruleIndex": 0,
                 "rule": { "toolComponent": { "index": 0 } }, "locations": [] },
               { "ruleIndex": 0, "rule": { "toolComponent": { "index": 0 } },
                 "locations": [] }"#,
            rules,
        );
        for finding in parse(&json).unwrap() {
            assert_eq!(finding.title, finding.rule_id);
        }
    }

    #[test]
    fn hierarchical_rule_id_resolves_by_index() {
        let json = doc(
            r#"{ "ruleId": "R0/1", "ruleIndex": 0, "locations": [] }"#,
            r#"{ "id": "R0", "shortDescription": { "text": "Zero" } }"#,
        );
        assert_eq!(parse(&json).unwrap()[0].title, "Zero");
    }

    #[test]
    fn empty_runs_yields_no_findings() {
        assert!(parse(r#"{"runs":[]}"#).unwrap().is_empty());
    }
}
