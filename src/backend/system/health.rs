//! Zustandsprüfung `GET /gesund` für Railway (ANF-030 AK-4 bis AK-6; nur Server).
//!
//! Ohne Anmeldung erreichbar (die Route liegt ausserhalb des Zugangsschutzes) und ohne vertrauliche
//! Angaben: Die Antwort enthält nur „bereit“ bzw. „nicht bereit“, nie Fehlertexte der Datenbank.
//! Die Route besteht erst, wenn der Server gestartet ist und die Migrationen gelaufen sind.

use std::time::Duration;

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use sqlx::PgPool;

/// Webadresse der Zustandsprüfung (auch in `railway.toml` als `healthcheckPath`).
pub const HEALTH_PATH: &str = "/gesund";

/// Längste Wartezeit auf die Antwort der Portal-Datenbank.
const PING_TIMEOUT: Duration = Duration::from_secs(3);

/// `200 bereit`, wenn die Portal-Datenbank mit `SELECT 1` antwortet; sonst `503 nicht bereit` (AK-5).
pub async fn health_response(portal: PgPool) -> Response {
    let ok = matches!(
        tokio::time::timeout(PING_TIMEOUT, super::repository::ping(&portal)).await,
        Ok(Ok(()))
    );
    if !ok {
        leptos::logging::warn!("Zustandsprüfung: Portal-Datenbank antwortet nicht");
    }
    status_response(ok)
}

fn status_response(ok: bool) -> Response {
    let (status, text) = if ok {
        (StatusCode::OK, "bereit")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "nicht bereit")
    };
    (status, [(header::CACHE_CONTROL, "no-store")], text).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes() {
        let ok = status_response(true);
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            status_response(false).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
