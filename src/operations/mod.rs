//! Betrieb des Servers (ANF-030, nur Server): Einstellungen aus Umgebungsvariablen, Protokoll,
//! Zustandsprüfung, Zeitlimits, Zwischenspeicher-Kopfzeilen und geordnetes Herunterfahren.
//!
//! Enthält keine Fachlogik und kein SQL ausser `SELECT 1` für die Zustandsprüfung.

pub mod http;
pub mod logging;
pub mod settings;
pub mod shutdown;
