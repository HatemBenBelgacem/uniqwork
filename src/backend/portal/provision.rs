//! Mandanten-Datenbanken anlegen, migrieren und aufräumen (ANF-026 AK-11, AK-13, AK-15, AK-24; nur Server).
//!
//! Ablauf und Fehlerbehandlung; das SQL steht in `repository.rs` (Portal) bzw. `users::repository` (ERP).
//!
//! ANF-030: Mehrere Server dürfen gleichzeitig laufen. Sperren in PostgreSQL sorgen dafür, dass eine
//! laufende Erstellung nicht von einem anderen Server „aufgeräumt“ wird (AK-8) und jede Datenbank nur
//! einmal gleichzeitig migriert wird (AK-19). Beim Start werden die Mandanten gleichzeitig migriert (AK-16);
//! schlägt einer fehl, wird nur er gesperrt (AK-17).

use std::{sync::Arc, time::Instant};

use sqlx::{Connection, PgConnection, PgPool};

use super::model::{STATUS_CREATING, STATUS_LOCKED, username_from_email};
use super::repository;
use crate::db::{ERP_MIGRATIONS, ERP_ROLE, TenantPools};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Angaben des Administrators für den ersten Benutzer der neuen Datenbank (AK-15).
pub struct Owner {
    pub portal_id: i64,
    pub vorname: String,
    pub nachname: String,
    pub email: String,
}

/// Neue Mandanten-Datenbank vollständig einrichten: anlegen, Zugang beschränken, Migrationen ausführen,
/// Rechte der ERP-Rolle setzen und den Administrator als ersten Benutzer anlegen.
/// Bei einem Fehler wird die halb angelegte Datenbank wieder gelöscht (AK-13).
///
/// Läuft als eigene Aufgabe (`tokio::spawn`): Bricht der Browser die Anfrage ab, wird die Datenbank
/// trotzdem fertig erstellt bzw. aufgeräumt, statt halb angelegt liegen zu bleiben.
pub async fn create(
    portal: PgPool,
    tenants: TenantPools,
    database: String,
    owner: Owner,
) -> Result<(), String> {
    tokio::spawn(async move {
        create_inner(&portal, &tenants, &database, &owner)
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn create_inner(
    portal: &PgPool,
    tenants: &TenantPools,
    database: &str,
    owner: &Owner,
) -> Result<(), BoxError> {
    let started = Instant::now();
    // ANF-030 AK-8: Sperre „Erstellung läuft“ auf einer eigenen Verbindung, bis alles fertig ist
    let mut lock = portal.acquire().await?;
    repository::lock_creation(&mut lock, database).await?;
    // Rest eines früheren, abgebrochenen Versuchs entfernen
    tenants.forget(database).await;
    let result = match repository::drop_database(portal, database).await {
        Ok(()) => set_up(portal, tenants, database, owner).await,
        Err(e) => Err(e.into()),
    };
    match &result {
        Ok(()) => tracing::info!(
            "Mandanten-Datenbank {database} erstellt ({} ms)",
            started.elapsed().as_millis()
        ),
        Err(_) => {
            if let Err(cleanup) = repository::drop_database(portal, database).await {
                tracing::error!("{database} konnte nicht entfernt werden: {cleanup}");
            }
        }
    }
    if let Err(e) = repository::unlock_creation(&mut lock, database).await {
        // Sperre endet spätestens mit der Verbindung; diese nicht wiederverwenden
        tracing::warn!("Sperre der Erstellung von {database} nicht gelöst: {e}");
        lock.detach();
    }
    result
}

/// Die einzelnen Schritte von `create`; Fehler räumt `create` auf.
async fn set_up(
    portal: &PgPool,
    tenants: &TenantPools,
    database: &str,
    owner: &Owner,
) -> Result<(), BoxError> {
    repository::create_database(portal, database, ERP_ROLE).await?;
    let mut conn = PgConnection::connect_with(&tenants.admin_options(database)).await?;
    migrate(&mut conn).await?;
    let mut tx = conn.begin().await?;
    crate::backend::users::repository::create_owner(
        &mut tx,
        &owner.vorname,
        &owner.nachname,
        &owner.email,
        &username_from_email(&owner.email),
        owner.portal_id,
    )
    .await?;
    tx.commit().await?;
    conn.close().await?;
    Ok(())
}

/// Migrationen des ERP ausführen und die Rechte der ERP-Rolle nachführen (Verbindung der Eigentümerin).
/// Die Sperre „Migration läuft“ umfasst beide Schritte (ANF-030 AK-19).
async fn migrate(conn: &mut PgConnection) -> Result<(), BoxError> {
    repository::lock_migration(conn).await?;
    let result = migrate_locked(conn).await;
    // Die Sperre endet spätestens mit der Verbindung, die der Aufrufer danach schliesst
    if let Err(e) = repository::unlock_migration(conn).await {
        tracing::warn!("Sperre der Migration nicht gelöst: {e}");
    }
    result
}

async fn migrate_locked(conn: &mut PgConnection) -> Result<(), BoxError> {
    // `run_direct` statt `run`: `run` ist über `Acquire<'a>` allgemein und lässt sich in Server-Funktionen
    // nicht als `Send` beweisen („not general enough“). sqlx stellt `run_direct` genau dafür bereit.
    ERP_MIGRATIONS.run_direct(None, &mut *conn, false).await?;
    repository::grant_erp_rights(conn, ERP_ROLE).await?;
    Ok(())
}

/// Eine Mandanten-Datenbank migrieren (eigene Verbindung der Portal-Rolle).
async fn migrate_tenant(tenants: &TenantPools, database: &str) -> Result<(), BoxError> {
    let mut conn = PgConnection::connect_with(&tenants.admin_options(database)).await?;
    let result = migrate(&mut conn).await;
    if let Err(e) = conn.close().await {
        tracing::warn!("Verbindung zu {database} nicht sauber geschlossen: {e}");
    }
    result
}

/// Fehlermeldung für die Spalte `mandant.fehlermeldung`, gekürzt.
fn short_message(e: &BoxError) -> String {
    let text = e.to_string();
    match text.char_indices().nth(1000) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text,
    }
}

/// Beim Serverstart (ANF-026 AK-24, ANF-030 AK-16 bis AK-19): abgebrochene Erstellungen aufräumen und als
/// fehlgeschlagen markieren, dann ausstehende Migrationen in allen bereiten und gesperrten
/// Mandanten-Datenbanken gleichzeitig ausführen (höchstens `parallel` auf einmal).
///
/// Schlägt die Migration eines Mandanten fehl, wird nur dieser gesperrt; der Server startet trotzdem.
/// Fehler der Portal-Datenbank beenden den Start (AK-20).
pub async fn startup(
    portal: &PgPool,
    tenants: &TenantPools,
    parallel: usize,
) -> Result<(), BoxError> {
    let started = Instant::now();
    cleanup_interrupted(portal).await?;

    let list = repository::tenants_to_migrate(portal).await?;
    let limit = Arc::new(tokio::sync::Semaphore::new(parallel.max(1)));
    let mut jobs = tokio::task::JoinSet::new();
    for (id, database, status) in list {
        let tenants = tenants.clone();
        let limit = limit.clone();
        jobs.spawn(async move {
            let _permit = limit.acquire_owned().await;
            let result = migrate_tenant(&tenants, &database).await;
            (id, database, status, result)
        });
    }

    let (mut ready, mut locked) = (0usize, 0usize);
    while let Some(job) = jobs.join_next().await {
        let (id, database, status, result) =
            job.map_err(|e| format!("Migration abgebrochen: {e}"))?;
        match result {
            Ok(()) => {
                if status == STATUS_LOCKED {
                    repository::unlock_tenant(portal, id).await?;
                    tracing::info!("{database} wieder freigegeben (Migration erfolgreich)");
                }
                ready += 1;
            }
            Err(e) => {
                tracing::error!("Migrationen in {database} fehlgeschlagen, Mandant gesperrt: {e}");
                repository::lock_tenant(portal, id, &short_message(&e)).await?;
                locked += 1;
            }
        }
    }
    tracing::info!(
        bereit = ready,
        gesperrt = locked,
        dauer_ms = started.elapsed().as_millis() as u64,
        "Mandanten-Datenbanken geprüft"
    );
    Ok(())
}

/// Abgebrochene Erstellungen aufräumen (ANF-026 AK-24). Eine Erstellung, deren Sperre noch gehalten wird,
/// läuft auf einem anderen Server und bleibt unberührt (ANF-030 AK-8).
async fn cleanup_interrupted(portal: &PgPool) -> Result<(), BoxError> {
    let mut conn = portal.acquire().await?;
    for (id, database) in repository::tenants_with_status(portal, STATUS_CREATING).await? {
        if !repository::try_lock_creation(&mut conn, &database).await? {
            tracing::info!("{database} wird gerade von einem anderen Server erstellt");
            continue;
        }
        tracing::info!("Abgebrochene Erstellung von {database} wird aufgeräumt");
        let result = async {
            repository::drop_database(portal, &database).await?;
            repository::fail_interrupted(portal, id).await
        }
        .await;
        repository::unlock_creation(&mut conn, &database).await?;
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_are_shortened() {
        let e: BoxError = "x".repeat(2000).into();
        let m = short_message(&e);
        assert_eq!(m.chars().count(), 1001);
        assert!(m.ends_with('…'));
        let e: BoxError = "kurz".into();
        assert_eq!(short_message(&e), "kurz");
    }
}
