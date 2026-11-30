//! Hilfen für die Integrationstests gegen eine echte PostgreSQL-Datenbank (ANF-030 AK-32 bis AK-34).
//!
//! Die Tests laufen nur, wenn `TEST_DATABASE_URL` gesetzt ist, z. B.
//! `TEST_DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres cargo test --features ssr`.
//! Der Benutzer muss Datenbanken und Rollen anlegen dürfen. **Nur gegen eine Test-Instanz verwenden:**
//! Der Test der Mandanten-Einrichtung setzt das Passwort der Rolle `uniqwork_erp` neu.
//! Ohne die Variable werden die Tests übersprungen und `cargo test` bleibt grün (AK-33).

#![allow(dead_code)]

use std::{
    str::FromStr,
    sync::atomic::{AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use sqlx::{
    AssertSqlSafe, ConnectOptions, Connection, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

/// Umgebungsvariable mit der Verbindung zur Test-Instanz.
pub const TEST_DATABASE_URL: &str = "TEST_DATABASE_URL";

/// Verbindung zur Test-Instanz; `None` (mit Hinweis), wenn `TEST_DATABASE_URL` fehlt.
pub fn admin_options() -> Option<PgConnectOptions> {
    let url = std::env::var(TEST_DATABASE_URL)
        .ok()
        .filter(|u| !u.trim().is_empty());
    match url {
        Some(url) => Some(
            PgConnectOptions::from_str(&url)
                .expect("TEST_DATABASE_URL ist ungültig")
                .disable_statement_logging(),
        ),
        None => {
            eprintln!("{TEST_DATABASE_URL} fehlt: Datenbanktest übersprungen");
            None
        }
    }
}

/// Eindeutige Zahl je Aufruf (Zeit, Prozess, Zähler) für Namen von Test-Datenbanken.
pub fn unique_number() -> u64 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let n = u64::from(COUNTER.fetch_add(1, Ordering::Relaxed));
    (nanos ^ (u64::from(std::process::id()) << 20)).wrapping_add(n) % 1_000_000_000_000
}

/// Eine leere Test-Datenbank; wird mit `drop` am Ende des Tests gelöscht.
pub struct TestDb {
    pub name: String,
    pub pool: PgPool,
    pub admin: PgConnectOptions,
}

impl TestDb {
    /// Neue leere Datenbank `uq_test_<Zahl>` anlegen.
    pub async fn empty(admin: &PgConnectOptions) -> Self {
        Self::named(admin, &format!("uq_test_{}", unique_number())).await
    }

    /// Neue leere Datenbank mit festem Namen (nur Kleinbuchstaben, Ziffern, `_`).
    pub async fn named(admin: &PgConnectOptions, name: &str) -> Self {
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
        let mut conn = PgConnection::connect_with(admin)
            .await
            .expect("Test-Instanz nicht erreichbar");
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut conn)
            .await
            .expect("Test-Datenbank anlegen");
        conn.close().await.ok();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(admin.clone().database(name))
            .await
            .expect("Verbindung zur Test-Datenbank");
        Self {
            name: name.to_string(),
            pool,
            admin: admin.clone(),
        }
    }

    /// Neue Datenbank mit allen ERP-Migrationen aus `migrations/` (wie eine Mandanten-Datenbank).
    pub async fn erp(admin: &PgConnectOptions) -> Self {
        let db = Self::empty(admin).await;
        uniqwork::db::ERP_MIGRATIONS
            .run(&db.pool)
            .await
            .expect("ERP-Migrationen");
        db
    }

    /// Neue Datenbank mit den Migrationen der Portal-Datenbank.
    pub async fn portal(admin: &PgConnectOptions) -> Self {
        let db = Self::empty(admin).await;
        uniqwork::db::PORTAL_MIGRATIONS
            .run(&db.pool)
            .await
            .expect("Portal-Migrationen");
        db
    }

    /// Datenbank löschen.
    pub async fn drop(self) {
        self.pool.close().await;
        drop_database(&self.admin, &self.name).await;
    }
}

/// Datenbank löschen, auch wenn noch Verbindungen offen sind.
pub async fn drop_database(admin: &PgConnectOptions, name: &str) {
    let mut conn = PgConnection::connect_with(admin)
        .await
        .expect("Test-Instanz");
    sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
    )))
    .execute(&mut conn)
    .await
    .expect("Test-Datenbank löschen");
    conn.close().await.ok();
}

/// SQLSTATE eines Datenbankfehlers (z. B. `23503` Fremdschlüssel).
pub fn sql_state(e: &sqlx::Error) -> Option<String> {
    e.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.to_string())
}
