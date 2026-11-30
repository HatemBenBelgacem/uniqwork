//! Vorbereitung und Aufräumen des Lasttests (ANF-030 AK-35). Läuft nur auf ausdrücklichen Aufruf (`--ignored`),
//! siehe `lasttest/lasttest.sh`.
//!
//! `lasttest_vorbereiten` legt in der Portal-Datenbank des laufenden Servers `LASTTEST_MANDANTEN` Zugänge mit je
//! einem Mandanten an (Vorgabe 10), füllt jede Mandanten-Datenbank mit 500 Adressen und 100 Projekten und
//! schreibt je Mandant ein Sitzungs-Cookie in die Datei `LASTTEST_AUSGABE`. Dafür braucht es dieselben
//! Variablen wie der Server: `DATABASE_URL` (bzw. `PORTAL_DATABASE_URL`) und `ERP_ROLLE_PASSWORT`.
//! `lasttest_aufraeumen` entfernt alle Zugänge `lasttest-…@example.org` samt ihren Datenbanken.
//!
//! **Nie gegen den Betrieb ausführen.**

#![cfg(feature = "ssr")]

mod common;

use std::str::FromStr;

use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use uniqwork::{
    backend::{
        auth::{
            repository as auth_repo,
            session::{new_token, token_hash},
        },
        portal::{
            model::STATUS_READY,
            provision::{self, Owner},
            repository as portal_repo,
        },
    },
    db::{ERP_ROLE, TenantPools, portal_url},
    operations::settings::{PoolSettings, erp_role_password},
};

const EMAIL_PREFIX: &str = "lasttest-";

async fn portal() -> (PgPool, PgConnectOptions) {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL fehlt");
    let explicit = std::env::var("PORTAL_DATABASE_URL").ok();
    let url = portal_url(explicit.as_deref(), &database_url).unwrap();
    let pool = PgPool::connect(&url).await.expect("Portal-Datenbank");
    (pool, PgConnectOptions::from_str(&url).unwrap())
}

#[tokio::test]
#[ignore = "nur für den Lasttest: lasttest/lasttest.sh"]
async fn lasttest_vorbereiten() {
    let count: usize = std::env::var("LASTTEST_MANDANTEN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let output = std::env::var("LASTTEST_AUSGABE").expect("LASTTEST_AUSGABE fehlt");
    let password = erp_role_password()
        .unwrap()
        .expect("ERP_ROLLE_PASSWORT fehlt (muss dem des laufenden Servers entsprechen)");
    let (portal, admin) = portal().await;
    let tenants = TenantPools::new(
        admin.clone(),
        admin.clone().username(ERP_ROLE).password(&password),
        PoolSettings::default(),
    );

    let mut cookies = Vec::new();
    for i in 0..count {
        let email = format!("{EMAIL_PREFIX}{i}-{}@example.org", common::unique_number());
        let owner: i64 = sqlx::query_scalar(
            "INSERT INTO portal_benutzer (vorname, nachname, email, passwort_hash) \
             VALUES ('Last', 'Test', $1, 'x') RETURNING id",
        )
        .bind(&email)
        .fetch_one(&portal)
        .await
        .unwrap();
        let (id, database): (i64, String) = sqlx::query_as(
            "INSERT INTO mandant (besitzer_id, status) VALUES ($1, 'wird_erstellt') \
             RETURNING id, datenbankname",
        )
        .bind(owner)
        .fetch_one(&portal)
        .await
        .unwrap();
        let person = Owner {
            portal_id: owner,
            vorname: "Last".into(),
            nachname: "Test".into(),
            email: email.clone(),
        };
        provision::create(portal.clone(), tenants.clone(), database.clone(), person)
            .await
            .expect("Mandanten-Datenbank erstellen");
        portal_repo::set_status(&portal, id, STATUS_READY)
            .await
            .unwrap();
        sqlx::query("UPDATE mandant SET firmenname = $2 WHERE id = $1")
            .bind(id)
            .bind(format!("Lasttest {i}"))
            .execute(&portal)
            .await
            .unwrap();

        // Testdaten in der Mandanten-Datenbank
        let mut conn = PgConnection::connect_with(&admin.clone().database(&database))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO adresse (typ, firmenname, ort) \
             SELECT 'firma', 'Firma ' || g, 'Ort ' || (g % 50) FROM generate_series(1, 500) g",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO projekt (nummer, name, status, adresse_id) \
             SELECT 'P-L-' || lpad(g::text, 4, '0'), 'Projekt ' || g, 'aktiv', \
                    (SELECT min(id) FROM adresse) + (g % 400) \
             FROM generate_series(1, 100) g",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.ok();

        // Sitzung wie nach der Anmeldung
        let token = new_token();
        let mut tx = portal.begin().await.unwrap();
        auth_repo::start_session(&mut tx, owner, &email, &token_hash(&token))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        cookies.push(format!("erp_sitzung={token}"));
        eprintln!("Mandant {database} bereit");
    }
    tenants.close_all().await;
    std::fs::write(&output, cookies.join("\n") + "\n").expect("Ausgabe schreiben");
    // Pfad der Server-Funktion „Adressliste“ (enthält eine erzeugte Prüfsumme)
    let path =
        <uniqwork::backend::addresses::server_fns::ListAddresses as server_fn::ServerFn>::PATH;
    std::fs::write(format!("{output}.pfad"), format!("{path}\n")).expect("Ausgabe schreiben");
    eprintln!("{count} Sitzungen in {output}");
}

#[tokio::test]
#[ignore = "nur für den Lasttest: lasttest/lasttest.sh"]
async fn lasttest_aufraeumen() {
    let (portal, _) = portal().await;
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT m.id, m.datenbankname FROM mandant m JOIN portal_benutzer b ON b.id = m.besitzer_id \
         WHERE b.email LIKE $1",
    )
    .bind(format!("{EMAIL_PREFIX}%"))
    .fetch_all(&portal)
    .await
    .unwrap();
    for (_, database) in &rows {
        portal_repo::drop_database(&portal, database).await.unwrap();
    }
    sqlx::query(
        "DELETE FROM mandant WHERE besitzer_id IN (SELECT id FROM portal_benutzer WHERE email LIKE $1)",
    )
    .bind(format!("{EMAIL_PREFIX}%"))
    .execute(&portal)
    .await
    .unwrap();
    sqlx::query("DELETE FROM portal_benutzer WHERE email LIKE $1")
        .bind(format!("{EMAIL_PREFIX}%"))
        .execute(&portal)
        .await
        .unwrap();
    eprintln!("{} Lasttest-Mandanten entfernt", rows.len());
}
