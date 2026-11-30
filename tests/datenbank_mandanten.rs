//! Integrationstest der Mandanten-Einrichtung und des Serverstarts (ANF-030 AK-34, AK-8, AK-16 bis AK-19).
//!
//! Läuft nur mit `TEST_DATABASE_URL` gegen eine **Test-Instanz**: Der Test setzt das Passwort der Rolle
//! `uniqwork_erp` (aus `ERP_ROLLE_PASSWORT` oder zufällig).

#![cfg(feature = "ssr")]

mod common;

use common::{TestDb, sql_state};
use sqlx::{AssertSqlSafe, PgPool};
use uniqwork::{
    backend::{
        auth::session::new_token,
        portal::{
            model::{STATUS_CREATING, STATUS_FAILED, STATUS_LOCKED, STATUS_READY},
            provision::{self, Owner},
            repository as portal_repo,
        },
        users::repository as users,
    },
    db::{ERP_ROLE, TenantPools},
    operations::settings::{PoolSettings, erp_role_password},
};

const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// Neuer Zugang und Mandant mit Status `status` im Verzeichnis; liefert Kennung und Datenbankname.
async fn tenant(portal: &PgPool, status: &str) -> (i64, String) {
    let owner: i64 = sqlx::query_scalar(
        "INSERT INTO portal_benutzer (vorname, nachname, email, passwort_hash) \
         VALUES ('Test', 'Person', $1, 'x') RETURNING id",
    )
    .bind(format!("test{}@example.org", common::unique_number()))
    .fetch_one(portal)
    .await
    .unwrap();
    sqlx::query_as(
        "INSERT INTO mandant (besitzer_id, status) VALUES ($1, $2) RETURNING id, datenbankname",
    )
    .bind(owner)
    .bind(status)
    .fetch_one(portal)
    .await
    .unwrap()
}

async fn status_of(portal: &PgPool, id: i64) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, fehlermeldung FROM mandant WHERE id = $1")
        .bind(id)
        .fetch_one(portal)
        .await
        .unwrap()
}

#[tokio::test]
async fn tenant_setup_rights_and_startup() {
    let Some(admin) = common::admin_options() else {
        return;
    };
    let portal = TestDb::portal(&admin).await;
    // Eindeutige Datenbanknamen für diesen Lauf (uq_m_ + Ziffern aus der Kennung)
    let start = 100_000_000 + common::unique_number() % 800_000_000;
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE mandant ALTER COLUMN id RESTART WITH {start}"
    )))
    .execute(&portal.pool)
    .await
    .unwrap();

    let password = erp_role_password().unwrap().unwrap_or_else(new_token);
    portal_repo::ensure_erp_role(&portal.pool, ERP_ROLE, &password)
        .await
        .expect("ERP-Rolle einrichten");
    let tenants = TenantPools::new(
        admin.clone(),
        admin.clone().username(ERP_ROLE).password(&password),
        PoolSettings::default(),
    );

    // --- AK-34: Datenbank anlegen, migrieren, Rechte, erster Benutzer
    let (id, database) = tenant(&portal.pool, STATUS_CREATING).await;
    let owner = Owner {
        portal_id: 4711,
        vorname: "Anna".into(),
        nachname: "Muster".into(),
        email: "anna@example.org".into(),
    };
    provision::create(
        portal.pool.clone(),
        tenants.clone(),
        database.clone(),
        owner,
    )
    .await
    .expect("Mandanten-Datenbank erstellen");
    portal_repo::set_status(&portal.pool, id, STATUS_READY)
        .await
        .unwrap();

    let erp = tenants.pool(&database);
    assert_eq!(
        users::id_for_portal_user(&erp, 4711)
            .await
            .unwrap()
            .is_some(),
        true,
        "erster Benutzer angelegt"
    );
    // Daten lesen und schreiben: erlaubt
    let n: i64 = sqlx::query_scalar(
        "INSERT INTO adresse (typ, firmenname) VALUES ('firma', 'Test AG') RETURNING id",
    )
    .fetch_one(&erp)
    .await
    .expect("ERP-Rolle darf schreiben");
    assert!(n > 0);
    // Tabellen anlegen, TRUNCATE, Migrationsliste: verboten
    let err = sqlx::query("CREATE TABLE verboten (id int)")
        .execute(&erp)
        .await
        .unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(INSUFFICIENT_PRIVILEGE));
    let err = sqlx::query("TRUNCATE adresse CASCADE")
        .execute(&erp)
        .await
        .unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(INSUFFICIENT_PRIVILEGE));
    let err = sqlx::query("SELECT count(*) FROM _sqlx_migrations")
        .execute(&erp)
        .await
        .unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(INSUFFICIENT_PRIVILEGE));
    // AK-29: Zeitlimit für SQL-Befehle der ERP-Rolle
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&erp)
        .await
        .unwrap();
    assert_eq!(timeout, "15s");

    // --- AK-17: Migration schlägt fehl (Datenbank fehlt) → nur dieser Mandant wird gesperrt
    let (broken, broken_db) = tenant(&portal.pool, STATUS_READY).await;
    provision::startup(&portal.pool, &tenants, 2)
        .await
        .expect("Start trotz fehlerhaftem Mandanten");
    let (status, message) = status_of(&portal.pool, broken).await;
    assert_eq!(status, STATUS_LOCKED);
    assert!(message.is_some_and(|m| !m.is_empty()));
    assert_eq!(status_of(&portal.pool, id).await.0, STATUS_READY);

    // --- AK-18: Fehler behoben (leere Datenbank vorhanden) → beim nächsten Start wieder bereit
    let fixed = TestDb::named(&admin, &broken_db).await;
    fixed.pool.close().await;
    // AK-19: zwei Server starten gleichzeitig; jede Datenbank wird trotzdem nur einmal migriert
    let (a, b) = tokio::join!(
        provision::startup(&portal.pool, &tenants, 2),
        provision::startup(&portal.pool, &tenants, 2)
    );
    a.expect("erster Start");
    b.expect("zweiter Start");
    let (status, message) = status_of(&portal.pool, broken).await;
    assert_eq!(status, STATUS_READY);
    assert_eq!(message, None);

    // --- AK-8: Erstellung läuft auf einem anderen Server (Sperre gehalten) → nicht aufräumen
    let (creating, creating_db) = tenant(&portal.pool, STATUS_CREATING).await;
    let mut other_server = portal.pool.acquire().await.unwrap();
    portal_repo::lock_creation(&mut other_server, &creating_db)
        .await
        .unwrap();
    provision::startup(&portal.pool, &tenants, 2).await.unwrap();
    assert_eq!(status_of(&portal.pool, creating).await.0, STATUS_CREATING);
    // Server, der die Erstellung hielt, ist weg → Erstellung gilt als abgebrochen
    portal_repo::unlock_creation(&mut other_server, &creating_db)
        .await
        .unwrap();
    drop(other_server);
    provision::startup(&portal.pool, &tenants, 2).await.unwrap();
    assert_eq!(status_of(&portal.pool, creating).await.0, STATUS_FAILED);

    // Aufräumen
    tenants.close_all().await;
    for name in [&database, &broken_db, &creating_db] {
        common::drop_database(&admin, name).await;
    }
    portal.drop().await;
}
