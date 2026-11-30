//! Bausteine der HTTP-Schicht (ANF-030): Zustandsprüfung, Zeitlimit je Anfrage, Zwischenspeicher-Kopfzeilen
//! und einheitliche Fehlerantworten.

use std::time::Duration;

use axum::{
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use server_fn::ServerFn;
use sqlx::PgPool;

use crate::forms::{MSG_BUSY, MSG_REQUEST_TIMEOUT};

/// Endpunkt der Zustandsprüfung (AK-4). Ohne Anmeldung erreichbar (siehe `auth::middleware`).
pub const HEALTH_PATH: &str = "/gesund";

/// Zeitlimit einer Anfrage (AK-28).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// CSV-Download der Auswertungen (ANF-021 AK-8); vom Zeitlimit ausgenommen (AK-28).
pub const REPORT_CSV_PATH: &str = "/finanzen/auswertungen/csv";

/// Zustandsprüfung (AK-5): `200 bereit`, wenn die Portal-Datenbank antwortet und der Server nicht
/// herunterfährt; sonst `503`. Gibt keine vertraulichen Angaben preis (keine Fehlertexte, keine Namen).
pub async fn health(portal: PgPool) -> Response {
    if super::shutdown::is_shutting_down() {
        return (StatusCode::SERVICE_UNAVAILABLE, "faehrt herunter").into_response();
    }
    let check = tokio::time::timeout(
        Duration::from_secs(3),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&portal),
    )
    .await;
    match check {
        Ok(Ok(_)) => (StatusCode::OK, "bereit").into_response(),
        Ok(Err(e)) => {
            tracing::warn!("Zustandsprüfung: Portal-Datenbank antwortet nicht: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, "nicht bereit").into_response()
        }
        Err(_) => {
            tracing::warn!("Zustandsprüfung: Portal-Datenbank antwortet nicht innerhalb von 3 s");
            (StatusCode::SERVICE_UNAVAILABLE, "nicht bereit").into_response()
        }
    }
}

/// Vom Zeitlimit ausgenommen: Erstellen einer Mandanten-Datenbank und CSV-Download (AK-28).
pub fn without_timeout(path: &str) -> bool {
    path == REPORT_CSV_PATH
        || path == <crate::backend::portal::server_fns::CreateDatabase as ServerFn>::PATH
}

/// Middleware: beendet Anfragen nach `REQUEST_TIMEOUT` mit `503` (AK-28). Die abgebrochene Anfrage wird
/// verworfen; offene Transaktionen rollt die Datenbank zurück.
pub async fn request_timeout(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if without_timeout(&path) {
        return next.run(req).await;
    }
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(req)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(
                "Zeitlimit von {} s überschritten",
                REQUEST_TIMEOUT.as_secs()
            );
            error_response(&path, StatusCode::SERVICE_UNAVAILABLE, MSG_REQUEST_TIMEOUT)
        }
    }
}

/// Middleware: Zwischenspeicher-Kopfzeilen für `/pkg/…` (AK-31). Die Dateinamen ändern sich bei einer
/// neuen Version nicht, deshalb `no-cache`: Der Browser behält die Datei, fragt aber jedes Mal mit
/// `If-Modified-Since` nach und erhält `304`, solange sie unverändert ist (`ServeDir` in `main.rs`).
pub async fn cache_headers(req: Request, next: Next) -> Response {
    let is_pkg = req.uri().path().starts_with("/pkg/");
    let mut response = next.run(req).await;
    let status = response.status();
    let cacheable = status.is_success() || status == StatusCode::NOT_MODIFIED;
    if is_pkg && cacheable && !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    response
}

/// Fehlerantwort, die zur Art der Anfrage passt: Server-Funktionen (`/api/…`, `/oeffentlich/…`) erhalten
/// die Kodierung von Leptos (`ServerError|…`), damit die Oberfläche die Meldung anzeigt; Seiten Klartext.
pub fn error_response(path: &str, status: StatusCode, message: &str) -> Response {
    let is_server_fn = path.starts_with("/api/")
        || path.starts_with(&format!(
            "{}/",
            crate::backend::auth::model::PUBLIC_API_PREFIX
        ));
    let body = if is_server_fn {
        format!("ServerError|{message}")
    } else {
        message.to_string()
    };
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

/// Antwort auf einen Datenbankfehler ausserhalb einer Server-Funktion (z. B. Middleware):
/// keine freie Verbindung → `503` „ausgelastet“ (AK-10), sonst `500`.
pub fn database_error_response(path: &str, e: &sqlx::Error) -> Response {
    match e {
        sqlx::Error::PoolTimedOut => {
            error_response(path, StatusCode::SERVICE_UNAVAILABLE, MSG_BUSY)
        }
        _ => error_response(path, StatusCode::INTERNAL_SERVER_ERROR, "Datenbankfehler"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_exceptions() {
        assert!(without_timeout(REPORT_CSV_PATH));
        let create = <crate::backend::portal::server_fns::CreateDatabase as ServerFn>::PATH;
        assert!(create.starts_with("/api/portal/create_database"));
        assert!(without_timeout(create));
        assert!(!without_timeout("/adressen"));
        assert!(!without_timeout("/api/list_addresses123"));
    }

    #[test]
    fn error_body_for_server_functions() {
        let r = error_response("/api/x", StatusCode::SERVICE_UNAVAILABLE, "Text");
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let r = database_error_response("/adressen", &sqlx::Error::PoolTimedOut);
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let r = database_error_response("/adressen", &sqlx::Error::RowNotFound);
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
