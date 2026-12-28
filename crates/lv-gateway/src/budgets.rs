//! Checking budgets on the way in, and counting spend on the way out (ARCHITECTURE.md §9.2).
//!
//! PostgreSQL holds the record, updated exactly once through the usage pipeline, which lags by a
//! moment. Checks therefore read fast counters, kept in Redis across instances or in this process
//! without it. A counter is keyed by its assignment and window, so a reset needs no clean-up, and a
//! missing one starts from the record. Overshoot is limited to what requests already running go on to
//! spend, because a request's cost is known only when it ends.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use lv_config::{AlertKind, BudgetsConfig, Price};
use lv_core::ExecMeta;
use lv_router::ModelAccess;
use lv_store::{ActiveBudget, Store, budget_applies, entities_of};
use lv_types::{ErrorKind, LvError};
use redis::{Script, aio::ConnectionManager};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use uuid::Uuid;

use crate::{AppState, AuthContext};

/// Counters hold whole ten-billionths of a dollar: exact, and small enough for Redis integers.
const UNITS: i64 = 10_000_000_000;
const REDIS_TIMEOUT: Duration = Duration::from_millis(250);
/// Past a window's end a counter is unused, so it can go, leaving some margin for clocks.
const COUNTER_MARGIN_SECS: i64 = 86_400;
const SESSION_COUNTER_SECS: i64 = 7 * 86_400;
const CACHE_CAPACITY: usize = 100_000;

/// Sets a counter from the record if it has none, then adds. Atomic, so concurrent first uses of a
/// counter cannot lose either the seed or an increment.
const ADD_SCRIPT: &str = r"
redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[3])
return redis.call('INCRBY', KEYS[1], ARGV[2])
";

fn to_units(amount: Decimal) -> i64 {
    (amount * Decimal::from(UNITS)).ceil().to_i64().unwrap_or(i64::MAX)
}

pub(crate) fn to_amount(units: i64) -> Decimal {
    Decimal::from(units) / Decimal::from(UNITS)
}

/// What a request was checked against, kept with it so its spend lands on the same counters.
#[derive(Debug, Clone)]
pub struct AppliedBudget {
    pub budget: Arc<ActiveBudget>,
    counter: String,
    seed: i64,
    ttl_secs: i64,
}

type CachedBudgets = (Arc<Vec<Arc<ActiveBudget>>>, Instant);

/// An access group that has something limited on it.
type LimitedGroup = (String, Option<Uuid>, Vec<String>);

/// Remembered for a while, and kept if the database cannot give anything newer.
struct Kept<T> {
    value: Arc<Vec<T>>,
    at: Option<Instant>,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self { value: Arc::default(), at: None }
    }
}

pub struct BudgetEngine {
    redis: Option<ConnectionManager>,
    routing: Mutex<Kept<Arc<ActiveBudget>>>,
    groups: Mutex<Kept<LimitedGroup>>,
    breaker: lv_router::RedisBreaker,
    namespace: String,
    memory: Mutex<HashMap<String, i64>>,
    /// Budgets per entity. Most entities have none, so remembering that keeps requests off the
    /// database. Cleared with the auth cache on every management change, and bounded by a time limit.
    cache: Mutex<HashMap<(String, String), CachedBudgets>>,
    cache_ttl: Duration,
    status: Option<u16>,
    throttle_from: Option<Decimal>,
    throttle_max: Duration,
    add: Script,
}

impl BudgetEngine {
    pub(crate) fn new(
        cfg: &BudgetsConfig,
        redis: Option<ConnectionManager>,
        namespace: &str,
        cache_ttl: Duration,
    ) -> Self {
        let fraction = |p: &Option<Price>| p.as_ref().and_then(|v| lv_pricing::parse_price(&v.0));
        Self {
            redis,
            routing: Mutex::default(),
            groups: Mutex::default(),
            breaker: lv_router::RedisBreaker::default(),
            namespace: namespace.to_string(),
            memory: Mutex::default(),
            cache: Mutex::default(),
            cache_ttl,
            status: cfg.exceeded_status,
            throttle_from: fraction(&cfg.throttle_from),
            throttle_max: Duration::from_millis(cfg.throttle_max_ms),
            add: Script::new(ADD_SCRIPT),
        }
    }

    pub(crate) fn clear(&self) {
        self.cache.lock().unwrap().clear();
        self.routing.lock().unwrap().at = None;
        self.groups.lock().unwrap().at = None;
    }

    fn fresh<T>(&self, kept: &Mutex<Kept<T>>) -> Option<Arc<Vec<T>>> {
        let kept = kept.lock().unwrap();
        kept.at.filter(|at| at.elapsed() < self.cache_ttl).map(|_| kept.value.clone())
    }

    /// Budgets on providers and deployments. Almost always none, and looked at on every request.
    async fn routing_budgets(&self, store: &Store) -> Arc<Vec<Arc<ActiveBudget>>> {
        if let Some(value) = self.fresh(&self.routing) {
            return value;
        }
        let mut kept = match store.routing_budgets().await {
            Ok(rows) => {
                let value: Arc<Vec<Arc<ActiveBudget>>> = Arc::new(rows.into_iter().map(Arc::new).collect());
                let mut kept = self.routing.lock().unwrap();
                *kept = Kept { value: value.clone(), at: Some(Instant::now()) };
                return value;
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot read provider budgets; using what is known");
                self.routing.lock().unwrap()
            }
        };
        // Not trying again for a while, so an outage does not add a failed query to every request.
        kept.at = Some(Instant::now());
        kept.value.clone()
    }

    /// The limited access groups this request falls in: those with its model, in its organization.
    async fn groups_of(&self, store: &Store, model: &str, organization: Option<Uuid>) -> Vec<String> {
        let groups = match self.fresh(&self.groups) {
            Some(value) => value,
            None => match store.limited_access_groups().await {
                Ok(rows) => {
                    let value = Arc::new(rows);
                    *self.groups.lock().unwrap() = Kept { value: value.clone(), at: Some(Instant::now()) };
                    value
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot read limited access groups; using what is known");
                    let mut kept = self.groups.lock().unwrap();
                    kept.at = Some(Instant::now());
                    kept.value.clone()
                }
            },
        };
        groups
            .iter()
            .filter(|(_, owner, models)| {
                (owner.is_none() || *owner == organization) && models.iter().any(|m| budget_applies(m, model))
            })
            .map(|(id, _, _)| id.clone())
            .collect()
    }

    /// Deployments that have used up a budget of their own or their provider's.
    async fn spent_deployments(&self, state: &AppState, store: &Store) -> HashSet<String> {
        let budgets = self.routing_budgets(store).await;
        if budgets.is_empty() {
            return HashSet::new();
        }
        let applied: Vec<AppliedBudget> = budgets.iter().filter_map(|b| self.applied(b.clone(), None)).collect();
        let values = self.read(&applied).await;
        let now = Utc::now();
        let spent: Vec<&AppliedBudget> = applied
            .iter()
            .zip(&values)
            .filter(|(b, value)| b.budget.limit(now).is_some_and(|limit| **value >= to_units(limit)))
            .map(|(b, _)| b)
            .collect();
        if spent.is_empty() {
            return HashSet::new();
        }
        state.engine.deployments_where(|id, group, provider| {
            spent.iter().any(|b| {
                let names = match b.budget.entity_type.as_str() {
                    "provider" => b.budget.entity_id == provider,
                    _ => b.budget.entity_id == id,
                };
                names && budget_applies(&b.budget.model, group)
            })
        })
    }

    /// The budgets on these entities, from the cache where possible.
    async fn budgets_of(
        &self,
        store: &Store,
        entities: &[(String, String)],
    ) -> Result<Vec<Arc<ActiveBudget>>, LvError> {
        let mut found = vec![];
        let mut missing = vec![];
        {
            let cache = self.cache.lock().unwrap();
            for entity in entities {
                match cache.get(entity).filter(|(_, at)| at.elapsed() < self.cache_ttl) {
                    Some((budgets, _)) => found.extend(budgets.iter().cloned()),
                    None => missing.push(entity.clone()),
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let rows = store.active_budgets(&missing).await.map_err(|e| {
            tracing::error!(error = %e, "cannot read budgets");
            LvError::new(ErrorKind::ServiceUnavailable, "budget checks are temporarily unavailable")
        })?;
        let mut grouped: HashMap<(String, String), Vec<Arc<ActiveBudget>>> =
            missing.iter().map(|e| (e.clone(), vec![])).collect();
        for row in rows {
            let row = Arc::new(row);
            found.push(row.clone());
            grouped.entry((row.entity_type.clone(), row.entity_id.clone())).or_default().push(row);
        }
        let mut cache = self.cache.lock().unwrap();
        if cache.len() > CACHE_CAPACITY {
            cache.clear();
        }
        let now = Instant::now();
        for (entity, budgets) in grouped {
            cache.insert(entity, (Arc::new(budgets), now));
        }
        Ok(found)
    }

    fn applied(&self, budget: Arc<ActiveBudget>, session: Option<&str>) -> Option<AppliedBudget> {
        let (counter, seed, ttl_secs) = if budget.per_session {
            // Nothing to hold a session to when a request names none.
            let session = session?;
            (format!("{}:spend:s:{}:{session}", self.namespace, budget.assignment_id), 0, SESSION_COUNTER_SECS)
        } else {
            let left = budget.reset_at.map_or(30 * 86_400, |at| (at - Utc::now()).num_seconds().max(0));
            let window = budget.window_start.timestamp_micros();
            (
                format!("{}:spend:{}:{window}", self.namespace, budget.assignment_id),
                to_units(budget.spend),
                left + COUNTER_MARGIN_SECS,
            )
        };
        Some(AppliedBudget { budget, counter, seed, ttl_secs })
    }

    /// Current values, in one round trip. If Redis fails this falls back on this process's own count
    /// from the record, which lags behind other instances but keeps enforcing.
    async fn read(&self, budgets: &[AppliedBudget]) -> Vec<i64> {
        if let Some(redis) = self.redis.as_ref().filter(|_| !self.breaker.is_open()) {
            let mut connection = redis.clone();
            let keys: Vec<&str> = budgets.iter().map(|b| b.counter.as_str()).collect();
            let read = tokio::time::timeout(
                REDIS_TIMEOUT,
                redis::cmd("MGET").arg(&keys).query_async::<Vec<Option<i64>>>(&mut connection),
            )
            .await;
            match read {
                // Never below the record: what was spent while Redis was away reached it, and not the counter.
                Ok(Ok(values)) => {
                    return values.into_iter().zip(budgets).map(|(v, b)| v.unwrap_or(b.seed).max(b.seed)).collect();
                }
                Ok(Err(e)) => {
                    self.breaker.note(&e);
                    tracing::warn!(error = %e, "cannot read spend counters; using this instance's own");
                }
                Err(_) => {
                    self.breaker.trip();
                    tracing::warn!("timed out reading spend counters; using this instance's own");
                }
            }
        }
        let memory = self.memory.lock().unwrap();
        budgets.iter().map(|b| memory.get(&b.counter).copied().unwrap_or(b.seed).max(b.seed)).collect()
    }

    fn add_in_memory(&self, budget: &AppliedBudget, units: i64) -> i64 {
        let mut memory = self.memory.lock().unwrap();
        if memory.len() > CACHE_CAPACITY {
            memory.clear();
        }
        let value = memory.entry(budget.counter.clone()).or_insert(budget.seed);
        *value = value.saturating_add(units);
        *value
    }

    /// Adds to a counter, answering its new value.
    async fn add(&self, budget: &AppliedBudget, units: i64) -> i64 {
        // Always kept locally too, so that this instance's view survives an outage.
        let local = self.add_in_memory(budget, units);
        let Some(redis) = self.redis.as_ref().filter(|_| !self.breaker.is_open()) else {
            return local;
        };
        let mut connection = redis.clone();
        let mut call = self.add.key(&budget.counter);
        call.arg(budget.seed).arg(units).arg(budget.ttl_secs);
        match tokio::time::timeout(REDIS_TIMEOUT, call.invoke_async::<i64>(&mut connection)).await {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => {
                self.breaker.note(&e);
                tracing::warn!(error = %e, "cannot update a spend counter");
                local
            }
            Err(_) => {
                self.breaker.trip();
                tracing::warn!("timed out updating a spend counter");
                local
            }
        }
    }
}

/// What a check found.
pub(crate) struct Checked {
    pub(crate) access: ModelAccess,
    /// How long to hold the request back, near the limit.
    pub(crate) delay: Duration,
}

pub(crate) fn entities_for(auth: &AuthContext, end_user: Option<&str>, tags: &[String]) -> Vec<(String, String)> {
    entities_of(auth.key_id, auth.user_id, auth.team_id, auth.project_id, auth.organization_id, end_user, tags)
        .into_iter()
        .map(|(t, i)| (t.to_string(), i))
        .collect()
}

fn exceeded(state: &AppState, budget: &ActiveBudget) -> LvError {
    let retry = budget.reset_at.map(|at| (at - Utc::now()).to_std().unwrap_or_default());
    let what = match budget.entity_type.as_str() {
        "key" => "this key",
        "user" => "this user",
        "team" => "this team",
        "team_member" => "this team member",
        "project" => "this project",
        "organization" => "this organization",
        "organization_member" => "this organization member",
        "customer" => "this end user",
        "tag" => "this tag",
        "access_group" => "this access group",
        _ => "this scope",
    };
    let mut message = format!("the budget `{}` for {what} is used up", budget.name);
    if let Some(at) = budget.reset_at {
        message.push_str(&format!("; it resets at {}", at.to_rfc3339()));
    }
    let kind = match state.budgets.as_ref().and_then(|b| b.status) {
        Some(402) => ErrorKind::BudgetExceededPayment,
        _ => ErrorKind::BudgetExceeded,
    };
    LvError::new(kind, message).with_retry_after(retry)
}

/// Checks every budget a request falls under. An exhausted budget with a fallback model sends the
/// request there, if the caller may use it and it has room; anything else refuses the request.
pub(crate) async fn check(
    state: &AppState,
    auth: &AuthContext,
    model: &str,
    access: ModelAccess,
) -> Result<Checked, LvError> {
    let (Some(engine), Some(store)) = (&state.budgets, &state.store) else {
        return Ok(Checked { access, delay: Duration::ZERO });
    };
    let spent = engine.spent_deployments(state, store).await;
    let access = if spent.is_empty() { access } else { access.withholding(spent) };
    let none = || Checked { access: access.clone(), delay: Duration::ZERO };
    let details = auth.note.snapshot();
    let public = access.public_name(model).to_string();
    let groups = engine.groups_of(store, &public, auth.organization_id).await;
    let mut entities = entities_for(auth, details.end_user.as_deref(), &details.tags);
    entities.extend(groups.iter().map(|g| ("access_group".to_string(), g.clone())));
    auth.note.update(|note| note.access_groups = groups);
    let budgets = engine.budgets_of(store, &entities).await?;
    let mut relevant: Vec<AppliedBudget> =
        budgets.iter().filter_map(|b| engine.applied(b.clone(), details.session_id.as_deref())).collect();
    if relevant.is_empty() {
        return Ok(none());
    }
    relevant.sort_by_key(|b| b.budget.assignment_id);
    relevant.dedup_by_key(|b| b.budget.assignment_id);
    let values = engine.read(&relevant).await;
    let now = Utc::now();
    let over = |name: &str, budget: &AppliedBudget, value: i64| {
        budget_applies(&budget.budget.model, name)
            && budget.budget.limit(now).is_some_and(|limit| value >= to_units(limit))
    };
    let mut delay = Duration::ZERO;
    let mut target = public.clone();
    for (budget, value) in relevant.iter().zip(&values) {
        if !over(&target, budget, *value) {
            continue;
        }
        let Some(fallback) = budget.budget.fallback_model.as_deref() else {
            return Err(exceeded(state, &budget.budget));
        };
        // One step only, and to somewhere the caller may go.
        let room = access.allows(fallback)
            && !relevant.iter().zip(&values).any(|(other, value)| over(fallback, other, *value));
        if !room || target != public {
            return Err(exceeded(state, &budget.budget));
        }
        target = fallback.to_string();
    }
    if let Some(from) = engine.throttle_from {
        for (budget, value) in relevant.iter().zip(&values) {
            if !budget_applies(&budget.budget.model, &target) {
                continue;
            }
            let Some(limit) = budget.budget.limit(now).filter(|l| !l.is_zero()) else {
                continue;
            };
            let used = to_amount(*value) / limit;
            if used > from && from < Decimal::ONE {
                let share = ((used - from) / (Decimal::ONE - from)).min(Decimal::ONE).to_f64().unwrap_or(0.0);
                delay = delay.max(engine.throttle_max.mul_f64(share.max(0.0)));
            }
        }
    }
    let key_budget = relevant
        .iter()
        .zip(&values)
        .find(|(b, _)| b.budget.entity_type == "key" && b.budget.model.is_empty() && !b.budget.per_session);
    let key_budget = key_budget.map(|(b, value)| (b.budget.assignment_id, *value, b.budget.limit(now).map(to_units)));
    auth.note.update(|note| {
        note.budgets = relevant;
        note.key_budget = key_budget;
    });
    let access = if target == public { access } else { access.redirected(model, &target) };
    Ok(Checked { access, delay })
}

fn spend_applies(budget: &ActiveBudget, requested: Option<&str>, meta: Option<&ExecMeta>) -> bool {
    budget.model.is_empty()
        || requested.is_some_and(|m| budget_applies(&budget.model, m))
        || meta.is_some_and(|m| budget_applies(&budget.model, &m.model_group))
}

/// Counts what a finished request cost, and raises alerts for limits it crossed.
pub(crate) async fn record(
    state: Arc<AppState>,
    auth: Arc<AuthContext>,
    meta: Option<ExecMeta>,
    provider: Option<String>,
    cost: Decimal,
) {
    let Some(engine) = &state.budgets else {
        return;
    };
    let units = to_units(cost);
    if units == 0 {
        return;
    }
    let details = auth.note.snapshot();
    let mut applied = details.budgets;
    // These depend on where the request ended up, which the check could not know.
    if let Some(store) = &state.store {
        let mut places = vec![];
        places.extend(provider.map(|p| ("provider".to_string(), p)));
        places.extend(
            meta.as_ref()
                .map(|m| m.deployment_id.clone())
                .filter(|d| !d.is_empty())
                .map(|d| ("deployment".to_string(), d)),
        );
        if let Ok(budgets) = engine.budgets_of(store, &places).await {
            applied.extend(budgets.into_iter().filter_map(|b| engine.applied(b, None)));
        }
    }
    let mut seen = HashSet::new();
    for budget in &applied {
        if !seen.insert(budget.budget.assignment_id)
            || !spend_applies(&budget.budget, details.model.as_deref(), meta.as_ref())
        {
            continue;
        }
        let after = engine.add(budget, units).await;
        let before = after - units;
        if details.key_budget.is_some_and(|(id, _, _)| id == budget.budget.assignment_id) {
            auth.note.update(|note| {
                if let Some(known) = &mut note.key_budget {
                    known.1 = after;
                }
            });
        }
        alert_on_crossing(&state, &budget.budget, before, after);
    }
}

/// Counts spend settled later than its request, such as a batch's when it ends: against every
/// budget of its owner (`entities`, as [`entities_of`] gives them), its provider and its deployment.
pub(crate) async fn record_settled(
    state: &Arc<AppState>,
    entities: Vec<(String, String)>,
    meta: &ExecMeta,
    provider: Option<&str>,
    cost: Decimal,
) {
    let (Some(engine), Some(store)) = (&state.budgets, &state.store) else {
        return;
    };
    let units = to_units(cost);
    if units == 0 {
        return;
    }
    let mut places = entities;
    places.extend(provider.map(|p| ("provider".to_string(), p.to_string())));
    places.push(("deployment".to_string(), meta.deployment_id.clone()));
    let budgets = match engine.budgets_of(store, &places).await {
        Ok(budgets) => budgets,
        Err(e) => {
            tracing::error!(error = %e.message, "cannot find the budgets settled spend counts against; it is recorded but not counted");
            return;
        }
    };
    let mut seen = HashSet::new();
    for budget in budgets.into_iter().filter_map(|b| engine.applied(b, None)) {
        if !seen.insert(budget.budget.assignment_id) || !spend_applies(&budget.budget, None, Some(meta)) {
            continue;
        }
        let after = engine.add(&budget, units).await;
        alert_on_crossing(state, &budget.budget, after - units, after);
    }
}

/// Only the increment that crosses a line sends the alert, so instances do not send it twice.
fn alert_on_crossing(state: &Arc<AppState>, budget: &ActiveBudget, before: i64, after: i64) {
    let now = Utc::now();
    let crossed = |line: Decimal| before < to_units(line) && after >= to_units(line);
    let (kind, level) = if budget.limit(now).is_some_and(crossed) {
        (AlertKind::BudgetExhausted, "has been used up")
    } else if budget.soft_budget.is_some_and(crossed) {
        (AlertKind::BudgetSoftLimit, "has passed its soft limit")
    } else {
        return;
    };
    tracing::warn!(budget = %budget.name, entity = %budget.entity_id, spent = %to_amount(after), "budget {level}");
    if state.alerts.is_none() {
        return;
    }
    let alert = crate::alerts::Alert {
        kind,
        // One per line crossed, per window.
        fingerprint: format!("budget:{}:{}:{}", budget.assignment_id, budget.window_start.timestamp(), kind.as_str()),
        subject: format!("Budget {} {level}", budget.name),
        body: format!(
            "The budget {} on {} {} {level}.\n\nSpent so far this window: ${}\n",
            budget.name,
            budget.entity_type,
            budget.entity_id,
            to_amount(after).normalize()
        ),
    };
    let state = state.clone();
    tokio::spawn(async move {
        crate::alerts::raise(&state, &alert, true).await;
    });
}

/// Starts new windows for budgets that are due.
pub(crate) async fn reset_due(state: &AppState, now: DateTime<Utc>) {
    let Some(store) = &state.store else {
        return;
    };
    let actor = lv_store::Actor { kind: "scheduler", id: "budgets".into(), request_id: None, if_match: None };
    match store.reset_due_budgets(&actor, now).await {
        Ok(0) => {}
        Ok(count) => {
            tracing::info!(count, "started new budget windows");
            state.auth_cache.clear();
        }
        Err(e) => tracing::warn!(error = %e, "cannot reset budgets"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_survive_the_counter_exactly() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(to_units(d("0.0000000001")), 1);
        assert_eq!(to_amount(to_units(d("12.3456789012"))), d("12.3456789012"));
        // Below a counter's resolution, it rounds up: never under-count spend.
        assert_eq!(to_units(d("0.00000000001")), 1);
        assert_eq!(to_units(d("100000000000")), i64::MAX, "beyond a counter's range it stays at the top");
    }
}
