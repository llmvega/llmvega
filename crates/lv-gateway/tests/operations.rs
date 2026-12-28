//! The files operators are given stay true to the gateway: every metric an alert or the dashboard
//! names is one the gateway exports, every alert leads to a runbook section that exists and is listed
//! in the monitoring guide, and the compose deployment's Prometheus loads the alerts.

use std::{collections::BTreeSet, path::PathBuf};

use serde_json::Value;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(repo().join(path)).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

/// Every `llmvega_…` name in `text`, with a histogram's `_bucket`, `_sum` and `_count` taken off.
fn metric_names(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some(at) = rest.find("llmvega_") {
        let after = &rest[at..];
        let end = after.find(|c: char| !(c.is_ascii_lowercase() || c == '_')).unwrap_or(after.len());
        let mut name = &after[..end];
        for suffix in ["_bucket", "_sum", "_count"] {
            name = name.strip_suffix(suffix).unwrap_or(name);
        }
        names.insert(name.to_string());
        rest = &after[end..];
    }
    names
}

/// The anchor GitHub gives a heading.
fn anchor(heading: &str) -> String {
    heading
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

fn rules() -> Vec<Value> {
    let alerts: Value = serde_saphyr::from_str(&read("deploy/compose/prometheus/alerts.yml")).expect("alerts.yml");
    let groups = alerts["groups"].as_array().expect("groups");
    groups.iter().flat_map(|g| g["rules"].as_array().expect("rules").clone()).collect()
}

fn exported() -> String {
    read("crates/lv-gateway/src/telemetry.rs")
}

#[test]
fn every_metric_an_alert_or_the_dashboard_names_is_exported() {
    let source = exported();
    let mut named = BTreeSet::new();
    for rule in rules() {
        named.extend(metric_names(rule["expr"].as_str().expect("expr")));
    }
    named.extend(metric_names(&read("deploy/compose/grafana/dashboards/llmvega.json")));
    assert!(named.len() > 10, "too few metrics found: {named:?}");
    let missing: Vec<_> = named.iter().filter(|n| !source.contains(&format!("\"{n}\""))).collect();
    assert!(missing.is_empty(), "named but never exported: {missing:?}");
}

#[test]
fn every_alert_leads_to_a_runbook_and_is_in_the_monitoring_guide() {
    let runbooks = read("operations/runbooks.md");
    let sections: BTreeSet<String> =
        runbooks.lines().filter_map(|l| l.strip_prefix("### ").or_else(|| l.strip_prefix("## "))).map(anchor).collect();
    let guide = read("operations/monitoring.md");
    let rules = rules();
    assert_eq!(rules.len(), 14);
    let mut names = BTreeSet::new();
    for rule in &rules {
        let name = rule["alert"].as_str().expect("alert");
        assert!(names.insert(name), "{name} is there twice");
        assert!(rule["annotations"]["summary"].is_string(), "{name} has no summary");
        let severity = rule["labels"]["severity"].as_str();
        assert!(matches!(severity, Some("critical" | "warning")), "{name} has no severity");
        let runbook = rule["annotations"]["runbook"].as_str().unwrap_or_default();
        let section = runbook
            .strip_prefix("operations/runbooks.md#")
            .unwrap_or_else(|| panic!("{name}: runbook {runbook:?} is not in operations/runbooks.md"));
        assert!(sections.contains(section), "{name}: no runbook section #{section}");
        assert!(guide.contains(&format!("`{name}`")), "{name} is not in monitoring.md");
        assert!(guide.contains(&format!("(runbooks.md#{section})")), "monitoring.md does not link #{section}");
    }
}

#[test]
fn the_compose_deployments_prometheus_loads_the_alerts() {
    let prometheus: Value =
        serde_saphyr::from_str(&read("deploy/compose/prometheus/prometheus.yml")).expect("prometheus.yml");
    assert_eq!(prometheus["rule_files"], serde_json::json!(["/etc/prometheus/alerts.yml"]));
    let compose = read("deploy/compose/docker-compose.prod.yml");
    assert!(compose.contains("./prometheus/alerts.yml:/etc/prometheus/alerts.yml:ro"));
}

#[test]
fn metric_names_are_found_in_queries() {
    assert_eq!(
        metric_names("histogram_quantile(0.95, sum by (le) (rate(llmvega_queue_wait_seconds_bucket[5m]))) > llmvega_x"),
        BTreeSet::from(["llmvega_queue_wait_seconds".to_string(), "llmvega_x".to_string()])
    );
    assert_eq!(anchor("Many requests are refused as unauthenticated"), "many-requests-are-refused-as-unauthenticated");
    assert_eq!(anchor("Erasing one person's or organization's data"), "erasing-one-persons-or-organizations-data");
}
