//! Zugangsschutz für jede Anfrage (ANF-007 AK-1 bis AK-3, AK-9, AK-14; ANF-026 AK-19; nur Server).
//!
//! Ermittelt aus dem Sitzungs-Cookie den angemeldeten Zugang in der Portal-Datenbank und legt ihn in die
//! Anfrage (`CurrentUser` in den Erweiterungen; Server-Funktionen lesen ihn über `session::current_user`).
//! Ohne gültige Sitzung:
//! - Seiten → Umleitung auf `/anmelden?zurueck=…` (bei abgelaufener Sitzung mit `abgelaufen=1`),
//! - Server-Funktionen unter `/api/…` → 401 „Nicht angemeldet.“
//!
//! Mit Sitzung, aber ohne bereiten und definierten Mandanten (ANF-026 AK-19) ist nur das Portal erreichbar:
//! - Seiten → Umleitung auf `/portal`,
//! - Server-Funktionen des ERP unter `/api/…` → 403 „Kein Mandant gewählt.“ (nur `/api/portal/…` geht).
//!
//! Öffentlich: Anmeldung, Registrierung, Server-Funktionen unter `/oeffentlich/…`, `/pkg/…` und feste Dateien.
//! Die Zustandsprüfung `/gesund` (ANF-030) liegt ausserhalb dieser Middleware.
//!
//! Wird innerhalb von `POOL_WARTEZEIT_SEKUNDEN` keine Datenbankverbindung frei, antwortet der Server mit
//! `503` und der Meldung `MSG_BUSY`; Fehlerantworten von Server-Funktionen erhalten statt des englischen
//! Textes von sqlx dieselbe Meldung (ANF-030 AK-10).

use axum::{
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};

use super::model::{
    LOGIN_PATH, MSG_NO_TENANT, MSG_NOT_LOGGED_IN, PORTAL_API_PREFIX, PORTAL_PATH,
    PUBLIC_API_PREFIX, REGISTER_PATH, login_url, query_param, target_after_login,
};
use super::{repository, session};
use crate::db::{Databases, MSG_BUSY, PortalPool, TenantPool, is_busy, pool_timeout_text};

/// Grösste Fehlerantwort, die auf den Zeitablauf-Text untersucht wird (Fehlertexte sind kurz).
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Dateiendungen fester Dateien aus `public/` (Bilder, Seitensymbol, Schriften …).
const STATIC_EXTENSIONS: &[&str] = &[
    "ico",
    "png",
    "svg",
    "jpg",
    "jpeg",
    "webp",
    "gif",
    "css",
    "js",
    "wasm",
    "txt",
    "woff",
    "woff2",
    "webmanifest",
];

/// Feste Dateien: alles unter `/pkg/` (CSS, JavaScript, WebAssembly) und Dateien mit bekannter Endung.
/// Seiten haben nie eine solche Endung – sonst würden sie am Zugangsschutz vorbeigeleitet.
fn is_static(path: &str) -> bool {
    path.starts_with("/pkg/")
        || path
            .rsplit_once('.')
            .is_some_and(|(rest, ext)| !rest.ends_with('/') && STATIC_EXTENSIONS.contains(&ext))
}

/// Pfade, die ohne Anmeldung erreichbar sind (ANF-007 AK-3, ANF-026 AK-1).
pub fn is_public(path: &str) -> bool {
    path == LOGIN_PATH
        || path == REGISTER_PATH
        || path.starts_with(&format!("{PUBLIC_API_PREFIX}/"))
        || is_static(path)
}

/// Pfade, die angemeldet, aber ohne Zugang zum ERP erreichbar sind (ANF-026 AK-19).
pub fn is_portal(path: &str) -> bool {
    path == PORTAL_PATH || path.starts_with(&format!("{PORTAL_API_PREFIX}/")) || is_public(path)
}

pub async fn require_login(
    State(Databases {
        portal: PortalPool(pool),
        tenants,
    }): State<Databases>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_static(&path) {
        return next.run(req).await;
    }

    let token = session::token_from_headers(req.headers());
    let user = match &token {
        Some(t) => match repository::user_for_session(&pool, &session::token_hash(t)).await {
            Ok(user) => user,
            Err(e) => {
                leptos::logging::error!("Sitzung konnte nicht geprüft werden: {e}");
                return database_error(&e);
            }
        },
        None => None,
    };

    if let Some(mut user) = user {
        let erp_access = user.erp_access();
        // ANF-007 AK-9: Bereits angemeldet → Anmeldung und Registrierung überspringen
        if path == LOGIN_PATH || path == REGISTER_PATH {
            let target = if erp_access {
                target_after_login(
                    req.uri()
                        .query()
                        .and_then(|q| query_param(q, "zurueck"))
                        .as_deref(),
                )
            } else {
                user.portal_target()
            };
            return Redirect::to(&target).into_response();
        }
        // ANF-026 AK-19: ohne bereiten und definierten Mandanten nur das Portal
        if !erp_access && !is_portal(&path) {
            return if path.starts_with("/api/") {
                (StatusCode::FORBIDDEN, MSG_NO_TENANT).into_response()
            } else {
                // AK-19: ist die Datenbank bereit, erscheint dort „Mandant definieren“
                Redirect::to(&user.portal_target()).into_response()
            };
        }
        // ANF-026 AK-22: Anfrage arbeitet mit der Datenbank des Mandanten; dazu der Benutzer darin
        if erp_access && let Some(tenant) = &user.mandant {
            let tenant_pool = tenants.pool(&tenant.datenbankname);
            match crate::backend::users::repository::id_for_portal_user(
                &tenant_pool,
                user.portal_id,
            )
            .await
            {
                Ok(id) => user.benutzer_id = id,
                Err(e) => {
                    leptos::logging::error!(
                        "Mandanten-Datenbank {} nicht erreichbar: {e}",
                        tenant.datenbankname
                    );
                    return database_error(&e);
                }
            }
            req.extensions_mut().insert(TenantPool(tenant_pool));
        }
        req.extensions_mut().insert(user);
        let response = next.run(req).await;
        return if path.starts_with("/api/") {
            replace_busy_message(response).await
        } else {
            response
        };
    }

    if is_public(&path) {
        return next.run(req).await;
    }

    // Nicht angemeldet: Server-Funktionen abweisen (AK-2), Seiten umleiten (AK-1)
    let expired = token.is_some();
    let mut response = if path.starts_with("/api/") {
        (StatusCode::UNAUTHORIZED, MSG_NOT_LOGGED_IN).into_response()
    } else {
        let target = match req.uri().query() {
            Some(q) => format!("{path}?{q}"),
            None => path.clone(),
        };
        Redirect::to(&login_url(&target, expired)).into_response()
    };
    // Ungültiges Cookie entfernen
    if expired && let Ok(v) = HeaderValue::from_str(&session::clear_cookie()) {
        response.headers_mut().append(header::SET_COOKIE, v);
    }
    response
}

/// Antwort auf einen Datenbankfehler in der Middleware: bei Auslastung `503` mit verständlicher
/// Meldung (ANF-030 AK-10), sonst `500`.
fn database_error(e: &sqlx::Error) -> Response {
    if is_busy(e) {
        (StatusCode::SERVICE_UNAVAILABLE, MSG_BUSY).into_response()
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "Datenbankfehler").into_response()
    }
}

/// Fehlerantwort einer Server-Funktion: Enthält sie den Zeitablauf-Text von sqlx (keine Verbindung frei),
/// wird er durch `MSG_BUSY` ersetzt (ANF-030 AK-10). Andere Antworten bleiben unverändert.
async fn replace_busy_message(response: Response) -> Response {
    if !response.status().is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_ERROR_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Fehler").into_response(),
    };
    let body = match busy_body(&bytes) {
        Some(text) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Body::from(text)
        }
        None => axum::body::Body::from(bytes),
    };
    Response::from_parts(parts, body)
}

/// Text der Antwort mit `MSG_BUSY` statt des Zeitablauf-Textes, falls er vorkommt.
fn busy_body(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let timeout = pool_timeout_text();
    text.contains(&timeout)
        .then(|| text.replace(&timeout, MSG_BUSY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_text_replaced() {
        let body = format!("ServerError|{}", sqlx::Error::PoolTimedOut);
        assert_eq!(
            busy_body(body.as_bytes()).as_deref(),
            Some(format!("ServerError|{MSG_BUSY}").as_str())
        );
        assert_eq!(busy_body(b"ServerError|Adresse nicht gefunden."), None);
        assert_eq!(busy_body(&[0xff, 0xfe]), None);
    }

    #[test]
    fn busy_status() {
        assert_eq!(
            database_error(&sqlx::Error::PoolTimedOut).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            database_error(&sqlx::Error::RowNotFound).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn busy_response_rewritten() {
        let response = (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("ServerError|{}", sqlx::Error::PoolTimedOut),
        )
            .into_response();
        let response = replace_busy_message(response).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), MAX_ERROR_BODY)
            .await
            .unwrap();
        assert_eq!(body, format!("ServerError|{MSG_BUSY}"));
    }

    #[test]
    fn public_paths() {
        assert!(is_public("/anmelden"));
        assert!(is_public("/oeffentlich/login123"));
        assert!(is_public("/pkg/uniqwork.wasm"));
        assert!(is_public("/favicon.ico"));
        assert!(!is_public("/"));
        assert!(!is_public("/anmelden/x"));
        assert!(!is_public("/api/list_tasks123"));
        assert!(!is_public("/projekte/4"));
        assert!(!is_public("/oeffentlichkeit"));
        assert!(!is_public("/projekte/4.json"));
        assert!(!is_public("/aufgaben/1.x"));
        assert!(is_public("/registrieren"));
        assert!(!is_public("/registrieren/x"));
        assert!(!is_public("/portal"));
        assert!(!is_public("/api/portal/logout123"));
    }

    #[test]
    fn portal_paths() {
        assert!(is_portal("/portal"));
        assert!(is_portal("/api/portal/logout123"));
        assert!(is_portal("/oeffentlich/get_current_user123"));
        assert!(is_portal("/pkg/uniqwork.css"));
        assert!(!is_portal("/"));
        assert!(!is_portal("/adressen"));
        assert!(!is_portal("/portalx"));
        assert!(!is_portal("/api/portalx"));
        assert!(!is_portal("/api/list_addresses123"));
    }
}
