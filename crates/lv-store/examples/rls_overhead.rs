//! Measures what row-level security costs: `cargo run --release -p lv-store --example rls_overhead`
//! with `LV_TEST_DATABASE_URL` set. It compares the same store operations with the policies enforced
//! and with `FORCE` lifted (the owner then skips them), and each with a plain query as the baseline.

use std::time::Instant;

use lv_store::{Actor, KeyFilter, NewKeyRow, Page, Scope, Store, Visibility, keys, testing::TestDb};
use serde_json::json;
use uuid::Uuid;

const TABLES: [&str; 8] = [
    "organizations",
    "teams",
    "projects",
    "organization_members",
    "team_members",
    "role_bindings",
    "api_keys",
    "customers",
];
const ROUNDS: usize = 3000;

async fn timed(label: &str, mut op: impl AsyncFnMut()) -> f64 {
    for _ in 0..200 {
        op().await;
    }
    let started = Instant::now();
    for _ in 0..ROUNDS {
        op().await;
    }
    let micros = started.elapsed().as_secs_f64() * 1e6 / ROUNDS as f64;
    println!("  {label:<34} {micros:>9.1} us/op");
    micros
}

async fn set_force(store: &Store, on: bool) {
    let verb = if on { "FORCE" } else { "NO FORCE" };
    for t in TABLES {
        sqlx::query(&format!("ALTER TABLE {t} {verb} ROW LEVEL SECURITY")).execute(store.pool()).await.unwrap();
    }
}

#[tokio::main]
async fn main() {
    let db = TestDb::new().await.expect("set LV_TEST_DATABASE_URL");
    let s = db.store.clone();
    let a = Actor { kind: "master_key", id: "bench".into(), request_id: None, if_match: None };
    let pepper = b"bench";
    let (mut org_ids, mut team_ids, mut secret) = (vec![], vec![], String::new());
    for o in 0..50 {
        let org = s.create_org(&a, &format!("org-{o}"), vec![], json!({})).await.unwrap();
        org_ids.push(org.id);
        for t in 0..10 {
            let team = s.create_team(&a, Some(org.id), &format!("team-{t}"), vec![], json!({})).await.unwrap();
            team_ids.push(team.id);
            for _ in 0..4 {
                let k = keys::generate();
                let row = NewKeyRow {
                    key_hash: keys::hash(pepper, &k.plaintext),
                    key_prefix: k.display_prefix.clone(),
                    key_last4: k.last4.clone(),
                    name: None,
                    user_id: None,
                    team_id: Some(team.id),
                    project_id: None,
                    organization_id: Some(org.id),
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
                s.create_key(&a, row).await.unwrap();
                secret = k.plaintext;
            }
        }
    }
    sqlx::query("ANALYZE").execute(s.pool()).await.unwrap();
    let hash = keys::hash(pepper, &secret);
    let (org, team): (Uuid, Uuid) = (org_ids[0], team_ids[0]);
    let scoped = s.scoped(Scope { orgs: vec![org], ..Default::default() });
    let view = Visibility { org_ids: vec![org], ..Default::default() };

    let baseline = timed("plain SELECT 1 (no transaction)", async || s.ping().await.unwrap()).await;
    println!("  one round trip is about {baseline:.0} us; each transaction adds several\n");

    // Alternating, so warm-up and drift do not favour either side.
    let mut results: Vec<(bool, f64, f64, f64)> = vec![];
    for force in [false, true, true, false, false, true, true, false] {
        set_force(&s, force).await;
        println!("{}:", if force { "policies enforced" } else { "policies lifted" });
        let auth = timed("key lookup (data plane, cache miss)", async || {
            s.find_key_for_auth(&hash).await.unwrap().unwrap();
        })
        .await;
        let get = timed("get a team, scoped", async || {
            scoped.get_team(team).await.unwrap();
        })
        .await;
        let list = timed("list 40 keys, scoped", async || {
            scoped.list_keys(&view, &KeyFilter::default(), Page::new(None, Some(50))).await.unwrap();
        })
        .await;
        results.push((force, auth, get, list));
    }
    set_force(&s, true).await;
    let mean = |force: bool, pick: fn(&(bool, f64, f64, f64)) -> f64| {
        let v: Vec<f64> = results.iter().filter(|r| r.0 == force).map(pick).collect();
        v.iter().sum::<f64>() / v.len() as f64
    };
    println!("\ncost of the policies (mean of 4 runs each):");
    for (name, pick) in [
        ("key lookup", (|r| r.1) as fn(&(bool, f64, f64, f64)) -> f64),
        ("get a team", |r| r.2),
        ("list 40 keys", |r| r.3),
    ] {
        let (on, off) = (mean(true, pick), mean(false, pick));
        println!("  {name:<14} {off:>8.1} -> {on:>8.1} us  ({:+.1} us, {:+.1}%)", on - off, (on - off) / off * 100.0);
    }
}
