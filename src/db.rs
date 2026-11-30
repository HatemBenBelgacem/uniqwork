//! Datenbankzugriff (nur Server).
//!
//! Zwei Arten von Datenbanken im selben PostgreSQL-Dienst (ANF-026):
//! - **Portal-Datenbank** `uniqwork_portal`: Zugänge, Sitzungen, Verzeichnis der Mandanten.
//!   Pool `PortalPool`, Migrationen in `migrations_portal/`.
//! - **Mandanten-Datenbanken** `uq_m_…`: je Mandant das ERP, Migrationen in `migrations/`.
//!   Das ERP verbindet sich mit der Rolle `uniqwork_erp` ohne `CREATEDB` (ANF-026 AK-21);
//!   Pools je Mandant verwaltet `TenantPools` (AK-22, AK-27).
//!
//! Grösse der Pools, Obergrenze aller Mandanten-Verbindungen und Wartezeit auf eine freie Verbindung
//! sind über Umgebungsvariablen einstellbar (`PoolSettings`, ANF-030 AK-9 bis AK-11).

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

/// Migrationen der Mandanten-Datenbanken (das ERP).
pub static ERP_MIGRATIONS: Migrator = sqlx::migrate!("./migrations");
/// Migrationen der Portal-Datenbank (ANF-026 AK-7).
static PORTAL_MIGRATIONS: Migrator = sqlx::migrate!("./migrations_portal");

/// Name der Portal-Datenbank, wenn `PORTAL_DATABASE_URL` fehlt (ANF-026).
pub const PORTAL_DATABASE_NAME: &str = "uniqwork_portal";
/// PostgreSQL-Rolle für den laufenden ERP-Betrieb, ohne `CREATEDB` (ANF-026 AK-21).
pub const ERP_ROLE: &str = "uniqwork_erp";
/// Unbenutzte Verbindungen eines Mandanten werden nach so vielen Sekunden geschlossen (ANF-026 AK-27).
pub const TENANT_IDLE_SECONDS: u64 = 300;

/// Meldung, wenn innerhalb der Wartezeit keine Verbindung frei wird (ANF-030 AK-10).
pub const MSG_BUSY: &str = "Der Server ist gerade ausgelastet. Bitte erneut versuchen.";

/// Einstellungen der Verbindungs-Pools (ANF-030 AK-9 bis AK-11, Vorgaben in Klammern):
/// - `POOL_PORTAL_MAX` (10): Verbindungen zur Portal-Datenbank,
/// - `POOL_MANDANT_MAX` (3): Verbindungen je Mandant,
/// - `POOL_GESAMT_MAX` (60): Obergrenze aller Mandanten-Verbindungen,
/// - `POOL_WARTEZEIT_SEKUNDEN` (5): Wartezeit auf eine freie Verbindung.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolSettings {
    pub portal_max: u32,
    pub tenant_max: u32,
    pub total_max: u32,
    pub acquire_timeout: Duration,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            portal_max: 10,
            tenant_max: 3,
            total_max: 60,
            acquire_timeout: Duration::from_secs(5),
        }
    }
}

impl PoolSettings {
    /// Einstellungen aus den Umgebungsvariablen; ungültige Werte werden mit einer Warnung im Protokoll
    /// durch die Vorgabe ersetzt (AK-9).
    pub fn from_env() -> Self {
        let (settings, warnings) = Self::from_lookup(|name| std::env::var(name).ok());
        for warning in warnings {
            leptos::logging::warn!("{warning}");
        }
        settings
    }

    /// Wie `from_env`, aber mit beliebiger Quelle der Werte; liefert die Warnungen zurück (Modultests).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let default = Self::default();
        let mut warnings = Vec::new();
        let mut read = |name: &str, fallback: u32| {
            positive_setting(name, lookup(name).as_deref(), fallback, &mut warnings)
        };
        let portal_max = read("POOL_PORTAL_MAX", default.portal_max);
        let tenant_max = read("POOL_MANDANT_MAX", default.tenant_max);
        let mut total_max = read("POOL_GESAMT_MAX", default.total_max);
        let wait = read(
            "POOL_WARTEZEIT_SEKUNDEN",
            default.acquire_timeout.as_secs() as u32,
        );
        if total_max < tenant_max {
            warnings.push(format!(
                "POOL_GESAMT_MAX ({total_max}) ist kleiner als POOL_MANDANT_MAX ({tenant_max}); \
                 es gilt {tenant_max}"
            ));
            total_max = tenant_max;
        }
        let settings = Self {
            portal_max,
            tenant_max,
            total_max,
            acquire_timeout: Duration::from_secs(u64::from(wait)),
        };
        (settings, warnings)
    }

    /// Höchstzahl gleichzeitig offener Mandanten-Pools, damit `total_max` eingehalten wird (AK-11).
    pub fn max_tenant_pools(&self) -> usize {
        (self.total_max / self.tenant_max.max(1)).max(1) as usize
    }
}

/// Positive ganze Zahl aus einer Umgebungsvariablen. Fehlt der Wert oder ist er leer, gilt die Vorgabe;
/// ist er ungültig (keine Zahl, 0), ebenfalls – dann mit Warnung (AK-9).
fn positive_setting(
    name: &str,
    value: Option<&str>,
    fallback: u32,
    warnings: &mut Vec<String>,
) -> u32 {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return fallback;
    };
    match value.parse::<u32>() {
        Ok(n) if n > 0 => n,
        _ => {
            warnings.push(format!(
                "{name}={value:?} ist ungültig (erwartet: ganze Zahl grösser 0); es gilt {fallback}"
            ));
            fallback
        }
    }
}

/// Verbindungspool der Portal-Datenbank (ANF-026).
/// Eigener Typ, damit er im Leptos-Kontext nicht mit einem ERP-Pool verwechselt wird.
#[derive(Clone, Debug)]
pub struct PortalPool(pub PgPool);

/// Pool der Mandanten-Datenbank der laufenden Anfrage. Die Middleware legt ihn in die Anfrage,
/// wenn der Zugang einen bereiten und definierten Mandanten hat (ANF-026 AK-22).
#[derive(Clone, Debug)]
pub struct TenantPool(pub PgPool);

/// Verbindungen zu den Mandanten-Datenbanken (ANF-026 AK-22, AK-27).
///
/// - `admin`: Zugangsdaten der Portal-Rolle (mit `CREATEDB`) – nur zum Anlegen, Migrieren und Löschen.
/// - `erp`: Rolle `uniqwork_erp` ohne `CREATEDB` – für den laufenden Betrieb.
///
/// Pools entstehen beim ersten Zugriff ohne Verbindung (`connect_lazy`); unbenutzte Verbindungen werden
/// nach `TENANT_IDLE_SECONDS` geschlossen, ein ruhender Mandant belegt also keine Verbindung.
/// Die Zahl der Pools ist so begrenzt, dass alle zusammen höchstens `POOL_GESAMT_MAX` Verbindungen
/// öffnen; ist die Grenze erreicht, wird der am längsten unbenutzte Pool geschlossen (ANF-030 AK-11).
#[derive(Clone)]
pub struct TenantPools {
    admin: PgConnectOptions,
    erp: PgConnectOptions,
    settings: PoolSettings,
    pools: Arc<Mutex<HashMap<String, TenantEntry>>>,
}

/// Pool eines Mandanten mit dem Zeitpunkt der letzten Verwendung (für AK-11).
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
    /// Verbindungsdaten der Portal-Rolle für die Datenbank `database` (Anlegen, Migrationen).
    pub fn admin_options(&self, database: &str) -> PgConnectOptions {
        self.admin.clone().database(database)
    }

    /// Pool der ERP-Rolle für die Mandanten-Datenbank `database`; wird beim ersten Aufruf angelegt.
    /// Ist die Obergrenze der Pools erreicht, wird vorher der am längsten unbenutzte geschlossen (AK-11).
    pub fn pool(&self, database: &str) -> PgPool {
        let now = Instant::now();
        let mut pools = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = pools.get_mut(database) {
            entry.last_used = now;
            return entry.pool.clone();
        }
        while pools.len() >= self.settings.max_tenant_pools() {
            let Some(oldest) = pools
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(name, _)| name.clone())
            else {
                break;
            };
            if let Some(entry) = pools.remove(&oldest) {
                leptos::logging::log!("Pool von {oldest} geschlossen (Obergrenze POOL_GESAMT_MAX)");
                // Schliessen wartet auf laufende Abfragen; die neue Anfrage wartet nicht darauf
                tokio::spawn(async move { entry.pool.close().await });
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
                last_used: now,
            },
        );
        pool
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

    /// Alle Pools schliessen (geordnetes Herunterfahren, ANF-030 AK-7).
    pub async fn close_all(&self) {
        let pools: Vec<PgPool> = self
            .pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, entry)| entry.pool)
            .collect();
        for pool in pools {
            pool.close().await;
        }
    }

    /// Anzahl offener Mandanten-Pools (Modultests).
    pub fn open_pools(&self) -> usize {
        self.pools.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Alle Verbindungen beim Serverstart (ANF-026).
#[derive(Clone, Debug)]
pub struct Databases {
    pub portal: PortalPool,
    pub tenants: TenantPools,
}

/// Legt die Portal-Datenbank bei Bedarf an (ANF-026 AK-9) und führt ihre Migrationen aus, richtet die
/// Rolle `uniqwork_erp` mit einem neuen Zufallspasswort ein (AK-21) und bereitet die Pools der
/// Mandanten vor. Andere Datenbanken legt der Server beim Start nicht an.
///
/// Das Passwort der ERP-Rolle wird bei jedem Start neu erzeugt und nirgends gespeichert. Mehrere
/// gleichzeitig laufende Server teilen sich deshalb keinen PostgreSQL-Dienst (Railway: eine Instanz).
pub async fn connect() -> Result<Databases, Box<dyn std::error::Error>> {
    let explicit = std::env::var("PORTAL_DATABASE_URL").ok();
    let url = portal_url(explicit.as_deref(), &database_url()?)?;
    if !Postgres::database_exists(&url).await? {
        Postgres::create_database(&url).await?;
        leptos::logging::log!("Portal-Datenbank angelegt");
    }
    let settings = PoolSettings::from_env();
    let portal = PgPoolOptions::new()
        .max_connections(settings.portal_max)
        .acquire_timeout(settings.acquire_timeout)
        .connect(&url)
        .await?;
    PORTAL_MIGRATIONS.run(&portal).await?;

    let admin = PgConnectOptions::from_str(&url)?;
    let password = crate::backend::auth::session::new_token();
    crate::backend::portal::repository::ensure_erp_role(&portal, ERP_ROLE, &password).await?;
    let erp = admin.clone().username(ERP_ROLE).password(&password);

    Ok(Databases {
        portal: PortalPool(portal),
        tenants: TenantPools {
            admin,
            erp,
            settings,
            pools: Arc::default(),
        },
    })
}

/// Ist der Fehler ein Zeitablauf beim Warten auf eine freie Verbindung (ANF-030 AK-10)?
pub fn is_busy(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::PoolTimedOut)
}

/// Text, mit dem sqlx einen Zeitablauf beim Warten auf eine Verbindung meldet (`sqlx::Error::PoolTimedOut`).
/// Die Middleware ersetzt ihn in Fehlerantworten durch `MSG_BUSY` (ANF-030 AK-10).
pub fn pool_timeout_text() -> String {
    sqlx::Error::PoolTimedOut.to_string()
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
    fn pool_settings_defaults() {
        let (settings, warnings) = PoolSettings::from_lookup(|_| None);
        assert_eq!(settings, PoolSettings::default());
        assert_eq!(settings.portal_max, 10);
        assert_eq!(settings.tenant_max, 3);
        assert_eq!(settings.total_max, 60);
        assert_eq!(settings.acquire_timeout, Duration::from_secs(5));
        assert_eq!(settings.max_tenant_pools(), 20);
        assert!(warnings.is_empty());
    }

    #[test]
    fn pool_settings_from_env_values() {
        let (settings, warnings) = PoolSettings::from_lookup(|name| {
            match name {
                "POOL_PORTAL_MAX" => Some(" 20 "),
                "POOL_MANDANT_MAX" => Some("4"),
                "POOL_GESAMT_MAX" => Some("10"),
                "POOL_WARTEZEIT_SEKUNDEN" => Some(""),
                _ => None,
            }
            .map(String::from)
        });
        assert!(warnings.is_empty());
        assert_eq!(settings.portal_max, 20);
        assert_eq!(settings.tenant_max, 4);
        assert_eq!(settings.total_max, 10);
        assert_eq!(settings.acquire_timeout, Duration::from_secs(5));
        assert_eq!(settings.max_tenant_pools(), 2);
    }

    #[test]
    fn pool_settings_invalid_values_warn() {
        let (settings, warnings) = PoolSettings::from_lookup(|name| {
            match name {
                "POOL_PORTAL_MAX" => Some("viele"),
                "POOL_MANDANT_MAX" => Some("0"),
                "POOL_WARTEZEIT_SEKUNDEN" => Some("-1"),
                _ => None,
            }
            .map(String::from)
        });
        assert_eq!(settings, PoolSettings::default());
        assert_eq!(warnings.len(), 3);
        assert!(warnings[0].contains("POOL_PORTAL_MAX"));
    }

    #[test]
    fn pool_settings_total_at_least_one_tenant() {
        let (settings, warnings) =
            PoolSettings::from_lookup(|name| (name == "POOL_GESAMT_MAX").then(|| "2".to_string()));
        assert_eq!(settings.total_max, 3);
        assert_eq!(settings.max_tenant_pools(), 1);
        assert_eq!(warnings.len(), 1);
    }

    fn test_pools(total_max: u32) -> TenantPools {
        let options = PgConnectOptions::new().host("localhost").username("test");
        TenantPools {
            admin: options.clone(),
            erp: options,
            settings: PoolSettings {
                total_max,
                ..PoolSettings::default()
            },
            pools: Arc::default(),
        }
    }

    #[tokio::test]
    async fn tenant_pools_close_least_recently_used() {
        // 6 Verbindungen gesamt, 3 je Mandant → höchstens 2 Pools
        let pools = test_pools(6);
        let a = pools.pool("uq_m_a");
        let b = pools.pool("uq_m_b");
        assert_eq!(pools.open_pools(), 2);
        // a erneut verwenden → b ist am längsten unbenutzt
        pools.pool("uq_m_a");
        pools.pool("uq_m_c");
        assert_eq!(pools.open_pools(), 2);
        tokio::task::yield_now().await;
        assert!(!a.is_closed());
        let keys: Vec<String> = pools.pools.lock().unwrap().keys().cloned().collect();
        assert!(keys.contains(&"uq_m_a".to_string()));
        assert!(keys.contains(&"uq_m_c".to_string()));
        // Schliessen läuft als eigene Aufgabe
        for _ in 0..100 {
            if b.is_closed() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(b.is_closed());
        pools.close_all().await;
        assert_eq!(pools.open_pools(), 0);
        assert!(a.is_closed());
    }

    #[test]
    fn busy_detection() {
        assert!(is_busy(&sqlx::Error::PoolTimedOut));
        assert!(!is_busy(&sqlx::Error::RowNotFound));
        assert!(pool_timeout_text().contains("timed out"));
    }

    #[test]
    fn portal_url_without_database_name() {
        assert!(portal_url(None, "postgres://u:p@localhost:5432").is_err());
        assert!(portal_url(None, "postgres://u:p@localhost:5432/").is_err());
        assert!(portal_url(None, "postgres://u:p@localhost:5432/?sslmode=disable").is_err());
        assert!(portal_url(None, "kein-url").is_err());
    }
}
