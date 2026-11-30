//! Zwischenspeicher für die Kennung des Benutzers in der Mandanten-Datenbank (ANF-030 AK-21 bis AK-23).
//!
//! Die Middleware sucht bei jeder Anfrage den Benutzer zum Zugang (`benutzer.portal_benutzer_id`).
//! Diese Zuordnung ändert sich praktisch nie; sie wird deshalb höchstens `TTL` lang gemerkt.
//! Die **Sitzung** selbst wird nicht zwischengespeichert: Abmelden, Passwort ändern und Sperren wirken
//! weiterhin sofort (AK-22). Nur gefundene Benutzer werden gemerkt.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// So lange gilt ein Eintrag (AK-21).
pub const TTL: Duration = Duration::from_secs(60);
/// Höchstens so viele Einträge (AK-23).
pub const MAX_ENTRIES: usize = 10_000;

/// Schlüssel: Zugang in der Portal-Datenbank und Name der Mandanten-Datenbank.
type Key = (i64, String);

#[derive(Clone, Default)]
pub struct UserIdCache {
    entries: Arc<Mutex<HashMap<Key, (i64, Instant)>>>,
}

impl std::fmt::Debug for UserIdCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserIdCache { … }")
    }
}

impl UserIdCache {
    /// Gemerkte Benutzer-Kennung, solange sie jünger als `TTL` ist.
    pub fn get(&self, portal_id: i64, database: &str) -> Option<i64> {
        self.get_at(portal_id, database, Instant::now())
    }

    fn get_at(&self, portal_id: i64, database: &str, now: Instant) -> Option<i64> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&(portal_id, database.to_string()))
            .filter(|(_, at)| now.saturating_duration_since(*at) < TTL)
            .map(|(id, _)| *id)
    }

    /// Benutzer-Kennung merken. Ist der Speicher voll, werden abgelaufene Einträge entfernt und,
    /// falls das nicht reicht, alle (AK-23).
    pub fn put(&self, portal_id: i64, database: &str, benutzer_id: i64) {
        self.put_at(portal_id, database, benutzer_id, Instant::now());
    }

    fn put_at(&self, portal_id: i64, database: &str, benutzer_id: i64, now: Instant) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, (_, at)| now.saturating_duration_since(*at) < TTL);
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert((portal_id, database.to_string()), (benutzer_id, now));
    }

    /// Alle Einträge eines Zugangs vergessen (z. B. beim Abmelden).
    pub fn forget_user(&self, portal_id: i64) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(p, _), _| *p != portal_id);
    }

    /// Anzahl Einträge.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Leer?
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_expire() {
        let cache = UserIdCache::default();
        let start = Instant::now();
        cache.put_at(1, "uq_m_000001", 7, start);
        assert_eq!(cache.get_at(1, "uq_m_000001", start), Some(7));
        assert_eq!(cache.get_at(1, "uq_m_000002", start), None);
        assert_eq!(cache.get_at(2, "uq_m_000001", start), None);
        assert_eq!(cache.get_at(1, "uq_m_000001", start + TTL), None);
    }

    #[test]
    fn size_is_bounded() {
        let cache = UserIdCache::default();
        let start = Instant::now();
        for i in 0..MAX_ENTRIES as i64 {
            cache.put_at(i, "uq_m_000001", i, start);
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        // Voll und nichts abgelaufen: alles leeren, dann neu eintragen
        cache.put_at(-1, "uq_m_000001", 1, start);
        assert_eq!(cache.len(), 1);
        // Voll mit abgelaufenen Einträgen: nur diese entfernen
        for i in 0..(MAX_ENTRIES - 1) as i64 {
            cache.put_at(i, "uq_m_000001", i, start);
        }
        let later = start + TTL + Duration::from_secs(1);
        cache.put_at(-2, "uq_m_000001", 2, later);
        assert!(cache.len() <= MAX_ENTRIES);
        assert_eq!(cache.get_at(-2, "uq_m_000001", later), Some(2));
    }

    #[test]
    fn forget_user_removes_entries() {
        let cache = UserIdCache::default();
        cache.put(1, "uq_m_000001", 7);
        cache.put(2, "uq_m_000001", 8);
        cache.forget_user(1);
        assert_eq!(cache.get(1, "uq_m_000001"), None);
        assert_eq!(cache.get(2, "uq_m_000001"), Some(8));
    }
}
