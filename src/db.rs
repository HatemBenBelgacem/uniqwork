//! Datenbankzugriff (nur Server).
//!
//! Zwei Arten von Datenbanken im selben PostgreSQL-Dienst (ANF-026):
//! - **Portal-Datenbank** `uniqwork_portal`: Zugänge, Sitzungen, Verzeichnis der Mandanten.
//!   Pool `PortalPool`, Migrationen in `migrations_portal/`.
//! - **Mandanten-Datenbanken** `uq_m_…`: je Mandant das ERP, Migrationen in `migrations/`.
//!   Das ERP verbindet sich mit der Rolle `uniqwork_erp` ohne `CREATEDB` (ANF-026 AK-21);
//!   Pools je Mandant verwaltet `TenantPools` (AK-22, AK-27).

use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sqlx::{
    PgPool, Postgres,
    migrate::{MigrateDatabase, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::operations::settings::{self, PoolSettings};

/// Migrationen der Mandanten-Datenbanken (das ERP).
pub static ERP_MIGRATIONS: Migrator = sqlx::migrate!("./migrations");
/// Migrationen der Portal-Datenbank (ANF-026 AK-7).
pub static PORTAL_MIGRATIONS: Migrator = sqlx::migrate!("./migrations_portal");

/// Name der Portal-Datenbank, wenn `PORTAL_DATABASE_URL` fehlt (ANF-026).
pub const PORTAL_DATABASE_NAME: &str = "uniqwork_portal";
/// PostgreSQL-Rolle für den laufenden ERP-Betrieb, ohne `CREATEDB` (ANF-026 AK-21).
pub const ERP_ROLE: &str = "uniqwork_erp";
/// Unbenutzte Verbindungen eines Mandanten werden nach so vielen Sekunden geschlossen (ANF-026 AK-27).
pub const TENANT_IDLE_SECONDS: u64 = 300;

/// Verbindungspool der Portal-Datenbank (ANF-026).
/// Eigener Typ, damit er im Leptos-Kontext nicht mit einem ERP-Pool verwechselt wird.
#[derive(Clone, Debug)]
pub struct PortalPool(pub PgPool);

/// Pool der Mandanten-Datenbank der laufenden Anfrage. Die Middleware legt ihn in die Anfrage,
/// wenn der Zugang einen bereiten und definierten Mandanten hat (ANF-026 AK-22).
#[derive(Clone, Debug)]
pub struct TenantPool(pub PgPool);

/// Verbindungen zu den Mandanten-Datenbanken (ANF-026 AK-22, AK-27; ANF-030 AK-9 bis AK-11).
///
/// - `admin`: Zugangsdaten der Portal-Rolle (mit `CREATEDB`) – nur zum Anlegen, Migrieren und Löschen.
/// - `erp`: Rolle `uniqwork_erp` ohne `CREATEDB` – für den laufenden Betrieb.
///
/// Pools entstehen beim ersten Zugriff ohne Verbindung (`connect_lazy`); unbenutzte Verbindungen werden
/// nach `TENANT_IDLE_SECONDS` geschlossen, ein ruhender Mandant belegt also keine Verbindung.
/// Höchstens `PoolSettings::max_tenant_pools()` Pools sind gleichzeitig offen (`POOL_GESAMT_MAX`): Vor einem
/// neuen Pool wird der am längsten unbenutzte Pool ohne laufende Abfrage geschlossen (AK-11).
#[derive(Clone)]
pub struct TenantPools {
    admin: PgConnectOptions,
    erp: PgConnectOptions,
    settings: PoolSettings,
    pools: Arc<Mutex<HashMap<String, TenantEntry>>>,
}

struct TenantEntry {
    pool: PgPool,
    last_used: Instant,
}

impl std::fmt::Debug for TenantPools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TenantPools { … }")
    }
}

impl TenantPools {
    /// Pools mit den Zugangsdaten der Portal-Rolle (`admin`) und der ERP-Rolle (`erp`).
    pub fn new(admin: PgConnectOptions, erp: PgConnectOptions, settings: PoolSettings) -> Self {
        Self {
            admin,
            erp,
            settings,
            pools: Arc::default(),
        }
    }

    /// Verbindungsdaten der Portal-Rolle für die Datenbank `database` (Anlegen, Migrationen).
    pub fn admin_options(&self, database: &str) -> PgConnectOptions {
        self.admin.clone().database(database)
    }

    /// Pool der ERP-Rolle für die Mandanten-Datenbank `database`; wird beim ersten Aufruf angelegt.
    pub fn pool(&self, database: &str) -> PgPool {
        let mut pools = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = pools.get_mut(database) {
            entry.last_used = Instant::now();
            return entry.pool.clone();
        }
        // AK-11: Obergrenze aller Mandanten-Verbindungen einhalten
        while pools.len() >= self.settings.max_tenant_pools() {
            match evictable(&pools) {
                Some(name) => {
                    if let Some(entry) = pools.remove(&name) {
                        tracing::info!("Pool von {name} geschlossen (Obergrenze erreicht)");
                        tokio::spawn(async move { entry.pool.close().await });
                    }
                }
                None => {
                    tracing::warn!(
                        "Obergrenze von {} Mandanten-Pools erreicht, alle in Gebrauch; {database} erhält trotzdem einen Pool",
                        self.settings.max_tenant_pools()
                    );
                    break;
                }
            }
        }
        let pool = PgPoolOptions::new()
            .max_connections(self.settings.tenant_max)
            .min_connections(0)
            .acquire_timeout(self.settings.acquire_timeout)
            .idle_timeout(Duration::from_secs(TENANT_IDLE_SECONDS))
            .connect_lazy_with(self.erp.clone().database(database));
        pools.insert(
            database.to_string(),
            TenantEntry {
                pool: pool.clone(),
                last_used: Instant::now(),
            },
        );
        pool
    }

    /// Anzahl offener Mandanten-Pools.
    pub fn len(&self) -> usize {
        self.pools.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Keine Mandanten-Pools offen?
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pool eines Mandanten schliessen und vergessen (z. B. bevor seine Datenbank gelöscht wird).
    pub async fn forget(&self, database: &str) {
        let entry = self
            .pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(database);
        if let Some(entry) = entry {
            entry.pool.close().await;
        }
    }

    /// Alle Pools schliessen (Herunterfahren, ANF-030 AK-7).
    pub async fn close_all(&self) {
        let entries: Vec<TenantEntry> = self
            .pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, e)| e)
            .collect();
        for entry in entries {
            entry.pool.close().await;
        }
    }
}

/// Am längsten unbenutzter Pool ohne ausgeliehene Verbindung (darf geschlossen werden).
fn evictable(pools: &HashMap<String, TenantEntry>) -> Option<String> {
    pools
        .iter()
        .filter(|(_, e)| e.pool.size() as usize == e.pool.num_idle())
        .min_by_key(|(_, e)| e.last_used)
        .map(|(name, _)| name.clone())
}

/// Alle Verbindungen beim Serverstart (ANF-026), dazu der Zwischenspeicher der Middleware (ANF-030 AK-21).
#[derive(Clone, Debug)]
pub struct Databases {
    pub portal: PortalPool,
    pub tenants: TenantPools,
    pub user_ids: crate::backend::auth::user_cache::UserIdCache,
}

/// Legt die Portal-Datenbank bei Bedarf an (ANF-026 AK-9) und führt ihre Migrationen aus, richtet die
/// Rolle `uniqwork_erp` ein (AK-21) und bereitet die Pools der Mandanten vor. Andere Datenbanken legt der
/// Server beim Start nicht an.
///
/// Passwort der ERP-Rolle (ANF-030 AK-12, AK-13): Mit `ERP_ROLLE_PASSWORT` bleibt es bei jedem Start gleich,
/// mehrere Instanzen können gleichzeitig laufen. Ohne die Variable wird wie bisher bei jedem Start ein neues
/// Zufallspasswort gesetzt – dann darf nur eine Instanz je PostgreSQL-Dienst laufen.
pub async fn connect() -> Result<Databases, Box<dyn std::error::Error>> {
    let settings = PoolSettings::from_env();
    let explicit = std::env::var("PORTAL_DATABASE_URL").ok();
    let url = portal_url(explicit.as_deref(), &database_url()?)?;
    if !Postgres::database_exists(&url).await? {
        Postgres::create_database(&url).await?;
        tracing::info!("Portal-Datenbank angelegt");
    }
    let portal = PgPoolOptions::new()
        .max_connections(settings.portal_max)
        .acquire_timeout(settings.acquire_timeout)
        .connect(&url)
        .await?;
    PORTAL_MIGRATIONS.run(&portal).await?;

    let admin = PgConnectOptions::from_str(&url)?;
    let password = match settings::erp_role_password()? {
        Some(fixed) => fixed,
        None => {
            tracing::warn!(
                "{} fehlt: Die Rolle {ERP_ROLE} erhält ein neues Zufallspasswort. \
                 Es darf nur eine Server-Instanz je PostgreSQL-Dienst laufen.",
                settings::ERP_ROLE_PASSWORD_VAR
            );
            crate::backend::auth::session::new_token()
        }
    };
    crate::backend::portal::repository::ensure_erp_role(&portal, ERP_ROLE, &password).await?;
    let erp = admin.clone().username(ERP_ROLE).password(&password);
    tracing::info!(
        portal_max = settings.portal_max,
        mandant_max = settings.tenant_max,
        gesamt_max = settings.total_max,
        wartezeit_s = settings.acquire_timeout.as_secs(),
        "Verbindungs-Pools eingerichtet"
    );

    Ok(Databases {
        portal: PortalPool(portal),
        tenants: TenantPools::new(admin, erp, settings),
        user_ids: Default::default(),
    })
}

fn database_url() -> Result<String, &'static str> {
    std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL ist nicht gesetzt (.env anlegen, Vorlage: .env.example)")
}

/// Webadresse der Portal-Datenbank: `PORTAL_DATABASE_URL`, wenn gesetzt und nicht leer;
/// sonst dieselbe Verbindung wie `DATABASE_URL` mit der Datenbank `uniqwork_portal`
/// (gleicher PostgreSQL-Dienst, ANF-026 offene Fragen).
pub fn portal_url(explicit: Option<&str>, database_url: &str) -> Result<String, &'static str> {
    if let Some(url) = explicit.map(str::trim).filter(|u| !u.is_empty()) {
        return Ok(url.to_string());
    }
    const ERR: &str = "DATABASE_URL hat keinen Datenbanknamen; PORTAL_DATABASE_URL setzen";
    let host_start = database_url.find("://").ok_or(ERR)? + 3;
    let path_start = database_url[host_start..].find('/').ok_or(ERR)? + host_start;
    let path_end = database_url[path_start..]
        .find('?')
        .map_or(database_url.len(), |i| i + path_start);
    if path_end <= path_start + 1 {
        return Err(ERR);
    }
    Ok(format!(
        "{}/{PORTAL_DATABASE_NAME}{}",
        &database_url[..path_start],
        &database_url[path_end..]
    ))
}

/// Pool der Mandanten-Datenbank der laufenden Anfrage (ANF-026 AK-22).
/// Fehlt er, hat der Zugang keinen bereiten und definierten Mandanten.
pub fn pool() -> Result<PgPool, leptos::prelude::ServerFnError> {
    leptos::prelude::use_context::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<TenantPool>().map(|p| p.0.clone()))
        .ok_or_else(|| {
            leptos::prelude::ServerFnError::new(crate::backend::auth::model::MSG_NO_TENANT)
        })
}

/// Pools der Mandanten aus dem Leptos-Kontext (Anlegen einer Datenbank, ANF-026 AK-11).
pub fn tenant_pools() -> Result<TenantPools, leptos::prelude::ServerFnError> {
    leptos::prelude::use_context::<TenantPools>()
        .ok_or_else(|| leptos::prelude::ServerFnError::new("Keine Mandanten-Pools im Kontext"))
}

/// Verbindungspool der Portal-Datenbank aus dem Leptos-Kontext (ANF-026).
pub fn portal_pool() -> Result<PgPool, leptos::prelude::ServerFnError> {
    leptos::prelude::use_context::<PortalPool>()
        .map(|p| p.0)
        .ok_or_else(|| leptos::prelude::ServerFnError::new("Kein Portal-Pool im Kontext"))
}

/// LIKE-Muster „enthält“, Sonderzeichen % _ \ maskiert.
pub fn like_pattern(q: &str) -> String {
    let mut p = String::from("%");
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pools(total_max: u32) -> TenantPools {
        let options = PgConnectOptions::new().host("localhost").username("test");
        TenantPools::new(
            options.clone(),
            options,
            PoolSettings {
                tenant_max: 3,
                total_max,
                ..PoolSettings::default()
            },
        )
    }

    /// ANF-030 AK-11: Obergrenze der Pools; der am längsten unbenutzte wird geschlossen.
    /// Die Pools verbinden sich erst bei der ersten Abfrage, der Test braucht keine Datenbank.
    #[tokio::test]
    async fn tenant_pools_are_bounded() {
        let pools = test_pools(6); // 6 / 3 = höchstens 2 Pools
        let a = pools.pool("uq_m_000001");
        pools.pool("uq_m_000002");
        assert_eq!(pools.len(), 2);
        // Erneuter Zugriff verwendet denselben Pool und macht ihn zum zuletzt benutzten
        std::thread::sleep(Duration::from_millis(2));
        pools.pool("uq_m_000001");
        assert_eq!(pools.len(), 2);
        pools.pool("uq_m_000003");
        assert_eq!(pools.len(), 2, "Obergrenze eingehalten");
        // uq_m_000002 war am längsten unbenutzt und ist geschlossen worden
        let names: Vec<String> = pools.pools.lock().unwrap().keys().cloned().collect();
        assert!(names.contains(&"uq_m_000001".to_string()));
        assert!(names.contains(&"uq_m_000003".to_string()));
        assert!(!a.is_closed());
        pools.close_all().await;
        assert!(pools.is_empty());
        assert!(a.is_closed());
    }

    #[test]
    fn like_pattern_escapes() {
        assert_eq!(like_pattern("ab"), "%ab%");
        assert_eq!(like_pattern("50%_x\\"), "%50\\%\\_x\\\\%");
    }

    #[test]
    fn portal_url_prefers_explicit() {
        let url = portal_url(Some(" postgres://a@h/portal "), "postgres://a@h/erp").unwrap();
        assert_eq!(url, "postgres://a@h/portal");
    }

    #[test]
    fn portal_url_derived_from_database_url() {
        let erp = "postgres://postgres:geheim@localhost:5432/uniqwork";
        let expected = "postgres://postgres:geheim@localhost:5432/uniqwork_portal";
        assert_eq!(portal_url(None, erp).unwrap(), expected);
        assert_eq!(portal_url(Some(""), erp).unwrap(), expected);
    }

    #[test]
    fn portal_url_keeps_query() {
        let erp = "postgres://u:p@db.railway.internal:5432/railway?sslmode=require";
        assert_eq!(
            portal_url(None, erp).unwrap(),
            "postgres://u:p@db.railway.internal:5432/uniqwork_portal?sslmode=require"
        );
    }

    #[test]
    fn portal_url_without_database_name() {
        assert!(portal_url(None, "postgres://u:p@localhost:5432").is_err());
        assert!(portal_url(None, "postgres://u:p@localhost:5432/").is_err());
        assert!(portal_url(None, "postgres://u:p@localhost:5432/?sslmode=disable").is_err());
        assert!(portal_url(None, "kein-url").is_err());
    }
}
