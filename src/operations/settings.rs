//! Einstellungen des Betriebs aus Umgebungsvariablen (ANF-030 Abschnitt 4).
//!
//! Alle Werte sind freiwillig. Fehlt eine Variable, gilt die Vorgabe; ein ungültiger Wert führt zur
//! Vorgabe und zu einer Warnung im Protokoll (AK-9).

use std::time::Duration;

/// Verbindungen zur Portal-Datenbank (AK-9).
pub const PORTAL_MAX_VAR: &str = "POOL_PORTAL_MAX";
/// Verbindungen je Mandant (AK-9).
pub const TENANT_MAX_VAR: &str = "POOL_MANDANT_MAX";
/// Obergrenze aller Mandanten-Verbindungen (AK-11).
pub const TOTAL_MAX_VAR: &str = "POOL_GESAMT_MAX";
/// Wartezeit auf eine freie Verbindung in Sekunden (AK-10).
pub const ACQUIRE_SECONDS_VAR: &str = "POOL_WARTEZEIT_SEKUNDEN";
/// Gleichzeitige Migrationen beim Start (AK-16).
pub const MIGRATION_PARALLEL_VAR: &str = "MIGRATION_PARALLEL";
/// Festes Passwort der Rolle `uniqwork_erp` (AK-12).
pub const ERP_ROLE_PASSWORD_VAR: &str = "ERP_ROLLE_PASSWORT";
/// Format des Protokolls: `text` oder `json` (AK-26).
pub const LOG_FORMAT_VAR: &str = "PROTOKOLL_FORMAT";

/// Mindestlänge eines festen Rollenpassworts (AK-12).
pub const ERP_ROLE_PASSWORD_MIN: usize = 32;

/// Grössen und Wartezeiten der Verbindungs-Pools (AK-9 bis AK-11).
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
    /// Einstellungen aus den Umgebungsvariablen (Warnungen für ungültige Werte im Protokoll).
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Wie `from_env`, aber mit beliebiger Quelle (für Modultests).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let d = Self::default();
        let tenant_max = number(&get, TENANT_MAX_VAR, d.tenant_max, 1, 100);
        Self {
            portal_max: number(&get, PORTAL_MAX_VAR, d.portal_max, 1, 1000),
            tenant_max,
            // Mindestens ein Mandant muss Platz haben
            total_max: number(&get, TOTAL_MAX_VAR, d.total_max, tenant_max, 100_000),
            acquire_timeout: Duration::from_secs(u64::from(number(
                &get,
                ACQUIRE_SECONDS_VAR,
                5,
                1,
                300,
            ))),
        }
    }

    /// So viele Mandanten-Pools dürfen gleichzeitig offen sein (AK-11).
    pub fn max_tenant_pools(&self) -> usize {
        (self.total_max / self.tenant_max.max(1)).max(1) as usize
    }
}

/// Gleichzeitige Migrationen beim Start (AK-16, Vorgabe 4).
pub fn migration_parallel() -> usize {
    number(&|n| std::env::var(n).ok(), MIGRATION_PARALLEL_VAR, 4, 1, 64) as usize
}

/// Festes Passwort der ERP-Rolle (AK-12). `Ok(None)`, wenn die Variable fehlt oder leer ist.
/// Erlaubt sind Buchstaben, Ziffern, `-` und `_` mit mindestens 32 Zeichen (z. B. `openssl rand -hex 32`):
/// `ALTER ROLE … PASSWORD` erlaubt keinen Parameter, das Passwort steht im SQL-Text.
pub fn erp_role_password() -> Result<Option<String>, String> {
    parse_erp_role_password(std::env::var(ERP_ROLE_PASSWORD_VAR).ok().as_deref())
}

pub fn parse_erp_role_password(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if is_safe_role_password(value) {
        Ok(Some(value.to_string()))
    } else {
        // Den Wert selbst nie ausgeben (AK-14)
        Err(format!(
            "{ERP_ROLE_PASSWORD_VAR} ist ungültig: mindestens {ERP_ROLE_PASSWORD_MIN} Zeichen, \
             nur Buchstaben, Ziffern, - und _"
        ))
    }
}

/// Passwort darf in `ALTER ROLE … PASSWORD '…'` stehen: nur sichere Zeichen, ausreichend lang.
pub fn is_safe_role_password(value: &str) -> bool {
    value.len() >= ERP_ROLE_PASSWORD_MIN
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Protokoll im JSON-Format (AK-26)?
pub fn log_as_json() -> bool {
    std::env::var(LOG_FORMAT_VAR).is_ok_and(|v| v.trim().eq_ignore_ascii_case("json"))
}

/// Ganze Zahl aus einer Umgebungsvariable zwischen `min` und `max`; sonst Vorgabe mit Warnung.
fn number(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: u32,
    min: u32,
    max: u32,
) -> u32 {
    let Some(raw) = get(name).filter(|v| !v.trim().is_empty()) else {
        return default;
    };
    match raw.trim().parse::<u32>() {
        Ok(v) if (min..=max).contains(&v) => v,
        _ => {
            tracing::warn!(
                "{name}={raw:?} ist ungültig (erlaubt {min} bis {max}); Vorgabe {default} wird verwendet"
            );
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn settings(pairs: &[(&str, &str)]) -> PoolSettings {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        PoolSettings::from_lookup(|n| map.get(n).cloned())
    }

    #[test]
    fn defaults_without_variables() {
        let s = settings(&[]);
        assert_eq!(s, PoolSettings::default());
        assert_eq!(s.portal_max, 10);
        assert_eq!(s.tenant_max, 3);
        assert_eq!(s.total_max, 60);
        assert_eq!(s.acquire_timeout, Duration::from_secs(5));
        assert_eq!(s.max_tenant_pools(), 20);
    }

    #[test]
    fn values_from_variables() {
        let s = settings(&[
            (PORTAL_MAX_VAR, "20"),
            (TENANT_MAX_VAR, " 5 "),
            (TOTAL_MAX_VAR, "50"),
            (ACQUIRE_SECONDS_VAR, "2"),
        ]);
        assert_eq!(s.portal_max, 20);
        assert_eq!(s.tenant_max, 5);
        assert_eq!(s.total_max, 50);
        assert_eq!(s.acquire_timeout, Duration::from_secs(2));
        assert_eq!(s.max_tenant_pools(), 10);
    }

    #[test]
    fn invalid_values_fall_back() {
        let s = settings(&[
            (PORTAL_MAX_VAR, "abc"),
            (TENANT_MAX_VAR, "0"),
            (TOTAL_MAX_VAR, "-1"),
            (ACQUIRE_SECONDS_VAR, ""),
        ]);
        assert_eq!(s, PoolSettings::default());
    }

    #[test]
    fn total_at_least_one_tenant() {
        let s = settings(&[(TENANT_MAX_VAR, "10"), (TOTAL_MAX_VAR, "5")]);
        assert_eq!(s.total_max, 60);
        assert_eq!(s.max_tenant_pools(), 6);
    }

    #[test]
    fn role_password_rules() {
        assert_eq!(parse_erp_role_password(None), Ok(None));
        assert_eq!(parse_erp_role_password(Some("  ")), Ok(None));
        let ok = "a".repeat(32);
        assert_eq!(parse_erp_role_password(Some(&ok)), Ok(Some(ok.clone())));
        assert!(parse_erp_role_password(Some("kurz")).is_err());
        let quote = format!("{}'", "a".repeat(32));
        let err = parse_erp_role_password(Some(&quote)).unwrap_err();
        assert!(
            !err.contains(&quote),
            "Passwort darf nicht in der Meldung stehen"
        );
        assert!(is_safe_role_password(&"0123456789abcdef".repeat(4)));
        assert!(!is_safe_role_password(&format!("{} x", "a".repeat(32))));
    }
}
