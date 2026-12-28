//! Budgets: definitions, who they apply to, and their spend. Spend on these rows is the record; the
//! gateway's fast counters are only ever seeded from it.

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::{Actor, Page, Paged, Result, Store, StoreError, UsageEvent, paged, snapshot};

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct Budget {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub name: String,
    #[schemars(with = "Option<String>")]
    pub max_budget: Option<Decimal>,
    #[schemars(with = "Option<String>")]
    pub soft_budget: Option<Decimal>,
    pub duration: Option<String>,
    pub timezone: String,
    #[schemars(with = "Option<String>")]
    pub temp_increase: Option<Decimal>,
    pub temp_increase_expires_at: Option<DateTime<Utc>>,
    pub per_session: bool,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow, JsonSchema)]
pub struct BudgetAssignment {
    pub id: Uuid,
    pub budget_id: Uuid,
    pub entity_type: String,
    pub entity_id: String,
    pub model: String,
    pub fallback_model: Option<String>,
    pub organization_id: Option<Uuid>,
    pub team_id: Option<Uuid>,
    #[schemars(with = "String")]
    pub spend: Decimal,
    pub window_start: DateTime<Utc>,
    pub reset_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// An assignment with its budget's terms, as a request is checked against it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ActiveBudget {
    pub assignment_id: Uuid,
    pub entity_type: String,
    pub entity_id: String,
    pub model: String,
    pub fallback_model: Option<String>,
    pub spend: Decimal,
    pub window_start: DateTime<Utc>,
    pub reset_at: Option<DateTime<Utc>>,
    pub name: String,
    pub max_budget: Option<Decimal>,
    pub soft_budget: Option<Decimal>,
    pub temp_increase: Option<Decimal>,
    pub temp_increase_expires_at: Option<DateTime<Utc>>,
    pub per_session: bool,
}

impl ActiveBudget {
    /// The limit right now, with any temporary increase still in force.
    pub fn limit(&self, now: DateTime<Utc>) -> Option<Decimal> {
        let extra = match (self.temp_increase, self.temp_increase_expires_at) {
            (Some(extra), Some(until)) if until > now => extra,
            (Some(extra), None) => extra,
            _ => Decimal::ZERO,
        };
        self.max_budget.map(|max| max + extra)
    }
}

#[derive(Debug, Clone, Default)]
pub struct NewBudget {
    pub organization_id: Option<Uuid>,
    pub name: String,
    pub max_budget: Option<Decimal>,
    pub soft_budget: Option<Decimal>,
    pub duration: Option<String>,
    pub timezone: String,
    pub temp_increase: Option<Decimal>,
    pub temp_increase_expires_at: Option<DateTime<Utc>>,
    pub per_session: bool,
}

/// `Some(None)` clears a field; `None` leaves it.
#[derive(Debug, Clone, Default)]
pub struct BudgetPatch {
    pub name: Option<String>,
    pub max_budget: Option<Option<Decimal>>,
    pub soft_budget: Option<Option<Decimal>>,
    pub temp_increase: Option<Option<Decimal>>,
    pub temp_increase_expires_at: Option<Option<DateTime<Utc>>>,
}

/// A duration a budget can reset on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetPeriod {
    Hours(u32),
    Days(u32),
    Months(u32),
}

/// Reads `12h`, `1d`, `7d`, `2w`, `1mo` or `1y`.
pub fn parse_budget_period(text: &str) -> Option<BudgetPeriod> {
    let text = text.trim();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    let n: u32 = number.parse().ok().filter(|n| *n > 0 && *n <= 10_000)?;
    match unit {
        "h" => Some(BudgetPeriod::Hours(n)),
        "d" => Some(BudgetPeriod::Days(n)),
        "w" => Some(BudgetPeriod::Days(n.checked_mul(7)?)),
        "mo" => Some(BudgetPeriod::Months(n)),
        "y" => Some(BudgetPeriod::Months(n.checked_mul(12)?)),
        _ => None,
    }
}

/// A wall-clock date and hour as an instant. In a daylight-saving gap the hour does not exist, so the
/// next one that does is used; in an overlap, the earlier of the two.
fn local_instant(tz: Tz, date: NaiveDate, hour: u32) -> DateTime<Utc> {
    for h in hour..24 {
        if let Some(at) = date.and_hms_opt(h, 0, 0).and_then(|naive| tz.from_local_datetime(&naive).earliest()) {
            return at.with_timezone(&Utc);
        }
    }
    date.and_hms_opt(23, 59, 59).map_or_else(Utc::now, |naive| Utc.from_utc_datetime(&naive))
}

/// When a window that is open at `now` ends. Windows follow the budget's own clock: a daily budget
/// resets at its local midnight, however long that day is, and a monthly one on the first.
pub fn next_reset(now: DateTime<Utc>, period: BudgetPeriod, tz: Tz) -> DateTime<Utc> {
    let local = now.with_timezone(&tz);
    match period {
        BudgetPeriod::Hours(n) => {
            let floor = local_instant(tz, local.date_naive(), local.hour());
            let mut at = floor + Duration::hours(i64::from(n));
            if at <= now {
                at += Duration::hours(i64::from(n));
            }
            at
        }
        BudgetPeriod::Days(n) => {
            let date = local.date_naive() + Duration::days(i64::from(n));
            local_instant(tz, date, 0)
        }
        BudgetPeriod::Months(n) => {
            let months = local.year() * 12 + local.month0() as i32 + n as i32;
            let date = NaiveDate::from_ymd_opt(months.div_euclid(12), months.rem_euclid(12) as u32 + 1, 1);
            local_instant(tz, date.unwrap_or_else(|| local.date_naive()), 0)
        }
    }
}

/// Which budget entities a finished request counts towards.
pub fn entities_of(
    key: Option<Uuid>,
    user: Option<Uuid>,
    team: Option<Uuid>,
    project: Option<Uuid>,
    organization: Option<Uuid>,
    end_user: Option<&str>,
    tags: &[String],
) -> Vec<(&'static str, String)> {
    let mut out = vec![];
    out.extend(key.map(|id| ("key", id.to_string())));
    out.extend(user.map(|id| ("user", id.to_string())));
    out.extend(team.map(|id| ("team", id.to_string())));
    out.extend(project.map(|id| ("project", id.to_string())));
    out.extend(organization.map(|id| ("organization", id.to_string())));
    if let (Some(team), Some(user)) = (team, user) {
        out.push(("team_member", format!("{team}:{user}")));
    }
    if let (Some(org), Some(user)) = (organization, user) {
        out.push(("organization_member", format!("{org}:{user}")));
    }
    if let Some(end_user) = end_user {
        out.push(("customer", customer_entity(organization, end_user)));
    }
    let mut tags: Vec<&String> = tags.iter().collect();
    tags.sort();
    tags.dedup();
    out.extend(tags.into_iter().map(|tag| ("tag", tag.clone())));
    out
}

/// End users are named by each organization, so the same name elsewhere is someone else.
pub fn customer_entity(organization: Option<Uuid>, end_user: &str) -> String {
    format!("{}:{end_user}", organization.unwrap_or(Uuid::nil()))
}

/// Whether an assignment for `pattern` applies to `model`.
pub fn budget_applies(pattern: &str, model: &str) -> bool {
    pattern.is_empty()
        || match pattern.strip_suffix('*') {
            Some(prefix) => model.starts_with(prefix),
            None => pattern == model,
        }
}

/// Assignment, duration, timezone, spend, organization and team, for a window ending.
type DueReset = (Uuid, Option<String>, String, Decimal, Option<Uuid>, Option<Uuid>);

const ACTIVE_SELECT: &str = "SELECT a.id AS assignment_id, a.entity_type, a.entity_id, a.model, a.fallback_model, a.spend, a.window_start, \
     a.reset_at, b.name, b.max_budget, b.soft_budget, b.temp_increase, b.temp_increase_expires_at, b.per_session \
     FROM budget_assignments a JOIN budgets b ON b.id = a.budget_id";

impl Store {
    pub async fn create_budget(&self, actor: &Actor, b: NewBudget) -> Result<Budget> {
        let mut tx = self.begin().await?;
        let out: Budget = sqlx::query_as(
            "INSERT INTO budgets (id, organization_id, name, max_budget, soft_budget, duration, timezone, temp_increase, \
             temp_increase_expires_at, per_session, created_by) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(b.organization_id)
        .bind(&b.name)
        .bind(b.max_budget)
        .bind(b.soft_budget)
        .bind(&b.duration)
        .bind(&b.timezone)
        .bind(b.temp_increase)
        .bind(b.temp_increase_expires_at)
        .bind(b.per_session)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.create",
            ("budget", out.id.to_string()),
            (out.organization_id, None),
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_budget(&self, id: Uuid) -> Result<Budget> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM budgets WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_budgets(&self, page: Page) -> Result<Paged<Budget>> {
        let mut tx = self.begin().await?;
        let rows: Vec<Budget> =
            sqlx::query_as("SELECT * FROM budgets WHERE ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT $2")
                .bind(page.after)
                .bind(page.limit + 1)
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(paged(rows, page, |b| b.id))
    }

    pub async fn update_budget(&self, actor: &Actor, id: Uuid, p: BudgetPatch) -> Result<Budget> {
        let mut tx = self.begin().await?;
        let before: Budget =
            sqlx::query_as("SELECT * FROM budgets WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let after: Budget = sqlx::query_as(
            "UPDATE budgets SET name = $2, max_budget = $3, soft_budget = $4, temp_increase = $5, temp_increase_expires_at = $6, \
             updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(p.name.unwrap_or_else(|| before.name.clone()))
        .bind(p.max_budget.unwrap_or(before.max_budget))
        .bind(p.soft_budget.unwrap_or(before.soft_budget))
        .bind(p.temp_increase.unwrap_or(before.temp_increase))
        .bind(p.temp_increase_expires_at.unwrap_or(before.temp_increase_expires_at))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.update",
            ("budget", id.to_string()),
            (after.organization_id, None),
            Some(snapshot(&before)),
            Some(snapshot(&after)),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    /// Refused while anything still uses it, because that would silently lift a limit.
    pub async fn delete_budget(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: Budget =
            sqlx::query_as("SELECT * FROM budgets WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        actor.check_version(before.updated_at)?;
        let used: i64 = sqlx::query_scalar("SELECT count(*) FROM budget_assignments WHERE budget_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if used > 0 {
            return Err(StoreError::Conflict(format!(
                "this budget still applies to {used} thing(s); remove those first"
            )));
        }
        sqlx::query("DELETE FROM budgets WHERE id = $1").bind(id).execute(&mut *tx).await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.delete",
            ("budget", id.to_string()),
            (before.organization_id, None),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn assign_budget(
        &self,
        actor: &Actor,
        budget: &Budget,
        entity_type: &str,
        entity_id: &str,
        model: &str,
        fallback_model: Option<&str>,
        scope: (Option<Uuid>, Option<Uuid>),
        reset_at: Option<DateTime<Utc>>,
    ) -> Result<BudgetAssignment> {
        let mut tx = self.begin().await?;
        let out: BudgetAssignment = sqlx::query_as(
            "INSERT INTO budget_assignments (id, budget_id, entity_type, entity_id, model, fallback_model, organization_id, team_id, \
             reset_at, created_by) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING *",
        )
        .bind(Uuid::now_v7())
        .bind(budget.id)
        .bind(entity_type)
        .bind(entity_id)
        .bind(model)
        .bind(fallback_model)
        .bind(scope.0)
        .bind(scope.1)
        .bind(reset_at)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .fetch_one(&mut *tx)
        .await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.assign",
            ("budget_assignment", out.id.to_string()),
            scope,
            None,
            Some(snapshot(&out)),
        )
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn get_budget_assignment(&self, id: Uuid) -> Result<BudgetAssignment> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM budget_assignments WHERE id = $1").bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_budget_assignments(&self, budget: Uuid) -> Result<Vec<BudgetAssignment>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as("SELECT * FROM budget_assignments WHERE budget_id = $1 ORDER BY id LIMIT 1000")
            .bind(budget)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Every budget applied to one entity, as `entity_type` and the stored `entity_id` name it.
    pub async fn budget_assignments_of(&self, entity_type: &str, entity_id: &str) -> Result<Vec<BudgetAssignment>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(
            "SELECT * FROM budget_assignments WHERE entity_type = $1 AND entity_id = $2 ORDER BY id LIMIT 1000",
        )
        .bind(entity_type)
        .bind(entity_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn unassign_budget(&self, actor: &Actor, id: Uuid) -> Result<()> {
        let mut tx = self.begin().await?;
        let before: BudgetAssignment = sqlx::query_as("DELETE FROM budget_assignments WHERE id = $1 RETURNING *")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.unassign",
            ("budget_assignment", id.to_string()),
            (before.organization_id, before.team_id),
            Some(snapshot(&before)),
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Starts a new window at once: zero spend and, because counters are keyed by window, zero there too.
    pub async fn reset_budget_assignment(
        &self,
        actor: &Actor,
        id: Uuid,
        next: Option<DateTime<Utc>>,
    ) -> Result<BudgetAssignment> {
        let mut tx = self.begin().await?;
        let before: BudgetAssignment = sqlx::query_as("SELECT * FROM budget_assignments WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let after = Self::start_window(&mut tx, id, next).await?;
        Self::audit(
            &mut tx,
            actor,
            "budgets.reset",
            ("budget_assignment", id.to_string()),
            (after.organization_id, after.team_id),
            Some(json!({"spend": before.spend, "window_start": before.window_start})),
            Some(json!({"spend": after.spend, "window_start": after.window_start, "reset_at": after.reset_at})),
        )
        .await?;
        tx.commit().await?;
        Ok(after)
    }

    async fn start_window(
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        next: Option<DateTime<Utc>>,
    ) -> Result<BudgetAssignment> {
        Ok(sqlx::query_as(
            "UPDATE budget_assignments SET spend = 0, window_start = now(), reset_at = $2 WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(next)
        .fetch_one(&mut **tx)
        .await?)
    }

    /// Starts new windows for everything due, as `now` says. Several instances can run this at once:
    /// each takes rows the others are not holding.
    pub async fn reset_due_budgets(&self, actor: &Actor, now: DateTime<Utc>) -> Result<usize> {
        let mut tx = self.begin().await?;
        let due: Vec<DueReset> = sqlx::query_as(
            "SELECT a.id, b.duration, b.timezone, a.spend, a.organization_id, a.team_id FROM budget_assignments a \
             JOIN budgets b ON b.id = a.budget_id WHERE a.reset_at <= $1 ORDER BY a.reset_at LIMIT 500 FOR UPDATE OF a SKIP LOCKED",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for (id, duration, timezone, spend, org, team) in &due {
            let tz: Tz = timezone.parse().unwrap_or(Tz::UTC);
            let next = duration.as_deref().and_then(parse_budget_period).map(|period| next_reset(now, period, tz));
            Self::start_window(&mut tx, *id, next).await?;
            Self::audit(
                &mut tx,
                actor,
                "budgets.reset",
                ("budget_assignment", id.to_string()),
                (*org, *team),
                Some(json!({"spend": spend})),
                Some(json!({"spend": 0, "reset_at": next})),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(due.len())
    }

    /// The budgets on these entities, for checking requests.
    pub async fn active_budgets(&self, entities: &[(String, String)]) -> Result<Vec<ActiveBudget>> {
        if entities.is_empty() {
            return Ok(vec![]);
        }
        let types: Vec<&str> = entities.iter().map(|(t, _)| t.as_str()).collect();
        let ids: Vec<&str> = entities.iter().map(|(_, i)| i.as_str()).collect();
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!(
            "{ACTIVE_SELECT} JOIN unnest($1::text[], $2::text[]) AS e(t, i) ON e.t = a.entity_type AND e.i = a.entity_id"
        ))
        .bind(types)
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Budgets that decide where requests may go: those on providers and deployments.
    pub async fn routing_budgets(&self) -> Result<Vec<ActiveBudget>> {
        let mut tx = self.begin().await?;
        let out = sqlx::query_as(&format!("{ACTIVE_SELECT} WHERE a.entity_type IN ('provider', 'deployment')"))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Access groups something is limited on: their ids, organizations and models.
    pub async fn limited_access_groups(&self) -> Result<Vec<(String, Option<Uuid>, Vec<String>)>> {
        let mut tx = self.begin().await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT entity_id FROM budget_assignments WHERE entity_type = 'access_group' \
             UNION SELECT entity_id FROM rate_limits WHERE entity_type = 'access_group'",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(models) = self.settings.model_groups.get(&id) {
                out.push((id, None, models.clone()));
            } else if let Ok(group) = id.parse::<Uuid>() {
                let row: Option<(Option<Uuid>, Vec<String>)> =
                    sqlx::query_as("SELECT organization_id, models FROM access_groups WHERE id = $1")
                        .bind(group)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some((organization, models)) = row {
                    out.push((id, organization, models));
                }
            }
        }
        tx.commit().await?;
        Ok(out)
    }

    /// Adds what newly recorded requests cost to the budgets they count towards, in their transaction.
    pub(crate) async fn add_budget_spend(tx: &mut Transaction<'_, Postgres>, events: &[&UsageEvent]) -> Result<()> {
        let mut rows: Vec<Value> = vec![];
        for event in events {
            let Some(cost) = event.cost.filter(|c| !c.is_zero()) else {
                continue;
            };
            let entities = entities_of(
                event.api_key_id,
                event.user_id,
                event.team_id,
                event.project_id,
                event.organization_id,
                event.end_user.as_deref(),
                &event.tags,
            );
            let provider = event.provider.as_ref().map(|p| ("provider", p.clone()));
            let deployment = event.deployment_id.as_ref().map(|d| ("deployment", d.clone()));
            let groups = event.access_groups.iter().map(|g| ("access_group", g.clone()));
            for (entity_type, entity_id) in entities.into_iter().chain(provider).chain(deployment).chain(groups) {
                rows.push(json!({
                    "t": entity_type,
                    "i": entity_id,
                    "c": cost.to_string(),
                    "m": event.requested_model,
                    "g": event.model_group,
                }));
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        // In a fixed order, as a usage batch's other updates are, so writers cannot deadlock.
        sqlx::query(
            "WITH hits AS ( \
               SELECT a.id, sum(e.c) AS added FROM jsonb_to_recordset($1) AS e(t text, i text, c numeric, m text, g text) \
               JOIN budget_assignments a ON a.entity_type = e.t AND a.entity_id = e.i \
               WHERE a.model = '' OR a.model = e.m OR a.model = e.g \
                  OR (a.model LIKE '%*' AND (e.m LIKE replace(a.model, '*', '%') OR e.g LIKE replace(a.model, '*', '%'))) \
               GROUP BY a.id ORDER BY a.id \
             ) UPDATE budget_assignments a SET spend = a.spend + h.added FROM hits h WHERE a.id = h.id",
        )
        .bind(Value::Array(rows))
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn periods_are_read_strictly() {
        assert_eq!(parse_budget_period("12h"), Some(BudgetPeriod::Hours(12)));
        assert_eq!(parse_budget_period("7d"), Some(BudgetPeriod::Days(7)));
        assert_eq!(parse_budget_period("2w"), Some(BudgetPeriod::Days(14)));
        assert_eq!(parse_budget_period("1mo"), Some(BudgetPeriod::Months(1)));
        assert_eq!(parse_budget_period("1y"), Some(BudgetPeriod::Months(12)));
        for bad in ["", "d", "0d", "-1d", "1.5h", "1m", "1 d", "99999999999d"] {
            assert_eq!(parse_budget_period(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn windows_follow_the_budgets_own_clock() {
        // Monthly: the first of next month, in its timezone.
        let ny: Tz = "America/New_York".parse().unwrap();
        assert_eq!(
            next_reset(at("2026-11-15T12:00:00Z"), BudgetPeriod::Months(1), Tz::UTC),
            at("2026-12-01T00:00:00Z")
        );
        assert_eq!(next_reset(at("2026-11-15T12:00:00Z"), BudgetPeriod::Months(1), ny), at("2026-12-01T05:00:00Z"));
        assert_eq!(
            next_reset(at("2026-12-31T23:00:00Z"), BudgetPeriod::Months(1), Tz::UTC),
            at("2027-01-01T00:00:00Z"),
            "over the year"
        );
        assert_eq!(
            next_reset(at("2026-02-10T00:00:00Z"), BudgetPeriod::Months(12), Tz::UTC),
            at("2027-02-01T00:00:00Z")
        );
        // Still the old month locally, though already the next one in UTC.
        assert_eq!(next_reset(at("2026-12-01T03:00:00Z"), BudgetPeriod::Months(1), ny), at("2026-12-01T05:00:00Z"));
    }

    #[test]
    fn days_stay_at_local_midnight_across_daylight_saving() {
        let ny: Tz = "America/New_York".parse().unwrap();
        // The day clocks go back is 25 hours long: midnight is still midnight.
        assert_eq!(next_reset(at("2026-10-31T12:00:00Z"), BudgetPeriod::Days(1), ny), at("2026-11-01T04:00:00Z"));
        assert_eq!(next_reset(at("2026-11-01T12:00:00Z"), BudgetPeriod::Days(1), ny), at("2026-11-02T05:00:00Z"));
        // The day clocks go forward is 23 hours long.
        assert_eq!(next_reset(at("2026-03-07T12:00:00Z"), BudgetPeriod::Days(1), ny), at("2026-03-08T05:00:00Z"));
        assert_eq!(next_reset(at("2026-03-08T12:00:00Z"), BudgetPeriod::Days(1), ny), at("2026-03-09T04:00:00Z"));
        // Somewhere midnight itself is skipped: the first moment that exists that day.
        let havana: Tz = "America/Havana".parse().unwrap();
        assert_eq!(next_reset(at("2026-03-07T12:00:00Z"), BudgetPeriod::Days(1), havana), at("2026-03-08T05:00:00Z"));
    }

    #[test]
    fn hours_count_real_time_and_always_move_forward() {
        let ny: Tz = "America/New_York".parse().unwrap();
        assert_eq!(next_reset(at("2026-06-01T10:20:00Z"), BudgetPeriod::Hours(1), Tz::UTC), at("2026-06-01T11:00:00Z"));
        // Inside the repeated hour when clocks go back, the next reset is still ahead of now.
        let repeated = at("2026-11-01T06:30:00Z");
        assert!(next_reset(repeated, BudgetPeriod::Hours(1), ny) > repeated);
    }

    #[test]
    fn temporary_increases_expire() {
        let row = |extra: Option<&str>, until: Option<&str>| ActiveBudget {
            assignment_id: Uuid::nil(),
            entity_type: "key".into(),
            entity_id: "k".into(),
            model: String::new(),
            fallback_model: None,
            spend: Decimal::ZERO,
            window_start: Utc::now(),
            reset_at: None,
            name: "b".into(),
            max_budget: Some(Decimal::TEN),
            soft_budget: None,
            temp_increase: extra.map(|e| e.parse().unwrap()),
            temp_increase_expires_at: until.map(at),
            per_session: false,
        };
        let now = at("2026-06-01T00:00:00Z");
        assert_eq!(row(None, None).limit(now), Some(Decimal::TEN));
        assert_eq!(row(Some("5"), Some("2026-06-02T00:00:00Z")).limit(now), Some(Decimal::from(15)));
        assert_eq!(row(Some("5"), Some("2026-05-31T00:00:00Z")).limit(now), Some(Decimal::TEN));
    }

    #[test]
    fn model_patterns() {
        assert!(budget_applies("", "anything"));
        assert!(budget_applies("gpt", "gpt") && !budget_applies("gpt", "gpt-4"));
        assert!(budget_applies("openai/*", "openai/gpt-4") && !budget_applies("openai/*", "claude"));
    }

    #[test]
    fn customers_belong_to_their_organization() {
        let org = Uuid::now_v7();
        assert_ne!(customer_entity(Some(org), "c"), customer_entity(None, "c"));
    }
}
