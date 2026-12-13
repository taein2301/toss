mod journal;
pub(crate) mod registration;
pub(crate) use journal::{Claim, Journal};

use crate::config::Storage;
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection};
use std::time::Duration;
use tokio::time::timeout;

const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct AccountLock {
    session: Option<PgConnection>,
    keys: Vec<i64>,
    pub pid: i32,
}

impl AccountLock {
    pub async fn acquire(storage: &Storage, scope: &str) -> Result<Self> {
        timeout(LOCK_TIMEOUT, async {
            let mut session = PgConnection::connect_with(&storage.connection_options()?)
                .await
                .context("cannot connect to PostgreSQL for account lock")?;
            let mut keys = Vec::with_capacity(2);
            for identity in [format!("jatt-runtime:live:{scope}"), format!("runtime:live:{scope}")] {
                let (key, acquired): (i64, bool) = sqlx::query_as(
                    "SELECT k, pg_try_advisory_lock(k) FROM (SELECT hashtextextended($1, 0) AS k) AS owner"
                ).bind(identity).fetch_one(&mut session).await?;
                ensure!(acquired, "another runtime owns this broker account");
                keys.push(key);
            }
            let pid = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut session).await?;
            Ok(Self {session: Some(session), keys, pid})
        })
        .await
        .context("account lock timed out")?
    }

    pub async fn check(&mut self) -> Result<()> {
        let session = self.session.as_mut().context("account lock was lost")?;
        // pg_locks splits the signed 64-bit advisory key into two unsigned OIDs.
        let query = sqlx::query_scalar::<_, bool>(
            "SELECT pg_backend_pid() = $1 AND NOT EXISTS (
                SELECT FROM unnest($2::bigint[]) AS required(k) WHERE NOT EXISTS (
                SELECT 1 FROM pg_catalog.pg_locks WHERE pid = $1 AND locktype = 'advisory'
                AND granted AND mode = 'ExclusiveLock' AND objsubid = 1
                AND classid::bigint = ((k >> 32) & 4294967295)
                AND objid::bigint = (k & 4294967295)))",
        );
        if matches!(
            timeout(
                LOCK_TIMEOUT,
                query.bind(self.pid).bind(&self.keys).fetch_one(session)
            )
            .await,
            Ok(Ok(true))
        ) {
            return Ok(());
        }
        self.session.take();
        anyhow::bail!("account lock was lost");
    }

    pub async fn release(mut self) -> Result<()> {
        if let Some(mut session) = self.session.take() {
            for key in self.keys {
                let released = timeout(
                    LOCK_TIMEOUT,
                    sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                        .bind(key)
                        .fetch_one(&mut session),
                )
                .await
                .context("releasing account lock timed out")??;
                ensure!(released, "account lock was lost before shutdown");
            }
            timeout(LOCK_TIMEOUT, session.close())
                .await
                .context("closing account lock timed out")??;
        }
        Ok(())
    }
}

async fn migrate(storage: &Storage) -> Result<PgConnection> {
    let mut db = PgConnection::connect_with(&storage.connection_options()?)
        .await
        .context("cannot connect to the order database")?;
    initialize_schema(&mut db, storage).await?;
    Ok(db)
}

pub async fn initialize_schema(db: &mut PgConnection, storage: &Storage) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('order-schema:' || $1, 0))")
        .bind(storage.schema())
        .execute(&mut *tx)
        .await?;
    // Storage validates the identifier, including PostgreSQL's 63-byte limit.
    let schema = storage.schema();
    sqlx::query(&format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\""))
        .execute(&mut *tx)
        .await?;
    sqlx::query(&format!("SET search_path TO \"{schema}\""))
        .execute(&mut *tx)
        .await?;
    let compatible: bool = sqlx::query_scalar(
        "SELECT current_schema()::text = $1 AND (to_regclass('_sqlx_migrations') IS NOT NULL
         OR NOT EXISTS (SELECT 1 FROM pg_class WHERE relnamespace = current_schema()::regnamespace))")
        .bind(schema).fetch_one(&mut *tx).await?;
    ensure!(
        compatible,
        "expected an empty or previously migrated order schema"
    );
    // An upgrade must not initialize an empty journal alongside its pre-rename ledger.
    let old_journal: bool = sqlx::query_scalar(
        "SELECT to_regclass('order_intents') IS NULL AND EXISTS (
           SELECT FROM pg_namespace n JOIN pg_class c ON c.relnamespace = n.oid
           WHERE n.nspname::text IN ($1 || '_prod', 'jatt_' || $1 || '_prod') AND c.relname = 'order_intents'
             AND c.relkind = 'r')",
    )
    .bind(schema)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        !old_journal,
        "existing order journal in {schema}_prod or jatt_{schema}_prod; migrate it before starting with schema {schema}"
    );
    tx.commit().await?;
    sqlx::migrate!()
        .run(&mut *db)
        .await
        .context("order schema migration failed")?;
    Ok(())
}
