//! Vector stores through the management API: every store an administrator may see, whoever made
//! it, with its files; renamed or deleted; and searched, to see what a store finds. Stores are made
//! and filled through `/v1/vector_stores`, by the keys that own them.

use std::sync::{Arc, atomic::Ordering};

use axum::{
    Json,
    extract::{Path, Query, State},
};
use lv_store::{FileOwner, VectorStore, VectorStoreFile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{ApiResult, Principal, Problem, Res, no_content, ok};
use crate::{AppState, vectors};

type St = State<Arc<AppState>>;

/// A page of stores or files; `next_cursor` is the last one's id.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct VectorStorePage<T> {
    data: Vec<T>,
    next_cursor: Option<String>,
    has_more: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct StoreQuery {
    limit: Option<i64>,
    cursor: Option<String>,
    organization_id: Option<Uuid>,
    team_id: Option<Uuid>,
    project_id: Option<Uuid>,
    user_id: Option<Uuid>,
    key_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct FileQuery {
    limit: Option<i64>,
    cursor: Option<String>,
    /// `in_progress`, `completed`, `failed` or `cancelled`.
    status: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct VectorStorePatch {
    /// `null` removes the name.
    #[serde(default, deserialize_with = "super::budgets::double_option")]
    name: Option<Option<String>>,
}

fn limit_of(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, 200)
}

/// Where a store sits, for the permission checks: its project, team or organization, or the
/// instance for a person's or a key's own.
fn res_of(s: &VectorStore) -> Res {
    match (s.project_id, s.team_id, s.organization_id) {
        (Some(project), Some(team), org) => Res::Project { org, team, project },
        (None, Some(team), org) => Res::Team { org, team },
        (None, None, Some(org)) => Res::Org(org),
        _ => Res::Instance,
    }
}

/// A store the caller may read, or change when `write`.
async fn stored(p: &Principal, id: &str, write: bool) -> Result<VectorStore, Problem> {
    let row = p.db()?.get_vector_store(id).await?;
    let perm = if write { "vector_stores:write" } else { "vector_stores:read" };
    // People may always see and manage their own, unless the key in use leaves vector stores out.
    if row.user_id.is_some() && row.user_id == p.user_id() && p.key_allows(perm) {
        return Ok(row);
    }
    p.require(perm, "vector_stores:read", res_of(&row))?;
    Ok(row)
}

pub(crate) async fn list(p: Principal, Query(q): Query<StoreQuery>) -> ApiResult {
    if !p.key_allows("vector_stores:read") {
        return Err(Problem::forbidden("read vector stores (vector_stores:read)"));
    }
    let owner = FileOwner {
        key_id: q.key_id,
        user_id: q.user_id,
        team_id: q.team_id,
        project_id: q.project_id,
        organization_id: q.organization_id,
    };
    let vis = p.visibility("vector_stores:read");
    let (data, more) = p.db()?.admin_vector_stores(&vis, &owner, q.cursor.as_deref(), limit_of(q.limit)).await?;
    let next_cursor = more.then(|| data.last().map(|s| s.id.clone())).flatten();
    ok(VectorStorePage { has_more: next_cursor.is_some(), data, next_cursor })
}

pub(crate) async fn get(p: Principal, Path(id): Path<String>) -> ApiResult {
    ok(stored(&p, &id, false).await?)
}

pub(crate) async fn files(p: Principal, Path(id): Path<String>, Query(q): Query<FileQuery>) -> ApiResult {
    let row = stored(&p, &id, false).await?;
    if q.status.as_deref().is_some_and(|s| !["in_progress", "completed", "failed", "cancelled"].contains(&s)) {
        return Err(Problem::invalid("`status` is in_progress, completed, failed or cancelled"));
    }
    let (data, more): (Vec<VectorStoreFile>, bool) =
        p.db()?.list_vector_store_files(&row.id, q.status.as_deref(), q.cursor.as_deref(), limit_of(q.limit)).await?;
    let next_cursor = more.then(|| data.last().map(|f| f.file_id.clone())).flatten();
    ok(VectorStorePage { has_more: next_cursor.is_some(), data, next_cursor })
}

pub(crate) async fn rename(p: Principal, Path(id): Path<String>, Json(b): Json<VectorStorePatch>) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    let name = match b.name {
        None => return ok(row),
        Some(n) => n.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()),
    };
    if name.as_ref().is_some_and(|n| n.len() > 256) {
        return Err(Problem::invalid("`name`: at most 256 characters"));
    }
    ok(p.db()?.update_vector_store(&row.id, Some(name), None, None).await?)
}

pub(crate) async fn delete(p: Principal, Path(id): Path<String>) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    p.db()?.delete_vector_store(&row.id).await?;
    no_content()
}

/// Searches a store as `/v1/vector_stores/{id}/search` does, to see what it finds. The query is
/// embedded with the store's model and recorded against the caller.
pub(crate) async fn search(
    State(st): St,
    p: Principal,
    Path(id): Path<String>,
    Json(b): Json<Map<String, Value>>,
) -> ApiResult {
    let row = stored(&p, &id, true).await?;
    if !st.vectors_enabled.load(Ordering::Relaxed) {
        return Err(Problem::invalid("vector stores need the pgvector extension in the database"));
    }
    let s = vectors::Search::read(&b, 10).map_err(|e| Problem::invalid(e.message))?;
    let store = p.db()?.clone();
    // A dashboard session may call no models itself; an administrator who may change this store
    // may search it with the store's own model, and only that one, recorded against them.
    let auth = if p.auth.can_infer() {
        p.auth.clone()
    } else {
        let mut a = (*p.auth).clone();
        a.scopes.push("inference".into());
        a.allowed_models = Some(vec![row.embedding_model.clone()]);
        Arc::new(a)
    };
    let started = std::time::Instant::now();
    match vectors::search_stores(&st, &auth, &store, std::slice::from_ref(&row.id), &s).await {
        Ok(hits) => ok(json!({
            "data": hits.iter().map(vectors::hit_json).collect::<Vec<_>>(),
            "ms": started.elapsed().as_millis() as u64,
        })),
        Err(e) => ok(json!({ "error": e.message, "ms": started.elapsed().as_millis() as u64 })),
    }
}
