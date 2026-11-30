//! Integrationstests der Module gegen eine echte Mandanten-Datenbank (ANF-030 AK-32).
//!
//! Je Modul: Liste lesen, Anlegen, Löschen mit Fremdschlüssel-Fehler (`23503`).
//! Jeder Test arbeitet in einer eigenen, frisch migrierten Datenbank. Ohne `TEST_DATABASE_URL`
//! werden die Tests übersprungen (siehe `common`).

#![cfg(feature = "ssr")]

mod common;

use common::{TestDb, sql_state};
use sqlx::PgPool;
use uniqwork::backend::{
    addresses::{model::AddressInput, repository as addresses},
    finance::accounts::{model::AccountInput, repository as accounts},
    projects::{
        model::{ElementInput, Level},
        repository as projects,
    },
    purchase_orders::{model::OrderInput, repository as orders},
    tasks::{model::StandaloneTaskInput, repository as tasks},
    users::{model::UserInput, repository as users},
};

const FK_VIOLATION: &str = "23503";

async fn company(pool: &PgPool, name: &str) -> i64 {
    let input = AddressInput {
        typ: "firma".into(),
        firmenname: name.into(),
        ort: "Winterthur".into(),
        ..Default::default()
    };
    addresses::insert(pool, &input)
        .await
        .expect("Adresse anlegen")
}

async fn person(pool: &PgPool, vorname: &str, nachname: &str) -> i64 {
    let input = AddressInput {
        typ: "person".into(),
        vorname: vorname.into(),
        nachname: nachname.into(),
        ..Default::default()
    };
    addresses::insert(pool, &input)
        .await
        .expect("Person anlegen")
}

async fn project(
    pool: &PgPool,
    name: &str,
    customer: Option<i64>,
    responsible: Option<i64>,
) -> i64 {
    let input = ElementInput {
        name: name.into(),
        adresse_id: customer.map(|id| id.to_string()).unwrap_or_default(),
        benutzer_id: responsible.map(|id| id.to_string()).unwrap_or_default(),
        ..ElementInput::new_default(Level::Project)
    };
    let mut conn = pool.acquire().await.unwrap();
    projects::insert_element(&mut conn, Level::Project, None, &input)
        .await
        .expect("Projekt anlegen")
}

async fn user(pool: &PgPool, benutzername: &str, adresse_id: i64) -> i64 {
    let input = UserInput {
        benutzername: benutzername.into(),
        adresse_id: adresse_id.to_string(),
        status: "aktiv".into(),
    };
    users::insert(pool, &input).await.expect("Benutzer anlegen")
}

#[tokio::test]
async fn addresses_list_create_delete() {
    let Some(admin) = common::admin_options() else {
        return;
    };
    let db = TestDb::erp(&admin).await;
    let pool = &db.pool;

    let a = company(pool, "Alpha AG").await;
    let b = company(pool, "Beta GmbH").await;
    let pattern = uniqwork::db::like_pattern("alpha");
    assert_eq!(addresses::count(pool, "alpha", &pattern).await.unwrap(), 1);
    let rows = addresses::list_page(pool, "", "%%", "nummer", false, 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(addresses::find(pool, a).await.unwrap().is_some());

    // Verwendet als Kunde eines Projekts: Löschen verhindert
    project(pool, "Festival", Some(a), None).await;
    let err = addresses::delete(pool, a).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));
    // Unbenutzt: Löschen erlaubt
    assert!(addresses::delete(pool, b).await.unwrap().is_some());

    db.drop().await;
}

#[tokio::test]
async fn projects_and_purchase_orders() {
    let Some(admin) = common::admin_options() else {
        return;
    };
    let db = TestDb::erp(&admin).await;
    let pool = &db.pool;

    let supplier = company(pool, "Lieferant AG").await;
    let p = project(pool, "Stadtfest", None, None).await;
    let rows = projects::list_projects_page(pool, "", "%%", "", "nummer", true, 10, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Stadtfest");
    assert!(projects::load_tree(pool, p).await.unwrap().is_some());

    let input = OrderInput {
        adresse_id: supplier.to_string(),
        projekt_id: p.to_string(),
        ..OrderInput::new_default()
    };
    let mut conn = pool.acquire().await.unwrap();
    let order = orders::insert_order(&mut conn, &input, None)
        .await
        .expect("Einkaufsauftrag anlegen");
    drop(conn);
    let list = orders::list_orders_page(pool, "", "%%", "alle", "nummer", true, 10, 0)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(orders::list_by_project(pool, p).await.unwrap().len(), 1);

    // Projekt mit Einkaufsauftrag: Löschen verhindert
    let err = projects::delete_project(pool, p).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));
    // Lieferant mit Einkaufsauftrag: Löschen verhindert
    let err = addresses::delete(pool, supplier).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));

    let mut conn = pool.acquire().await.unwrap();
    orders::delete_order(&mut conn, order).await.unwrap();
    drop(conn);
    assert!(projects::delete_project(pool, p).await.unwrap().is_some());

    db.drop().await;
}

#[tokio::test]
async fn users_and_tasks() {
    let Some(admin) = common::admin_options() else {
        return;
    };
    let db = TestDb::erp(&admin).await;
    let pool = &db.pool;

    let addr = person(pool, "Anna", "Muster").await;
    let u = user(pool, "anna", addr).await;
    let rows = users::list(pool, "", "%%", "", "benutzername", false)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].benutzername, "anna");

    let task = StandaloneTaskInput {
        name: "Bühne prüfen".into(),
        beschreibung: String::new(),
        benutzer_id: u.to_string(),
    };
    let t = tasks::insert_standalone(pool, &task)
        .await
        .expect("Aufgabe anlegen");
    let mine = tasks::list_for_user(pool, u, "", "", "", "%%")
        .await
        .unwrap();
    assert_eq!(mine.len(), 1);

    // Benutzer mit Aufgabe bzw. als Verantwortlicher eines Projekts: Löschen verhindert
    let err = users::delete(pool, u).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));
    tasks::delete_standalone(pool, t).await.unwrap();
    let p = project(pool, "Messe", None, Some(u)).await;
    let err = users::delete(pool, u).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));
    projects::delete_project(pool, p).await.unwrap();
    assert!(users::delete(pool, u).await.unwrap().is_some());

    db.drop().await;
}

#[tokio::test]
async fn accounts_list_create_delete() {
    let Some(admin) = common::admin_options() else {
        return;
    };
    let db = TestDb::erp(&admin).await;
    let pool = &db.pool;

    let before = accounts::count(pool).await.unwrap();
    let input = AccountInput {
        nummer: "1099".into(),
        bezeichnung: "Testkonto".into(),
        kontoart: "aktiv".into(),
        aktiv: "1".into(),
        ..Default::default()
    };
    let k = accounts::insert(pool, &input).await.expect("Konto anlegen");
    assert_eq!(accounts::count(pool).await.unwrap(), before + 1);
    let list = accounts::list(pool, "1099", &uniqwork::db::like_pattern("1099"), "", true)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert!(accounts::number_taken(pool, "1099", None).await.unwrap());

    // Als MWST-Konto verwendet: Löschen verhindert
    sqlx::query(
        "INSERT INTO mwst_code (code, bezeichnung, art, satz, gueltig_ab, konto_id) \
         VALUES ('TEST', 'Test', 'vorsteuer', 8.1, '2026-01-01', $1)",
    )
    .bind(k)
    .execute(pool)
    .await
    .unwrap();
    let err = accounts::delete(pool, k).await.unwrap_err();
    assert_eq!(sql_state(&err).as_deref(), Some(FK_VIOLATION));
    sqlx::query("DELETE FROM mwst_code WHERE code = 'TEST'")
        .execute(pool)
        .await
        .unwrap();
    assert!(accounts::delete(pool, k).await.unwrap().is_some());

    db.drop().await;
}
