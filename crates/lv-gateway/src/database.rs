//! Connecting to PostgreSQL as `database` says, signing in to Amazon RDS with IAM tokens when
//! `database.aws_iam` is set, and renewing them before they expire.

use std::time::Duration;

use lv_config::DatabaseConfig;
use lv_secrets::RdsIam;
use lv_store::Store;

/// Tokens are good for fifteen minutes; new ones are made well before then.
const RENEW_EVERY: Duration = Duration::from_secs(10 * 60);

/// Makes the tokens for the primary and the replica, which are different servers.
struct Tokens {
    primary: RdsIam,
    read: Option<RdsIam>,
}

impl Tokens {
    fn new(db: &DatabaseConfig) -> Result<Option<Self>, String> {
        let Some(iam) = &db.aws_iam else {
            return Ok(None);
        };
        let primary = RdsIam::new(iam, &db.url).map_err(|e| format!("database.aws_iam: {e}"))?;
        let read = match &db.read_url {
            Some(url) => Some(RdsIam::new(iam, url).map_err(|e| format!("database.aws_iam, for read_url: {e}"))?),
            None => None,
        };
        Ok(Some(Self { primary, read }))
    }

    async fn make(&self) -> Result<(String, Option<String>), String> {
        let primary = self.primary.token().await?;
        let read = match &self.read {
            Some(r) => Some(r.token().await?),
            None => None,
        };
        Ok((primary, read))
    }
}

/// Connects, and with IAM sign-in keeps renewing the tokens for as long as the process runs.
pub async fn connect(db: &DatabaseConfig) -> Result<Store, String> {
    let tokens = Tokens::new(db)?;
    let (primary, read) = match &tokens {
        Some(t) => {
            let (p, r) = t.make().await.map_err(|e| format!("cannot make an IAM token for the database: {e}"))?;
            (Some(p), r)
        }
        None => (None, None),
    };
    let store = Store::connect_configured(db, primary.as_deref(), read.as_deref())
        .await
        .map_err(|e| format!("cannot connect to the database: {e}"))?;
    if let Some(tokens) = tokens {
        let renewed = store.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(RENEW_EVERY).await;
                match tokens.make().await {
                    Ok((p, r)) => renewed.set_passwords(&p, r.as_deref()),
                    // Connections already open keep working; the next try is a few minutes away.
                    Err(e) => tracing::error!(error = %e, "cannot renew the database's IAM token"),
                }
            }
        });
    }
    Ok(store)
}
