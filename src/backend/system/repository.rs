//! SQL-Zugriffe für den Systemzustand (nur Server).

use sqlx::PgPool;

/// Versionstext des Datenbankservers.
pub async fn database_version(pool: &PgPool) -> Result<String, sqlx::Error> {
    let (version,): (String,) = sqlx::query_as("SELECT version()").fetch_one(pool).await?;
    Ok(version)
}

/// Antwortet die Datenbank? (`SELECT 1`, Zustandsprüfung ANF-030 AK-5)
pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(pool).await?;
    Ok(())
}
