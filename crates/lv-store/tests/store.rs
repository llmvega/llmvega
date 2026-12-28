//! Store integration tests against PostgreSQL (`LV_TEST_DATABASE_URL`; skipped when unset).

use chrono::{Duration, Utc};
use lv_store::{
    Actor, AuditFilter, GroupBinding, IdempotencyClaim, KeyFilter, KeyPatch, NewKeyRow, NewSsoProvider, NewTeamModel,
    Page, Scope, ScopePatch, StoreError, Visibility, keys, testing::TestDb,
};
use serde_json::json;
use uuid::Uuid;

fn root() -> Actor {
    Actor { kind: "master_key", id: "master".into(), request_id: Some("req-1".into()), if_match: None }
}

fn all() -> Visibility {
    Visibility { all: true, ..Default::default() }
}

macro_rules! db {
    () => {
        match TestDb::new().await {
            Some(db) => db.store,
            None => {
                eprintln!("skipping: LV_TEST_DATABASE_URL not set");
                return;
            }
        }
    };
}

fn new_key(team: Option<Uuid>, org: Option<Uuid>, user: Option<Uuid>, pepper: &[u8]) -> (String, NewKeyRow) {
    let k = keys::generate();
    let row = NewKeyRow {
        key_hash: keys::hash(pepper, &k.plaintext),
        key_prefix: k.display_prefix.clone(),
        key_last4: k.last4.clone(),
        name: Some("test".into()),
        user_id: user,
        team_id: team,
        project_id: None,
        organization_id: org,
        models: vec![],
        scopes: vec!["inference".into()],
        allowed_ips: vec![],
        enforced_params: vec![],
        allowed_cache_controls: None,
        store_bodies: None,
        aliases: serde_json::json!({}),
        metadata: json!({}),
        expires_at: None,
        rotation: None,
    };
    (k.plaintext, row)
}

#[tokio::test]
async fn tenancy_crud_uniqueness_and_guards() {
    let s = db!();
    let a = root();
    let org = s.create_org(&a, "Acme", vec![], json!({})).await.unwrap();
    assert!(
        matches!(s.create_org(&a, "ACME", vec![], json!({})).await, Err(StoreError::Conflict(_))),
        "names are case-insensitive"
    );
    let team = s.create_team(&a, Some(org.id), "Search", vec!["gpt".into()], json!({})).await.unwrap();
    assert!(matches!(
        s.create_team(&a, Some(Uuid::now_v7()), "X", vec![], json!({})).await,
        Err(StoreError::Invalid(_))
    ));
    let project = s.create_project(&a, &team, "Ranking", None, vec![], json!({})).await.unwrap();
    let user = s.create_user(&a, "dev@acme.test", Some("Dev".into()), json!({})).await.unwrap();
    s.add_team_member(&a, &team, user.id).await.unwrap();
    s.add_team_member(&a, &team, user.id).await.unwrap(); // idempotent
    assert_eq!(s.team_members(team.id).await.unwrap().len(), 1);

    let updated = s.update_team(&a, team.id, ScopePatch { blocked: Some(true), ..Default::default() }).await.unwrap();
    assert!(updated.blocked && updated.name == "Search");

    // A team with projects or live keys cannot be deleted; an org with teams cannot either.
    assert!(matches!(s.delete_team(&a, team.id).await, Err(StoreError::Conflict(_))));
    assert!(matches!(s.delete_org(&a, org.id).await, Err(StoreError::Conflict(_))));
    s.delete_project(&a, project.id, Some(org.id)).await.unwrap();
    s.delete_team(&a, team.id).await.unwrap();
    s.delete_org(&a, org.id).await.unwrap();
    assert!(matches!(s.get_team(team.id).await, Err(StoreError::NotFound)));
}

#[tokio::test]
async fn visibility_scopes_listing_and_pagination() {
    let s = db!();
    let a = root();
    let org1 = s.create_org(&a, "One", vec![], json!({})).await.unwrap();
    let org2 = s.create_org(&a, "Two", vec![], json!({})).await.unwrap();
    let mut teams1 = vec![];
    for i in 0..5 {
        teams1.push(s.create_team(&a, Some(org1.id), &format!("t{i}"), vec![], json!({})).await.unwrap());
    }
    let other = s.create_team(&a, Some(org2.id), "other", vec![], json!({})).await.unwrap();

    let org1_view = Visibility { org_ids: vec![org1.id], ..Default::default() };
    let first = s.list_teams(&org1_view, None, Page::new(None, Some(2))).await.unwrap();
    assert_eq!(first.data.len(), 2);
    let mut seen: Vec<Uuid> = first.data.iter().map(|t| t.id).collect();
    let mut cursor = first.next_cursor;
    while let Some(c) = cursor {
        let p = s.list_teams(&org1_view, None, Page::new(Some(c), Some(2))).await.unwrap();
        seen.extend(p.data.iter().map(|t| t.id));
        cursor = p.next_cursor;
    }
    assert_eq!(seen, teams1.iter().map(|t| t.id).collect::<Vec<_>>(), "cursor paging returns every row once, in order");
    assert!(!seen.contains(&other.id));

    let team_view = Visibility { team_ids: vec![other.id], ..Default::default() };
    let only = s.list_teams(&team_view, None, Page::new(None, None)).await.unwrap();
    assert_eq!(only.data.iter().map(|t| t.id).collect::<Vec<_>>(), vec![other.id]);
    assert!(
        s.list_teams(&Visibility::default(), None, Page::new(None, None)).await.unwrap().data.is_empty(),
        "no scopes, no rows"
    );
    assert_eq!(s.list_orgs(&all(), Page::new(None, None)).await.unwrap().data.len(), 2);
}

#[tokio::test]
async fn keys_lookup_rotation_grace_and_delete() {
    let s = db!();
    let a = root();
    let pepper = b"test-pepper";
    let org = s.create_org(&a, "Acme", vec!["gpt".into()], json!({})).await.unwrap();
    let team = s.create_team(&a, Some(org.id), "T", vec!["gpt".into(), "claude".into()], json!({})).await.unwrap();
    let (plain, row) = new_key(Some(team.id), Some(org.id), None, pepper);
    let key = s.create_key(&a, row).await.unwrap();
    assert!(plain.starts_with(&key.key_prefix));

    let found = s.find_key_for_auth(&keys::hash(pepper, &plain)).await.unwrap().unwrap();
    assert_eq!(
        (found.id, found.team_models.clone().unwrap().len(), found.org_models.clone().unwrap().len()),
        (key.id, 2, 1)
    );
    assert!(
        s.find_key_for_auth(&keys::hash(b"other-pepper", &plain)).await.unwrap().is_none(),
        "the pepper is part of the hash"
    );

    // Rotation with a grace period: both secrets work; without grace only the new one.
    let next = keys::generate();
    s.rotate_key(
        &a,
        key.id,
        &keys::hash(pepper, &next.plaintext),
        &next.display_prefix,
        &next.last4,
        Some(Utc::now() + Duration::minutes(5)),
    )
    .await
    .unwrap();
    assert!(s.find_key_for_auth(&keys::hash(pepper, &plain)).await.unwrap().is_some());
    assert!(s.find_key_for_auth(&keys::hash(pepper, &next.plaintext)).await.unwrap().is_some());
    let third = keys::generate();
    let rotated = s
        .rotate_key(&a, key.id, &keys::hash(pepper, &third.plaintext), &third.display_prefix, &third.last4, None)
        .await
        .unwrap();
    assert_eq!(rotated.rotation_count, 2);
    assert!(s.find_key_for_auth(&keys::hash(pepper, &next.plaintext)).await.unwrap().is_none());
    assert!(s.find_key_for_auth(&keys::hash(pepper, &plain)).await.unwrap().is_none());

    let blocked = s.update_key(&a, key.id, KeyPatch { blocked: Some(true), ..Default::default() }).await.unwrap();
    assert!(blocked.blocked);
    s.delete_key(&a, key.id).await.unwrap();
    assert!(s.find_key_for_auth(&keys::hash(pepper, &third.plaintext)).await.unwrap().is_none());
    assert!(s.list_keys(&all(), &KeyFilter::default(), Page::new(None, None)).await.unwrap().data.is_empty());
    assert_eq!(
        s.list_keys(&all(), &KeyFilter { include_deleted: true, ..Default::default() }, Page::new(None, None))
            .await
            .unwrap()
            .data
            .len(),
        1
    );

    // Every change above left an audit row, newest first, with the request id.
    let log = s
        .list_audit(&all(), &AuditFilter { object_id: Some(key.id.to_string()), limit: 50, ..Default::default() })
        .await
        .unwrap();
    let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, vec!["keys.delete", "keys.block", "keys.rotate", "keys.rotate", "keys.create"]);
    assert!(log.iter().all(|e| e.request_id.as_deref() == Some("req-1") && e.team_id == Some(team.id)));
    assert!(serde_json::to_string(&log).unwrap().find(&plain).is_none(), "the audit log never contains a key");
}

#[tokio::test]
async fn role_bindings_and_grants() {
    let s = db!();
    let a = root();
    let org = s.create_org(&a, "Acme", vec![], json!({})).await.unwrap();
    let user = s.create_user(&a, "admin@acme.test", None, json!({})).await.unwrap();
    let b = s.create_binding(&a, user.id, "admin", "organization", Some(org.id), (Some(org.id), None)).await.unwrap();
    assert!(matches!(
        s.create_binding(&a, user.id, "admin", "organization", Some(org.id), (Some(org.id), None)).await,
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        s.create_binding(&a, user.id, "nope", "instance", None, (None, None)).await,
        Err(StoreError::Invalid(_))
    ));
    let grants = s.grants_for_user(user.id).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert!(grants[0].permissions.contains(&"keys:write".to_string()));
    let roles: Vec<String> = s.list_roles().await.unwrap().into_iter().map(|r| r.id).collect();
    assert_eq!(roles, vec!["admin", "developer", "owner", "viewer"]);
    s.delete_binding(&a, b.id, (Some(org.id), None)).await.unwrap();
    assert!(s.grants_for_user(user.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn committed_changes_are_announced_and_failed_ones_are_not() {
    let s = db!();
    let a = root();
    let mut listener = s.invalidation_listener().await.unwrap();
    s.create_org(&a, "Acme", vec![], json!({})).await.unwrap();
    let n = tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv()).await.unwrap().unwrap();
    assert_eq!(n.payload(), "organizations.create");

    // Rejected by the unique index: the transaction rolls back, so nothing is announced.
    assert!(s.create_org(&a, "ACME", vec![], json!({})).await.is_err());
    assert!(tokio::time::timeout(std::time::Duration::from_millis(300), listener.recv()).await.is_err());
}

#[tokio::test]
async fn user_and_membership_commit_together() {
    let s = db!();
    let a = root();
    let org = s.create_org(&a, "Acme", vec![], json!({})).await.unwrap();
    let u = s.create_user_in(&a, "a@acme.test", None, json!({}), Some(org.id)).await.unwrap();
    assert_eq!(s.org_members(org.id).await.unwrap()[0].id, u.id);
    assert!(s.create_user_in(&a, "b@acme.test", None, json!({}), Some(Uuid::now_v7())).await.is_err());
    assert!(s.find_user_by_email("b@acme.test").await.unwrap().is_none(), "no user without the membership");
}

fn all_rows_view() -> Visibility {
    Visibility { all: true, ..Default::default() }
}

/// The backstop itself: these calls deliberately pass an all-seeing `Visibility`, as an application
/// bug would, and expect the database to refuse other tenants' rows anyway.
#[tokio::test]
async fn row_level_security_contains_a_scoped_store() {
    let db = match TestDb::new().await {
        Some(db) => db,
        None => return,
    };
    let (s, a) = (db.store.clone(), root());
    assert!(s.rls_enforced().await.unwrap());
    let page = || Page::new(None, Some(200));
    let (org_a, org_b) = (
        s.create_org(&a, "A", vec![], json!({})).await.unwrap(),
        s.create_org(&a, "B", vec![], json!({})).await.unwrap(),
    );
    let team_a = s.create_team(&a, Some(org_a.id), "TA", vec![], json!({})).await.unwrap();
    let team_a2 = s.create_team(&a, Some(org_a.id), "TA2", vec![], json!({})).await.unwrap();
    let team_b = s.create_team(&a, Some(org_b.id), "TB", vec![], json!({})).await.unwrap();
    let project_a = s.create_project(&a, &team_a, "PA", None, vec![], json!({})).await.unwrap();
    let project_a2 = s.create_project(&a, &team_a, "PA2", None, vec![], json!({})).await.unwrap();
    let project_b = s.create_project(&a, &team_b, "PB", None, vec![], json!({})).await.unwrap();
    let pepper = b"p";
    let (_, ka) = new_key(Some(team_a.id), Some(org_a.id), None, pepper);
    let (_, kb) = new_key(Some(team_b.id), Some(org_b.id), None, pepper);
    let key_a = s.create_key(&a, ka).await.unwrap();
    let key_b = s.create_key(&a, kb).await.unwrap();
    let cust_b = s.create_customer(&a, Some(org_b.id), "c", None, vec![], vec![], json!({})).await.unwrap();

    // With no scope at all, nothing is visible and nothing can be written.
    let raw = &db.raw;
    assert!(matches!(raw.get_org(org_a.id).await, Err(StoreError::NotFound)));
    assert!(raw.list_keys(&all_rows_view(), &KeyFilter::default(), page()).await.unwrap().data.is_empty());
    assert!(raw.create_org(&a, "Sneaky", vec![], json!({})).await.is_err());

    // Scoped to organization A.
    let scoped = s.scoped(lv_store::Scope { orgs: vec![org_a.id], ..Default::default() });
    let ids = |v: Vec<Uuid>| {
        let mut v = v;
        v.sort();
        v
    };
    let orgs = scoped.list_orgs(&all_rows_view(), page()).await.unwrap().data;
    assert_eq!(orgs.iter().map(|o| o.id).collect::<Vec<_>>(), vec![org_a.id]);
    let teams = scoped.list_teams(&all_rows_view(), None, page()).await.unwrap().data;
    assert_eq!(ids(teams.iter().map(|t| t.id).collect()), ids(vec![team_a.id, team_a2.id]));
    let projects = scoped.list_projects(&all_rows_view(), None, page()).await.unwrap().data;
    assert_eq!(ids(projects.iter().map(|p| p.id).collect()), ids(vec![project_a.id, project_a2.id]));
    let keys = scoped.list_keys(&all_rows_view(), &KeyFilter::default(), page()).await.unwrap().data;
    assert_eq!(keys.iter().map(|k| k.id).collect::<Vec<_>>(), vec![key_a.id]);
    assert!(scoped.list_customers(&all_rows_view(), None, page()).await.unwrap().data.is_empty());
    let f = AuditFilter { limit: 500, ..Default::default() };
    let audit = scoped.list_audit(&all_rows_view(), &f).await.unwrap();
    assert!(!audit.is_empty() && audit.iter().all(|e| e.organization_id == Some(org_a.id)));

    // By id, and for writes: another tenant's rows simply do not exist.
    assert!(matches!(scoped.get_org(org_b.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.get_team(team_b.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.get_project(project_b.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.get_key(key_b.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.get_customer(cust_b.id).await, Err(StoreError::NotFound)));
    assert!(scoped.find_customer(Some(org_b.id), "c").await.unwrap().is_none());
    let patch = || ScopePatch { name: Some("pwned".into()), ..Default::default() };
    assert!(matches!(scoped.update_team(&a, team_b.id, patch()).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.update_org(&a, org_b.id, patch()).await, Err(StoreError::NotFound)));
    let block = KeyPatch { blocked: Some(true), ..Default::default() };
    assert!(matches!(scoped.update_key(&a, key_b.id, block).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.delete_key(&a, key_b.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.delete_team(&a, team_b.id).await, Err(StoreError::NotFound)));
    assert!(!s.get_key(key_b.id).await.unwrap().blocked);
    // Moving a row into another tenant, or creating one there, is refused too.
    assert!(scoped.create_team(&a, Some(org_b.id), "Planted", vec![], json!({})).await.is_err());
    assert!(scoped.create_customer(&a, Some(org_b.id), "planted", None, vec![], vec![], json!({})).await.is_err());

    // A team's holder can read its organization's ceiling, without seeing sibling teams.
    let user = s.create_user(&a, "dev@a.test", None, json!({})).await.unwrap();
    s.add_org_member(&a, org_a.id, user.id).await.unwrap();
    s.add_team_member(&a, &team_a, user.id).await.unwrap();
    s.create_binding(&a, user.id, "developer", "team", Some(team_a.id), (Some(org_a.id), Some(team_a.id)))
        .await
        .unwrap();
    let grants = s.grants_for_user(user.id).await.unwrap();
    let team_scope = s.scope_for(user.id, &grants).await.unwrap();
    assert_eq!(team_scope.parent_orgs, vec![org_a.id]);
    let dev = s.scoped(team_scope);
    assert_eq!(dev.get_org(org_a.id).await.unwrap().id, org_a.id);
    assert!(dev.update_org(&a, org_a.id, patch()).await.is_err(), "ancestors are read-only");
    let teams = dev.list_teams(&all_rows_view(), None, page()).await.unwrap().data;
    assert_eq!(teams.iter().map(|t| t.id).collect::<Vec<_>>(), vec![team_a.id]);
    assert!(matches!(dev.get_team(team_a2.id).await, Err(StoreError::NotFound)));
    assert!(matches!(dev.get_org(org_b.id).await, Err(StoreError::NotFound)));

    // A project's holder reads up the chain but not sideways.
    let scope = s
        .scope_for(
            user.id,
            &[lv_store::Grant {
                role_id: "viewer".into(),
                permissions: vec![],
                scope_type: "project".into(),
                scope_id: Some(project_a.id),
            }],
        )
        .await
        .unwrap();
    assert_eq!((scope.parent_teams.clone(), scope.parent_orgs.clone()), (vec![team_a.id], vec![org_a.id]));
    let viewer = s.scoped(scope);
    assert_eq!(viewer.get_project(project_a.id).await.unwrap().id, project_a.id);
    assert_eq!(viewer.get_team(team_a.id).await.unwrap().id, team_a.id);
    assert!(matches!(viewer.get_project(project_a2.id).await, Err(StoreError::NotFound)));

    // Instance grants see everything.
    let owner = s
        .scope_for(
            user.id,
            &[lv_store::Grant {
                role_id: "owner".into(),
                permissions: vec![],
                scope_type: "instance".into(),
                scope_id: None,
            }],
        )
        .await
        .unwrap();
    assert_eq!(s.scoped(owner).list_orgs(&all_rows_view(), page()).await.unwrap().data.len(), 2);
}

#[tokio::test]
async fn the_audit_log_is_append_only_even_for_the_system_scope() {
    let db = match TestDb::new().await {
        Some(db) => db,
        None => return,
    };
    db.store.create_org(&root(), "A", vec![], json!({})).await.unwrap();
    let mut tx = db.store.pool().begin().await.unwrap();
    sqlx::query("SELECT set_config('lv.scope_all', 'on', true)").execute(&mut *tx).await.unwrap();
    let changed = sqlx::query("UPDATE audit_log SET actor_id = 'forged'").execute(&mut *tx).await.unwrap();
    let removed = sqlx::query("DELETE FROM audit_log").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((changed.rows_affected(), removed.rows_affected()), (0, 0));
    let log = db.store.list_audit(&all_rows_view(), &AuditFilter { limit: 10, ..Default::default() }).await.unwrap();
    assert_eq!(log[0].actor_id, "master");
}

#[tokio::test]
async fn versions_are_checked_under_the_row_lock() {
    let s = db!();
    let a = root();
    let org = s.create_org(&a, "A", vec![], json!({})).await.unwrap();
    let version = org.updated_at.timestamp_micros();
    let at = |v: i64| Actor { if_match: Some(vec![v]), ..root() };
    let rename = |n: &str| ScopePatch { name: Some(n.into()), ..Default::default() };
    assert!(matches!(s.update_org(&at(version - 1), org.id, rename("no")).await, Err(StoreError::Stale)));

    // Writers racing on one version: exactly one wins.
    let mut tasks = vec![];
    for i in 0..6 {
        let (s, actor) = (s.clone(), at(version));
        let id = org.id;
        let patch = rename(&format!("n{i}"));
        tasks.push(tokio::spawn(async move { s.update_org(&actor, id, patch).await }));
    }
    let mut wins = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => wins += 1,
            Err(StoreError::Stale) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(wins, 1);
}

#[tokio::test]
async fn idempotency_claims_expire_and_abandoned_ones_can_be_retaken() {
    let s = db!();
    let (h, fp) = (b"hash".as_slice(), b"fp".as_slice());
    assert_eq!(s.claim_idempotency(h, fp).await.unwrap(), IdempotencyClaim::Claimed);
    assert_eq!(s.claim_idempotency(h, fp).await.unwrap(), IdempotencyClaim::InProgress);
    assert_eq!(s.claim_idempotency(h, b"other").await.unwrap(), IdempotencyClaim::Mismatch);

    // A claim left by an instance that died is released after a minute; a finished one is not.
    let age = |interval: &'static str| {
        let s = s.clone();
        async move {
            sqlx::query(&format!("UPDATE idempotency_keys SET created_at = now() - interval '{interval}'"))
                .execute(s.pool())
                .await
                .unwrap();
        }
    };
    age("61 seconds").await;
    assert_eq!(s.claim_idempotency(h, fp).await.unwrap(), IdempotencyClaim::Claimed);
    s.finish_idempotency(h, 201, b"sealed").await.unwrap();
    age("61 seconds").await;
    assert_eq!(
        s.claim_idempotency(h, fp).await.unwrap(),
        IdempotencyClaim::Done { status: 201, response: b"sealed".to_vec() }
    );

    // After 24 hours it is gone, by reclaiming or by the sweep.
    age("25 hours").await;
    assert_eq!(s.claim_idempotency(h, fp).await.unwrap(), IdempotencyClaim::Claimed);
    s.finish_idempotency(h, 201, b"sealed").await.unwrap();
    assert_eq!(s.sweep_idempotency().await.unwrap(), 0);
    age("25 hours").await;
    assert_eq!(s.sweep_idempotency().await.unwrap(), 1);

    // Releasing frees the key at once.
    assert_eq!(s.claim_idempotency(h, fp).await.unwrap(), IdempotencyClaim::Claimed);
    s.release_idempotency(h).await.unwrap();
    assert_eq!(s.claim_idempotency(h, b"new").await.unwrap(), IdempotencyClaim::Claimed);
}

#[tokio::test]
async fn attempts_are_claimed_one_at_a_time_however_many_arrive() {
    let s = db!();
    let mut claims = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let s = s.clone();
        claims.spawn(async move { s.claim_attempt("burst", 3).await.unwrap() });
    }
    let granted = claims.join_all().await.into_iter().filter(|&yes| yes).count();
    assert_eq!(granted, 3, "exactly as many as are free");
    assert!(s.login_locked_until(&["burst".to_string()]).await.unwrap().is_some());

    // Once the lock passes, the next attempt goes ahead and locks it again, for longer.
    let lock_length = |s: lv_store::Store| async move {
        sqlx::query_scalar::<_, f64>(
            "SELECT extract(epoch FROM locked_until - now())::float8 FROM login_attempts WHERE key = 'burst'",
        )
        .fetch_one(s.pool())
        .await
        .unwrap()
    };
    assert!(lock_length(s.clone()).await <= 30.0);
    sqlx::query("UPDATE login_attempts SET locked_until = now() - interval '1 second' WHERE key = 'burst'")
        .execute(s.pool())
        .await
        .unwrap();
    assert!(s.claim_attempt("burst", 3).await.unwrap());
    assert!(!s.claim_attempt("burst", 3).await.unwrap());
    assert!(lock_length(s.clone()).await > 30.0);

    // An hour of quiet forgets it all.
    sqlx::query(
        "UPDATE login_attempts SET locked_until = NULL, updated_at = now() - interval '2 hours' WHERE key = 'burst'",
    )
    .execute(s.pool())
    .await
    .unwrap();
    assert!(s.claim_attempt("burst", 3).await.unwrap());
    let failures: i32 = sqlx::query_scalar("SELECT failures FROM login_attempts WHERE key = 'burst'")
        .fetch_one(s.pool())
        .await
        .unwrap();
    assert_eq!(failures, 1);

    // Giving one back undoes the lock it brought on, and not one it did not.
    assert!(s.claim_attempt("given", 1).await.unwrap());
    assert!(!s.claim_attempt("given", 1).await.unwrap());
    s.release_attempt("given", 1).await.unwrap();
    assert!(s.claim_attempt("given", 1).await.unwrap(), "that lock came from the attempt given back");
    assert!(s.claim_attempt("kept", 1).await.unwrap());
    sqlx::query("UPDATE login_attempts SET failures = 5 WHERE key = 'kept'").execute(s.pool()).await.unwrap();
    s.release_attempt("kept", 1).await.unwrap();
    assert!(!s.claim_attempt("kept", 1).await.unwrap(), "that one came from earlier attempts");

    // All or nothing: a key refused gives back those claimed before it, and later ones stay untouched.
    assert!(s.claim_attempt("locked", 1).await.unwrap());
    assert!(!s.claim_attempts(&[("wide", 10), ("locked", 1), ("after", 10)]).await.unwrap());
    let counted: Vec<(String, i32)> =
        sqlx::query_as("SELECT key, failures FROM login_attempts WHERE key IN ('wide', 'after') ORDER BY key")
            .fetch_all(s.pool())
            .await
            .unwrap();
    assert_eq!(counted, vec![("wide".to_string(), 0)]);
    assert!(s.claim_attempts(&[("wide", 10), ("after", 10)]).await.unwrap());
}

/// The newer tables hold the same line as the others: the store tests pass an all-seeing view, as
/// an application bug would, and only the database stands in the way.
#[tokio::test]
async fn row_level_security_covers_identity_settings_and_team_models() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (s, a) = (&db.store, root());
    let page = || Page::new(None, None);
    let org_a = s.create_org(&a, "A", vec![], json!({})).await.unwrap();
    let org_b = s.create_org(&a, "B", vec![], json!({})).await.unwrap();
    let team_a = s.create_team(&a, Some(org_a.id), "TA", vec![], json!({})).await.unwrap();
    let team_b = s.create_team(&a, Some(org_b.id), "TB", vec![], json!({})).await.unwrap();
    let model = |team: &lv_store::Team, name: &str| NewTeamModel {
        id: Uuid::now_v7(),
        team_id: team.id,
        organization_id: team.organization_id,
        name: name.into(),
        provider: "openai".into(),
        model: "m".into(),
        api_base: None,
        api_version: None,
        region: None,
        secrets: b"sealed".to_vec(),
        has_api_key: true,
        credential_names: vec![],
        weight: 1,
        order_index: 0,
        rpm: None,
        tpm: None,
        max_parallel: None,
        timeout_ms: None,
        stream_timeout_ms: None,
        max_input_tokens: None,
        mode: "chat".into(),
    };
    let model_a = s.create_team_model(&a, model(&team_a, "ma")).await.unwrap();
    let model_b = s.create_team_model(&a, model(&team_b, "mb")).await.unwrap();
    let binding = |team: &lv_store::Team, group: &str| GroupBinding {
        id: Uuid::now_v7(),
        provider: None,
        group_name: group.into(),
        role_id: Some("viewer".into()),
        scope_type: "team".into(),
        scope_id: Some(team.id),
        team_member: false,
        created_at: chrono::Utc::now(),
    };
    let binding_a =
        s.create_group_binding(&a, &binding(&team_a, "ga"), (Some(org_a.id), Some(team_a.id))).await.unwrap();
    let binding_b =
        s.create_group_binding(&a, &binding(&team_b, "gb"), (Some(org_b.id), Some(team_b.id))).await.unwrap();
    let (_, key_a) = new_key(Some(team_a.id), Some(org_a.id), None, b"p");
    let (_, key_b) = new_key(Some(team_b.id), Some(org_b.id), None, b"p");
    let key_a = s.create_key(&a, key_a).await.unwrap();
    let key_b = s.create_key(&a, key_b).await.unwrap();
    let mapping_a = s.create_jwt_mapping(&a, "https://i", "sa", &key_a).await.unwrap();
    let mapping_b = s.create_jwt_mapping(&a, "https://i", "sb", &key_b).await.unwrap();
    let sso = NewSsoProvider {
        id: "corp".into(),
        issuer: "https://i".into(),
        client_id: "c".into(),
        client_secret: b"sealed".to_vec(),
        redirect_uri: "https://g/cb".into(),
        scopes: vec![],
        identity: json!({}),
        enabled: true,
    };
    s.create_sso_provider(&a, sso.clone()).await.unwrap();

    // With no scope at all, nothing shows.
    let raw = &db.raw;
    assert!(matches!(raw.get_team_model(model_a.id).await, Err(StoreError::NotFound)));
    assert!(raw.all_team_models().await.unwrap().is_empty());
    assert!(raw.list_group_bindings(page()).await.unwrap().data.is_empty());
    assert!(raw.list_jwt_mappings(page()).await.unwrap().data.is_empty());
    assert!(raw.list_sso_providers().await.unwrap().is_empty());

    // One organization's administrator sees their own, and none of the others.
    let scoped = s.scoped(Scope { orgs: vec![org_a.id], ..Default::default() });
    assert_eq!(scoped.get_team_model(model_a.id).await.unwrap().id, model_a.id);
    assert!(matches!(scoped.get_team_model(model_b.id).await, Err(StoreError::NotFound)));
    assert_eq!(scoped.all_team_models().await.unwrap().len(), 1, "not even when asked for all of them");
    assert!(matches!(scoped.delete_team_model(&a, model_b.id).await, Err(StoreError::NotFound)));
    assert!(scoped.create_team_model(&a, model(&team_b, "planted")).await.is_err(), "nor can one be planted");

    assert_eq!(scoped.get_group_binding(binding_a.id).await.unwrap().id, binding_a.id);
    assert!(matches!(scoped.get_group_binding(binding_b.id).await, Err(StoreError::NotFound)));
    assert_eq!(scoped.list_group_bindings(page()).await.unwrap().data.len(), 1);
    let planted = scoped.create_group_binding(&a, &binding(&team_b, "planted"), (None, None)).await;
    assert!(planted.is_err());
    let instance = GroupBinding { scope_type: "instance".into(), scope_id: None, ..binding(&team_a, "everywhere") };
    assert!(scoped.create_group_binding(&a, &instance, (None, None)).await.is_err(), "nor reach above its scope");

    assert_eq!(scoped.get_jwt_mapping(mapping_a.id).await.unwrap().id, mapping_a.id);
    assert!(matches!(scoped.get_jwt_mapping(mapping_b.id).await, Err(StoreError::NotFound)));
    assert!(scoped.create_jwt_mapping(&a, "https://i", "planted", &key_b).await.is_err());

    // Sign-on providers are for the whole instance.
    assert!(scoped.list_sso_providers().await.unwrap().is_empty());
    assert!(matches!(scoped.get_sso_provider("corp").await, Err(StoreError::NotFound)));
    let other = NewSsoProvider { id: "planted".into(), ..sso };
    assert!(scoped.create_sso_provider(&a, other).await.is_err());
    assert!(matches!(scoped.delete_sso_provider(&a, "corp").await, Err(StoreError::NotFound)));

    // An organization's budget and what it applies to stay inside it, while shared budgets show.
    let new_budget = |org: Option<Uuid>, name: &str| lv_store::NewBudget {
        organization_id: org,
        name: name.into(),
        timezone: "UTC".into(),
        ..Default::default()
    };
    let budget_a = s.create_budget(&a, new_budget(Some(org_a.id), "a")).await.unwrap();
    let budget_b = s.create_budget(&a, new_budget(Some(org_b.id), "b")).await.unwrap();
    let shared = s.create_budget(&a, new_budget(None, "shared")).await.unwrap();
    let on = |team: &lv_store::Team| (team.organization_id, Some(team.id));
    let held =
        s.assign_budget(&a, &budget_a, "team", &team_a.id.to_string(), "", None, on(&team_a), None).await.unwrap();
    let theirs =
        s.assign_budget(&a, &budget_b, "team", &team_b.id.to_string(), "", None, on(&team_b), None).await.unwrap();
    assert!(matches!(raw.get_budget(budget_a.id).await, Err(StoreError::NotFound)));
    assert!(raw.list_budgets(page()).await.unwrap().data.is_empty());
    assert!(matches!(raw.get_budget(shared.id).await, Err(StoreError::NotFound)), "shared ones too, with no scope");
    let shared_group = s.create_access_group(&a, None, "shared", None, &[], &[]).await.unwrap();
    assert!(matches!(raw.get_access_group(shared_group.id).await, Err(StoreError::NotFound)));
    assert_eq!(scoped.get_access_group(shared_group.id).await.unwrap().id, shared_group.id);
    assert!(matches!(raw.get_budget_assignment(held.id).await, Err(StoreError::NotFound)));
    assert_eq!(scoped.get_budget(budget_a.id).await.unwrap().id, budget_a.id);
    assert!(matches!(scoped.get_budget(budget_b.id).await, Err(StoreError::NotFound)));
    assert_eq!(scoped.get_budget(shared.id).await.unwrap().id, shared.id);
    assert_eq!(scoped.get_budget_assignment(held.id).await.unwrap().id, held.id);
    assert!(matches!(scoped.get_budget_assignment(theirs.id).await, Err(StoreError::NotFound)));
    assert!(scoped.list_budget_assignments(budget_b.id).await.unwrap().is_empty());
    assert!(matches!(scoped.unassign_budget(&a, theirs.id).await, Err(StoreError::NotFound)));
    assert!(matches!(scoped.reset_budget_assignment(&a, theirs.id, None).await, Err(StoreError::NotFound)));
    assert!(
        scoped.assign_budget(&a, &budget_b, "tag", "planted", "", None, on(&team_b), None).await.is_err(),
        "nor planted"
    );
    assert!(scoped.create_budget(&a, new_budget(Some(org_b.id), "planted")).await.is_err());
    assert!(scoped.active_budgets(&[("team".to_string(), team_b.id.to_string())]).await.unwrap().is_empty());
    // A team's holder can see its organization's budgets, which limit it, but not change them.
    let team_holder = s.scoped(Scope { teams: vec![team_a.id], parent_orgs: vec![org_a.id], ..Default::default() });
    assert_eq!(team_holder.get_budget(budget_a.id).await.unwrap().id, budget_a.id);
    assert!(team_holder.update_budget(&a, budget_a.id, Default::default()).await.is_err());

    // Stored secrets are readable only by the whole-instance view the gateway routes with.
    assert_eq!(s.all_team_models().await.unwrap().len(), 2);
    assert_eq!(s.enabled_sso_providers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_audit_log_can_only_be_trimmed_by_a_role_outside_row_level_security() {
    let Some(db) = TestDb::new().await else { return };
    let Ok(admin_url) = std::env::var("LV_TEST_DATABASE_URL") else { return };
    // The same database, as the superuser that made it.
    let name = db.url.rsplit('/').next().unwrap();
    let base = admin_url.rsplit_once('/').unwrap().0;
    let admin = lv_store::Store::connect(&format!("{base}/{name}"), 2).await.unwrap();
    let org = db.store.create_org(&root(), "O", vec![], json!({})).await.unwrap();
    sqlx::query("UPDATE audit_log SET at = now() - interval '100 days' WHERE object_id = $1")
        .bind(org.id.to_string())
        .execute(admin.pool())
        .await
        .unwrap();
    let count = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action <> 'audit.purge'")
            .fetch_one(admin.pool())
            .await
            .unwrap()
    };
    let before = count().await;
    assert!(before >= 1);

    // The gateway's own role is refused, and removes nothing.
    assert!(matches!(db.store.purge_audit(30).await, Err(StoreError::Invalid(_))));
    assert_eq!(count().await, before);
    // And no role can remove the last month.
    assert!(matches!(admin.purge_audit(29).await, Err(StoreError::Invalid(_))));
    assert_eq!(count().await, before);

    // Too recent to go, even for a role that could.
    assert_eq!(admin.purge_audit(200).await.unwrap(), 0);
    assert_eq!(count().await, before);
    assert_eq!(admin.purge_audit(30).await.unwrap(), before as u64);
    assert_eq!(count().await, 0);
    let (after,): (serde_json::Value,) =
        sqlx::query_as("SELECT after FROM audit_log WHERE action = 'audit.purge' ORDER BY id DESC LIMIT 1")
            .fetch_one(admin.pool())
            .await
            .unwrap();
    assert_eq!(after["removed"], before);
    assert_eq!(after["older_than_days"], 30);
}

#[tokio::test]
async fn reports_are_read_from_the_replica_and_lookups_from_the_primary() {
    let (Some(primary), Some(replica)) = (TestDb::new().await, TestDb::new().await) else {
        return;
    };
    let config: lv_config::DatabaseConfig = serde_json::from_value(json!({
        "url": primary.url,
        "read_url": replica.url,
        "max_connections": 3,
        "min_connections": 1,
        "idle_timeout_secs": 0,
    }))
    .unwrap();
    let store = lv_store::Store::connect_configured(&config, None, None).await.unwrap().system();
    assert!(store.has_read_replica());
    let id = Uuid::now_v7();
    let event = lv_store::UsageEvent {
        request_id: id,
        started_at: Utc::now(),
        ended_at: Utc::now(),
        call_type: "chat".into(),
        status: "success".into(),
        http_status: 200,
        model_group: Some("gpt".into()),
        ..Default::default()
    };
    assert_eq!(store.record_usage(&[event]).await.unwrap(), 1);

    let all = Visibility { all: true, ..Default::default() };
    let filter = lv_store::RequestFilter { from: Some(Utc::now() - Duration::hours(1)), ..Default::default() };
    // The replica here is another database, which has not been sent the request: so a search that
    // finds nothing was read from it.
    let (found, _) = store.list_requests(&all, &filter, None, 10).await.unwrap();
    assert!(found.is_empty(), "the request log is searched on the replica");
    assert_eq!(store.get_request(&all, id).await.unwrap().request_id, id, "one request is read from the primary");

    let alone: lv_config::DatabaseConfig = serde_json::from_value(json!({"url": primary.url})).unwrap();
    let store = lv_store::Store::connect_configured(&alone, None, None).await.unwrap().system();
    assert!(!store.has_read_replica());
    let (found, _) = store.list_requests(&all, &filter, None, 10).await.unwrap();
    assert_eq!(found.len(), 1, "without a replica, from the primary");
}

#[tokio::test]
async fn instances_starting_together_apply_each_migration_once() {
    use sqlx::Connection;
    let Ok(base) = std::env::var("LV_TEST_DATABASE_URL") else {
        return;
    };
    // An empty database, named so that `make test-db-clean` removes it if this test is stopped.
    let name = format!("lv_t_{}", Uuid::new_v4().simple());
    let mut admin = sqlx::PgConnection::connect(&base).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut admin).await.unwrap();
    let url = match base.rsplit_once('/') {
        Some((server, _)) => format!("{server}/{name}"),
        None => panic!("LV_TEST_DATABASE_URL names no database"),
    };
    let files = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap().count();
    let fresh = lv_store::Store::connect(&url, 1).await.unwrap();
    assert_eq!(fresh.pending_migrations().await.unwrap(), files, "an empty database needs them all");
    drop(fresh);
    let runs: Vec<_> = (0..4)
        .map(|_| {
            let url = url.clone();
            tokio::spawn(async move { lv_store::Store::connect(&url, 2).await.unwrap().migrate().await })
        })
        .collect();
    for run in runs {
        run.await.unwrap().unwrap();
    }
    let store = lv_store::Store::connect(&url, 1).await.unwrap();
    let mut conn = sqlx::PgConnection::connect(&url).await.unwrap();
    let (applied, distinct): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(DISTINCT version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(store.pending_migrations().await.unwrap(), 0, "none left");
    let files = files as i64;
    assert_eq!((applied, distinct), (files, files), "every migration applied, and each once");
    store.migrate().await.unwrap();
    drop((store, conn));
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)")).execute(&mut admin).await.unwrap();
}
