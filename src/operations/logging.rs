//! Protokoll des Servers mit `tracing` (ANF-030 AK-24 bis AK-27).
//!
//! - Ausführlichkeit über `RUST_LOG` (Vorgabe `info`), Format über `PROTOKOLL_FORMAT` (`text`/`json`).
//! - Jede Anfrage erhält eine Anfrage-Kennung (`x-request-id`), die in jeder Protokollzeile steht.
//! - Pro Anfrage eine Zeile mit Methode, Pfad ohne Abfrage-Parameter, Status, Dauer und Mandant.
//!   Cookies, Formularinhalte und Abfrage-Parameter werden nie protokolliert.

use axum::http::{HeaderName, Request, Response};
use std::time::Duration;
use tower_http::trace::{MakeSpan, OnResponse};
use tracing::{Level, Span};
use tracing_subscriber::{EnvFilter, fmt};

/// Kopfzeile mit der Anfrage-Kennung (Antwort und Protokoll).
pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// Protokoll einrichten. Darf nur einmal aufgerufen werden (Serverstart).
pub fn init() {
    // Leeres oder fehlendes RUST_LOG → `info`
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new("info"));
    let builder = fmt().with_env_filter(filter).with_target(false);
    if super::settings::log_as_json() {
        builder
            .json()
            .flatten_event(true)
            .with_span_list(false)
            .init();
    } else {
        builder.init();
    }
}

/// Bereich (Span) je Anfrage: Anfrage-Kennung, Methode, Pfad; der Mandant wird von der Middleware
/// nachgetragen (`record_tenant`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestSpan;

impl<B> MakeSpan<B> for RequestSpan {
    fn make_span(&mut self, req: &Request<B>) -> Span {
        let id = req
            .headers()
            .get(&REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-");
        tracing::info_span!(
            "anfrage",
            id = %id,
            methode = %req.method(),
            // Nur der Pfad: Abfrage-Parameter können Suchbegriffe oder Merkmale enthalten (AK-25)
            pfad = %req.uri().path(),
            mandant = tracing::field::Empty,
        )
    }
}

/// Eine Zeile pro beantworteter Anfrage mit Status und Dauer in Millisekunden (AK-25).
#[derive(Clone, Copy, Debug, Default)]
pub struct ResponseLine;

impl<B> OnResponse<B> for ResponseLine {
    fn on_response(self, res: &Response<B>, latency: Duration, _span: &Span) {
        let status = res.status().as_u16();
        let ms = latency.as_millis() as u64;
        if res.status().is_server_error() {
            tracing::event!(Level::WARN, status, dauer_ms = ms, "Antwort");
        } else {
            tracing::event!(Level::INFO, status, dauer_ms = ms, "Antwort");
        }
    }
}

/// Mandant (Kennung, nicht Firmenname) im Bereich der laufenden Anfrage festhalten (AK-25).
pub fn record_tenant(tenant_id: i64) {
    Span::current().record("mandant", tenant_id);
}
