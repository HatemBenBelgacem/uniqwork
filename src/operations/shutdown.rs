//! Geordnetes Herunterfahren (ANF-030 AK-7, AK-8).
//!
//! Auf `SIGTERM` (Railway) oder `Ctrl+C` nimmt der Server keine neuen Verbindungen mehr an, beendet laufende
//! Anfragen höchstens `GRACE` lang und schliesst danach die Datenbank-Pools. Während des Herunterfahrens
//! meldet `/gesund` den Status `503`, damit keine neuen Anfragen mehr hierher geleitet werden.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Höchstens so lange warten laufende Anfragen beim Herunterfahren (AK-7).
pub const GRACE: Duration = Duration::from_secs(30);

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Läuft das Herunterfahren bereits?
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Relaxed)
}

/// Wartet auf `Ctrl+C` oder `SIGTERM` und merkt sich danach, dass der Server herunterfährt.
pub async fn signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("Ctrl+C kann nicht abgefangen werden: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!("SIGTERM kann nicht abgefangen werden: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    SHUTTING_DOWN.store(true, Ordering::Relaxed);
    tracing::info!(
        "Server fährt herunter: keine neuen Verbindungen, laufende Anfragen höchstens {} s",
        GRACE.as_secs()
    );
}
