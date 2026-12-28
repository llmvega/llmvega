//! Costs in the FinOps FOCUS format (version 1.4, Cost and Usage dataset), for FinOps tools: as an
//! export a caller asks for, and as a daily file written to a bucket.
//!
//! Each row is one day's use through one key, by one team, project and organization, of one
//! deployment of one model group for one kind of call. The organization is the billing account and
//! the team the sub account. Costs are what the gateway worked out from its prices (the catalog's or
//! the overrides); with no discounts or commitments known, billed, list, contracted and effective
//! cost are the same. Columns the gateway has nothing for, such as commitment discounts, capacity
//! reservations, invoices and regions, are left out, as the specification allows for conditional
//! columns; extra detail is in `x_` columns.

use std::{collections::HashMap, sync::Arc};

use chrono::{Datelike, NaiveDate, Timelike, Utc};
use lv_cache::ObjectWriter;
use lv_config::FocusConfig;
use lv_store::{FocusRow, Visibility, csv_rows};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    cache::{azure_target, s3_target},
};

/// In the order they are written.
pub(crate) const COLUMNS: [&str; 47] = [
    "BilledCost",
    "BillingAccountId",
    "BillingAccountName",
    "BillingAccountType",
    "BillingCurrency",
    "BillingPeriodEnd",
    "BillingPeriodStart",
    "ChargeCategory",
    "ChargeClass",
    "ChargeDescription",
    "ChargeFrequency",
    "ChargePeriodEnd",
    "ChargePeriodStart",
    "ConsumedQuantity",
    "ConsumedUnit",
    "ContractedCost",
    "EffectiveCost",
    "HostProviderName",
    "InvoiceIssuerName",
    "ListCost",
    "PricingCategory",
    "PricingQuantity",
    "PricingUnit",
    "ResourceId",
    "ResourceName",
    "ResourceType",
    "ServiceCategory",
    "ServiceName",
    "ServiceProviderName",
    "ServiceSubcategory",
    "SkuId",
    "SubAccountId",
    "SubAccountName",
    "SubAccountType",
    "Tags",
    "x_ApiKeyId",
    "x_ApiKeyName",
    "x_ProjectId",
    "x_ProjectName",
    "x_ModelGroup",
    "x_CallType",
    "x_Requests",
    "x_InputTokens",
    "x_OutputTokens",
    "x_CacheReadTokens",
    "x_CacheWriteTokens",
    "x_ReasoningTokens",
];

/// The most rows in one file; a larger day is refused rather than cut short.
pub(crate) const MOST_ROWS: usize = 500_000;

/// The cloud a provider's models run on, where that is not the provider itself.
fn host_of(provider: &str) -> &str {
    match provider {
        "azure" | "azure_ai" => "Microsoft",
        "bedrock" => "Amazon Web Services",
        "vertex_ai" | "vertex_ai_anthropic" => "Google Cloud",
        other => other,
    }
}

fn midnight(day: NaiveDate) -> String {
    format!("{day}T00:00:00Z")
}

fn month_bounds(day: NaiveDate) -> (NaiveDate, NaiveDate) {
    let start = day.with_day(1).expect("every month has a first day");
    let end = if start.month() == 12 {
        NaiveDate::from_ymd_opt(start.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(start.year(), start.month() + 1, 1)
    }
    .expect("the first of a month exists");
    (start, end)
}

/// One FOCUS row. `models` gives each deployment's upstream model, for the SKU.
pub(crate) fn row(r: &FocusRow, models: &HashMap<String, String>) -> Value {
    let cost = r.spend.normalize().to_string();
    let tokens = r.prompt_tokens + r.completion_tokens;
    // Most models are priced by the token; some calls, such as images, by the request.
    let (quantity, unit) = if tokens > 0 { (tokens, "Tokens") } else { (r.requests, "Requests") };
    let (period_start, period_end) = month_bounds(r.day);
    let account_id = r.organization_id.map_or_else(|| "unassigned".to_string(), |o| o.to_string());
    let account_name = match (&r.organization_name, r.organization_id) {
        (Some(name), _) => name.clone(),
        (None, Some(id)) => id.to_string(),
        (None, None) => "No organization".to_string(),
    };
    let sku = models.get(&r.deployment_id).cloned().unwrap_or_else(|| r.model_group.clone());
    let mut tags = Map::new();
    tags.insert("llmvega/model_group".into(), json!(r.model_group));
    tags.insert("llmvega/call_type".into(), json!(r.call_type));
    if let Some(project) = &r.project_name {
        tags.insert("llmvega/project".into(), json!(project));
    }
    if let Some(key) = &r.key_name {
        tags.insert("llmvega/key".into(), json!(key));
    }
    let id = |u: Option<uuid::Uuid>| u.map_or(Value::Null, |u| json!(u.to_string()));
    let text = |s: &Option<String>| s.as_ref().map_or(Value::Null, |s| json!(s));
    let team = r.team_id.is_some();
    let cells: Vec<(&str, Value)> = vec![
        ("BilledCost", json!(cost)),
        ("BillingAccountId", json!(account_id)),
        ("BillingAccountName", json!(account_name)),
        ("BillingAccountType", json!("Organization")),
        ("BillingCurrency", json!("USD")),
        ("BillingPeriodEnd", json!(midnight(period_end))),
        ("BillingPeriodStart", json!(midnight(period_start))),
        ("ChargeCategory", json!("Usage")),
        ("ChargeClass", Value::Null),
        (
            "ChargeDescription",
            json!(format!("{} calls to {} through deployment {}", r.call_type, r.model_group, r.deployment_id)),
        ),
        ("ChargeFrequency", json!("Usage-Based")),
        ("ChargePeriodEnd", json!(midnight(r.day.succ_opt().expect("a day has a next")))),
        ("ChargePeriodStart", json!(midnight(r.day))),
        ("ConsumedQuantity", json!(quantity.to_string())),
        ("ConsumedUnit", json!(unit)),
        ("ContractedCost", json!(cost)),
        ("EffectiveCost", json!(cost)),
        ("HostProviderName", json!(host_of(&r.provider))),
        ("InvoiceIssuerName", json!(r.provider)),
        ("ListCost", json!(cost)),
        ("PricingCategory", json!("Standard")),
        ("PricingQuantity", json!(quantity.to_string())),
        ("PricingUnit", json!(unit)),
        ("ResourceId", json!(r.deployment_id)),
        ("ResourceName", json!(format!("{} ({})", r.deployment_id, r.model_group))),
        ("ResourceType", json!("Model Deployment")),
        ("ServiceCategory", json!("AI and Machine Learning")),
        ("ServiceName", json!(r.provider)),
        ("ServiceProviderName", json!(r.provider)),
        ("ServiceSubcategory", json!("Generative AI")),
        ("SkuId", json!(sku)),
        ("SubAccountId", id(r.team_id)),
        (
            "SubAccountName",
            if team {
                r.team_name.clone().map_or_else(|| json!(r.team_id.map(|t| t.to_string())), |n| json!(n))
            } else {
                Value::Null
            },
        ),
        ("SubAccountType", if team { json!("Team") } else { Value::Null }),
        ("Tags", json!(Value::Object(tags).to_string())),
        ("x_ApiKeyId", id(r.api_key_id)),
        ("x_ApiKeyName", text(&r.key_name)),
        ("x_ProjectId", id(r.project_id)),
        ("x_ProjectName", text(&r.project_name)),
        ("x_ModelGroup", json!(r.model_group)),
        ("x_CallType", json!(r.call_type)),
        ("x_Requests", json!(r.requests.to_string())),
        ("x_InputTokens", json!(r.prompt_tokens.to_string())),
        ("x_OutputTokens", json!(r.completion_tokens.to_string())),
        ("x_CacheReadTokens", json!(r.cache_read_tokens.to_string())),
        ("x_CacheWriteTokens", json!(r.cache_write_tokens.to_string())),
        ("x_ReasoningTokens", json!(r.reasoning_tokens.to_string())),
    ];
    Value::Object(cells.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// Each deployment's upstream model.
pub(crate) async fn models_of(state: &AppState) -> HashMap<String, String> {
    state.engine.deployments().await.into_iter().map(|d| (d.id, d.model)).collect()
}

/// The CSV for `rows`, heading first.
pub(crate) fn csv(rows: &[FocusRow], models: &HashMap<String, String>) -> String {
    let columns: Vec<String> = COLUMNS.iter().map(|c| c.to_string()).collect();
    let values: Vec<Value> = rows.iter().map(|r| row(r, models)).collect();
    let mut out = String::new();
    csv_rows(&columns, &values, &mut out, true);
    out
}

/// Writes yesterday's costs to a bucket once a day, from `hour_utc`.
pub(crate) struct DailyFocus {
    writer: Arc<dyn ObjectWriter>,
    hour_utc: u32,
}

const JOB: &str = "focus";
/// How long a claimed day waits before another instance may try it, if the first never finished.
const RETRY_AFTER_SECS: f64 = 900.0;

impl DailyFocus {
    pub(crate) fn new(cfg: &FocusConfig) -> Result<Self, String> {
        let writer = match (&cfg.s3, &cfg.azure) {
            (Some(s3), _) => lv_cache::s3_writer(&s3_target(s3, "focus.s3", true)?).map_err(|e| e.0)?,
            (None, Some(azure)) => lv_cache::azure_writer(&azure_target(azure, "focus.azure")?).map_err(|e| e.0)?,
            (None, None) => return Err("focus needs one of `s3` and `azure`".into()),
        };
        Ok(Self { writer, hour_utc: cfg.hour_utc })
    }

    /// Where a day's file goes, under the bucket's prefix.
    pub(crate) fn object_name(day: NaiveDate) -> String {
        format!("focus/{}/{:02}/llmvega-focus-{day}.csv", day.year(), day.month())
    }
}

/// Writes one day's file. Answers how many rows it held.
pub(crate) async fn write_day(state: &AppState, daily: &DailyFocus, day: NaiveDate) -> Result<usize, String> {
    let store = state.store.as_ref().ok_or("no database")?;
    let all = Visibility { all: true, ..Default::default() };
    let (rows, more) = store.focus_rows(&all, day, day, MOST_ROWS).await.map_err(|e| e.to_string())?;
    if more {
        return Err(format!("{day} has more than {MOST_ROWS} rows"));
    }
    let body = csv(&rows, &models_of(state).await);
    daily.writer.write(&DailyFocus::object_name(day), body.into_bytes()).await.map_err(|e| e.0)?;
    Ok(rows.len())
}

/// Writes yesterday's file if it is time and no instance has.
pub(crate) async fn run_due(state: &AppState) {
    let (Some(daily), Some(store)) = (&state.focus, &state.store) else { return };
    let now = Utc::now();
    if now.hour() < daily.hour_utc {
        return;
    }
    let day = now.date_naive() - chrono::Duration::days(1);
    match store.claim_daily(JOB, day, RETRY_AFTER_SECS).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            tracing::warn!(error = %e, "cannot claim the daily FOCUS file");
            return;
        }
    }
    let outcome = write_day(state, daily, day).await;
    match &outcome {
        Ok(rows) => tracing::info!(%day, rows, "wrote the daily FOCUS file"),
        Err(e) => tracing::warn!(%day, error = %e, "cannot write the daily FOCUS file; will try again"),
    }
    if let Err(e) = store.finish_daily(JOB, day, outcome.is_ok()).await {
        tracing::warn!(error = %e, "cannot record the daily FOCUS file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    fn sample() -> FocusRow {
        FocusRow {
            day: NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            api_key_id: Some(Uuid::nil()),
            key_name: Some("ci".into()),
            team_id: Some(Uuid::from_u128(7)),
            team_name: Some("Search".into()),
            project_id: None,
            project_name: None,
            organization_id: None,
            organization_name: None,
            model_group: "gpt".into(),
            deployment_id: "gpt-1".into(),
            provider: "azure".into(),
            call_type: "chat".into(),
            prompt_tokens: 100,
            completion_tokens: 20,
            cache_read_tokens: 5,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            spend: Decimal::new(12_500, 6),
            requests: 3,
        }
    }

    #[test]
    fn a_row_has_every_mandatory_column_filled() {
        let models = HashMap::from([("gpt-1".to_string(), "gpt-4o-mini".to_string())]);
        let row = row(&sample(), &models);
        // FOCUS 1.4 mandatory columns; ChargeClass is mandatory but null except for corrections.
        for column in [
            "BilledCost",
            "BillingAccountId",
            "BillingAccountName",
            "BillingCurrency",
            "BillingPeriodEnd",
            "BillingPeriodStart",
            "ChargeCategory",
            "ChargeDescription",
            "ChargePeriodEnd",
            "ChargePeriodStart",
            "ContractedCost",
            "EffectiveCost",
            "HostProviderName",
            "InvoiceIssuerName",
            "ListCost",
            "PricingQuantity",
            "PricingUnit",
            "ServiceCategory",
            "ServiceName",
            "ServiceProviderName",
        ] {
            assert!(row[column].as_str().is_some_and(|v| !v.is_empty()), "{column}: {row}");
        }
        assert!(row["ChargeClass"].is_null());
        assert_eq!(row["BilledCost"], "0.0125");
        assert_eq!(
            (row["ChargePeriodStart"].as_str(), row["ChargePeriodEnd"].as_str()),
            (Some("2026-12-31T00:00:00Z"), Some("2027-01-01T00:00:00Z"))
        );
        assert_eq!(
            (row["BillingPeriodStart"].as_str(), row["BillingPeriodEnd"].as_str()),
            (Some("2026-12-01T00:00:00Z"), Some("2027-01-01T00:00:00Z"))
        );
        assert_eq!(row["HostProviderName"], "Microsoft");
        assert_eq!(row["SkuId"], "gpt-4o-mini");
        assert_eq!((row["PricingQuantity"].as_str(), row["PricingUnit"].as_str()), (Some("120"), Some("Tokens")));
        assert_eq!((row["SubAccountName"].as_str(), row["SubAccountType"].as_str()), (Some("Search"), Some("Team")));
        assert_eq!(row["BillingAccountId"], "unassigned");
        let tags: Value = serde_json::from_str(row["Tags"].as_str().unwrap()).unwrap();
        assert_eq!(tags["llmvega/key"], "ci");
    }

    #[test]
    fn a_call_without_tokens_is_counted_by_the_request() {
        let mut r = sample();
        r.prompt_tokens = 0;
        r.completion_tokens = 0;
        r.team_id = None;
        let row = row(&r, &HashMap::new());
        assert_eq!((row["PricingQuantity"].as_str(), row["PricingUnit"].as_str()), (Some("3"), Some("Requests")));
        assert!(row["SubAccountId"].is_null() && row["SubAccountType"].is_null());
        assert_eq!(row["SkuId"], "gpt", "the group when the deployment is no longer configured");
    }

    #[test]
    fn the_file_starts_with_the_columns_and_names_each_day() {
        let text = csv(&[sample()], &HashMap::new());
        assert!(text.starts_with("BilledCost,BillingAccountId,"));
        assert_eq!(text.lines().count(), 2);
        assert_eq!(
            DailyFocus::object_name(NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()),
            "focus/2026/03/llmvega-focus-2026-03-09.csv"
        );
    }
}
