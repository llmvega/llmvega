//! The dashboard's name, logo and colour for this instance.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::{Actor, Result, Store};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct StoredBranding {
    pub settings: Value,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

impl Store {
    pub async fn branding(&self) -> Result<Option<StoredBranding>> {
        let mut tx = self.begin().await?;
        let row = sqlx::query_as("SELECT settings, updated_by, updated_at FROM branding WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Replaces the branding. The audit log keeps whether there is a logo, not the logo itself.
    pub async fn put_branding(
        &self,
        actor: &Actor,
        settings: &Value,
        before: Option<Value>,
        after: Value,
    ) -> Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query(
            "INSERT INTO branding (id, settings, updated_by) VALUES (1, $1, $2) \
             ON CONFLICT (id) DO UPDATE SET settings = EXCLUDED.settings, updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(settings)
        .bind(format!("{}:{}", actor.kind, actor.id))
        .execute(&mut *tx)
        .await?;
        Self::audit(&mut tx, actor, "branding.put", ("branding", "instance".into()), (None, None), before, Some(after))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Goes back to the default look. Answers whether there was branding to remove.
    pub async fn delete_branding(&self, actor: &Actor, before: Value) -> Result<bool> {
        let mut tx = self.begin().await?;
        let gone = sqlx::query("DELETE FROM branding WHERE id = 1").execute(&mut *tx).await?.rows_affected() > 0;
        if gone {
            Self::audit(
                &mut tx,
                actor,
                "branding.delete",
                ("branding", "instance".into()),
                (None, None),
                Some(before),
                None,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(gone)
    }
}
