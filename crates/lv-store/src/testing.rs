//! Throwaway databases for tests. Each [`TestDb`] creates a fresh database (migrated) on the
//! server named by `LV_TEST_DATABASE_URL`; tests skip themselves when it is unset.

use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::Store;

pub struct TestDb {
    /// Whole-instance access, for arranging a test.
    pub store: Store,
    /// With no scope set, for testing that this fails closed.
    pub raw: Store,
    pub url: String,
}

/// An ordinary role: superusers skip row-level security, which would hide policy mistakes.
const TEST_ROLE: &str = "lv_test_app";

impl TestDb {
    /// `None` (and the test should return) when `LV_TEST_DATABASE_URL` is not set. The database
    /// is owned by, and used through, an unprivileged role, as in production.
    pub async fn new() -> Option<Self> {
        let base = std::env::var("LV_TEST_DATABASE_URL").ok()?;
        let name = format!("lv_t_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&base).await.expect("connect to LV_TEST_DATABASE_URL");
        sqlx::query("SELECT pg_advisory_lock(727001)").execute(&mut admin).await.expect("lock");
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
            .bind(TEST_ROLE)
            .fetch_one(&mut admin)
            .await
            .expect("look up test role");
        if !exists {
            sqlx::query(&format!("CREATE ROLE {TEST_ROLE} LOGIN PASSWORD '{TEST_ROLE}' NOSUPERUSER NOBYPASSRLS"))
                .execute(&mut admin)
                .await
                .expect("create test role");
        }
        sqlx::query("SELECT pg_advisory_unlock(727001)").execute(&mut admin).await.expect("unlock");
        sqlx::query(&format!("CREATE DATABASE {name} OWNER {TEST_ROLE}"))
            .execute(&mut admin)
            .await
            .expect("create test database");
        let (scheme, rest) = base.split_once("://").expect("LV_TEST_DATABASE_URL must be a URL");
        let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
        let (server, _db) = host.rsplit_once('/').expect("LV_TEST_DATABASE_URL must name a database");
        let url = format!("{scheme}://{TEST_ROLE}:{TEST_ROLE}@{server}/{name}");
        // pgvector, where the server has it, enabled by an administrator as an operator would: the
        // application's role cannot enable it.
        let admin_url =
            format!("{}/{name}", base.rsplit_once('/').expect("LV_TEST_DATABASE_URL must name a database").0);
        let mut in_db = PgConnection::connect(&admin_url).await.expect("connect to the test database as administrator");
        sqlx::query(
            "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector') THEN \
             CREATE EXTENSION IF NOT EXISTS vector; END IF; END $$",
        )
        .execute(&mut in_db)
        .await
        .expect("enable pgvector");
        in_db.close().await.ok();
        let store = Store::connect(&url, 5).await.expect("connect to test database");
        store.migrate().await.expect("migrate test database");
        assert!(store.rls_enforced().await.unwrap(), "the test role must be subject to row-level security");
        Some(Self { store: store.system(), raw: store, url })
    }
}
