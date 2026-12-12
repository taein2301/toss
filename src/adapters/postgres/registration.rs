use super::migrate;
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection};

/// Look up the account to select before requesting the authenticated broker identity.
pub(crate) async fn selected_account(config: &Config) -> Result<Option<String>> {
    let mut db = migrate(&config.storage).await?;
    let history: Vec<(String, bool)> = sqlx::query_as(
        "SELECT account_scope, registered FROM broker_account_registration ORDER BY registered DESC",
    )
    .fetch_all(&mut db)
    .await?;
    let explicit = config.broker.selected_account();
    let prefix = format!("{}:{}:", config.broker.adapter, config.broker.environment);
    if let Some((scope, true)) = history.first() {
        let registered = scope
            .strip_prefix(&prefix)
            .context("registered account belongs to another broker or environment")?;
        ensure!(
            explicit.is_none_or(|key| key == registered),
            "configured account differs from the registered account"
        );
        return Ok(Some(registered.to_owned()));
    }
    if !history.is_empty() {
        let key = explicit
            .context("multiple historical accounts: select one using broker.account_key")?;
        ensure!(
            history
                .iter()
                .any(|(scope, _)| scope.strip_prefix(&prefix) == Some(key)),
            "selected account has no history in this schema"
        );
    }
    Ok(explicit.map(str::to_owned))
}

/// Serialize competing first starts, including starts authenticated to different accounts.
pub(crate) async fn register_account(db: &mut PgConnection, scope: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("LOCK TABLE broker_account_registration IN EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let registered: Option<String> = sqlx::query_scalar(
        "SELECT account_scope FROM broker_account_registration WHERE registered",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let matches = if let Some(registered) = registered {
        registered == scope
    } else {
        let result = sqlx::query(
            "INSERT INTO broker_account_registration (account_scope, registered)
             SELECT $1, true WHERE NOT EXISTS (SELECT FROM broker_account_registration)
                OR EXISTS (SELECT FROM broker_account_registration WHERE account_scope = $1)
             ON CONFLICT (account_scope) DO UPDATE SET registered = true",
        )
        .bind(scope)
        .execute(&mut *tx)
        .await?;
        result.rows_affected() == 1
    };
    tx.commit().await?;
    ensure!(
        matches,
        "authenticated account differs from the registered account or account history"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{INTEGRATION_DATABASE_URL, Storage};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn concurrent_first_starts_register_one_owner_and_restarts_keep_it() -> Result<()> {
        let schema = format!(
            "account_registration_{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let storage = Storage::new(std::env::var(INTEGRATION_DATABASE_URL)?, schema.clone())?;
        let mut a = migrate(&storage).await?;
        let mut b = migrate(&storage).await?;
        let (first, second) = tokio::join!(
            register_account(&mut a, "broker:production:a"),
            register_account(&mut b, "broker:production:b")
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let winner = if first.is_ok() { "a" } else { "b" };
        let temp = tempfile::tempdir()?;
        let config_file = temp.path().join("config.yaml");
        let config = |selector: &str| -> Result<Config> {
            std::fs::write(
                &config_file,
                format!(
                    "trading: {{mode: live}}\nbroker: {{adapter: broker, credentials_env: {INTEGRATION_DATABASE_URL}{selector}}}\nstorage: {{dsn_env: {INTEGRATION_DATABASE_URL}, schema: {schema}}}"
                ),
            )?;
            Config::load(&config_file)
        };
        let auto = config("")?;
        assert_eq!(selected_account(&auto).await?.as_deref(), Some(winner));
        register_account(&mut b, &format!("broker:production:{winner}")).await?;
        assert!(
            selected_account(&config(", account_key: other")?)
                .await
                .is_err()
        );
        // Recreate the upgrade from a manual deployment with two historical accounts.
        sqlx::query("DROP TABLE broker_account_registration")
            .execute(&mut a)
            .await?;
        sqlx::query("INSERT INTO account_positions (account_key, symbol) VALUES ('broker:production:x','TEST'), ('broker:production:y','TEST')").execute(&mut a).await?;
        sqlx::raw_sql(include_str!(
            "../../../migrations/0009_broker_account_registration.sql"
        ))
        .execute(&mut a)
        .await?;
        assert!(selected_account(&auto).await.is_err());
        assert!(
            register_account(&mut a, "broker:production:new")
                .await
                .is_err()
        );
        assert_eq!(
            selected_account(&config(", account_key: y")?)
                .await?
                .as_deref(),
            Some("y")
        );
        register_account(&mut a, "broker:production:y").await?;
        assert_eq!(selected_account(&auto).await?.as_deref(), Some("y"));
        sqlx::query(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .execute(&mut a)
            .await?;
        Ok(())
    }
}
