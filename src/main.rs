#[cfg(feature = "ssr")]
#[tokio::main]
async fn main() {
    use axum::Router;
    use leptos::prelude::*;
    use leptos_axum::{LeptosRoutes, generate_route_list};
    use tower_http::{
        compression::CompressionLayer,
        request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
        trace::TraceLayer,
    };
    use uniqwork::app::{App, shell};
    use uniqwork::operations::{http, logging, settings, shutdown};

    let _ = dotenvy::dotenv();
    // ANF-030 AK-24 bis AK-27: Protokoll (RUST_LOG, PROTOKOLL_FORMAT)
    logging::init();

    // ANF-026: Portal-Datenbank (Registrierung, Anmeldung, Mandanten) und Pools der Mandanten-Datenbanken.
    // Ohne Portal-Datenbank startet der Server nicht (ANF-030 AK-20).
    let databases = match uniqwork::db::connect().await {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("Verbindung zur Portal-Datenbank fehlgeschlagen: {e}");
            std::process::exit(1);
        }
    };
    // ANF-026 AK-24, ANF-030 AK-16 bis AK-19: abgebrochene Erstellungen aufräumen, Migrationen in allen
    // Mandanten-Datenbanken (gleichzeitig; ein fehlerhafter Mandant wird gesperrt, der Start geht weiter)
    if let Err(e) = uniqwork::backend::portal::provision::startup(
        &databases.portal.0,
        &databases.tenants,
        settings::migration_parallel(),
    )
    .await
    {
        tracing::error!("Mandanten-Datenbanken konnten nicht vorbereitet werden: {e}");
        std::process::exit(1);
    }

    let conf = get_configuration(None).expect("Leptos-Konfiguration fehlt");
    // ANF-008: Railway gibt den Port über `PORT` vor; sonst gilt `site-addr` aus Cargo.toml.
    let addr = listen_addr(
        conf.leptos_options.site_addr,
        std::env::var("PORT").ok().as_deref(),
    );
    let leptos_options = conf.leptos_options;
    let routes = generate_route_list(App);

    let app = Router::new()
        .leptos_routes_with_context(
            &leptos_options,
            routes,
            {
                let databases = databases.clone();
                move || {
                    provide_context(databases.portal.clone());
                    provide_context(databases.tenants.clone());
                }
            },
            {
                let leptos_options = leptos_options.clone();
                move || shell(leptos_options.clone())
            },
        )
        // ANF-025: Firmenlogo aus der Datenbank des Mandanten (Pool legt die Middleware in die Anfrage)
        .route(
            uniqwork::backend::company::model::LOGO_URL,
            axum::routing::get(
                |axum::Extension(uniqwork::db::TenantPool(pool)): axum::Extension<
                    uniqwork::db::TenantPool,
                >| uniqwork::backend::company::logo::logo_response(pool),
            ),
        )
        // ANF-021 AK-8: CSV-Download einer Auswertung (Pool der Mandanten-Datenbank wie beim Firmenlogo)
        .route(
            http::REPORT_CSV_PATH,
            axum::routing::get(
                |axum::Extension(uniqwork::db::TenantPool(pool)): axum::Extension<
                    uniqwork::db::TenantPool,
                >,
                 axum::extract::Query(query): axum::extract::Query<
                    uniqwork::backend::finance::reports::model::ReportQuery,
                >| {
                    uniqwork::backend::finance::reports::csv::csv_response(pool, query)
                },
            ),
        )
        // ANF-030 AK-4, AK-5: Zustandsprüfung für Railway (ohne Anmeldung)
        .route(
            http::HEALTH_PATH,
            axum::routing::get({
                let portal = databases.portal.0.clone();
                move || http::health(portal.clone())
            }),
        )
        // ANF-030 AK-31: /pkg/… direkt ausliefern. Die Rückfallroute von Leptos gibt `If-Modified-Since` nicht
        // weiter; ServeDir antwortet darauf mit 304, solange die Datei unverändert ist.
        .nest_service(
            &format!("/{}", leptos_options.site_pkg_dir),
            tower_http::services::ServeDir::new(format!(
                "{}/{}",
                leptos_options.site_root, leptos_options.site_pkg_dir
            )),
        )
        .fallback(leptos_axum::file_and_error_handler(shell))
        // Schichten: die zuletzt angegebene läuft zuerst.
        // ANF-007/ANF-026: Zugangsschutz für alle Seiten und Server-Funktionen (auch die Rückfallroute);
        // Sitzungen liegen in der Portal-Datenbank
        .layer(axum::middleware::from_fn_with_state(
            databases.clone(),
            uniqwork::backend::auth::middleware::require_login,
        ))
        // ANF-030 AK-31: Zwischenspeicher-Kopfzeilen für /pkg/…
        .layer(axum::middleware::from_fn(http::cache_headers))
        // ANF-030 AK-28: Zeitlimit je Anfrage (Ausnahmen: Datenbank erstellen, CSV)
        .layer(axum::middleware::from_fn(http::request_timeout))
        // ANF-030 AK-30: gzip/brotli, wenn der Browser es anbietet
        .layer(CompressionLayer::new())
        // ANF-030 AK-24, AK-25: Anfrage-Kennung in Antwort und Protokoll, eine Zeile je Anfrage
        .layer(PropagateRequestIdLayer::new(logging::REQUEST_ID_HEADER))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(logging::RequestSpan)
                .on_request(())
                .on_response(logging::ResponseLine)
                .on_failure(()),
        )
        .layer(SetRequestIdLayer::new(
            logging::REQUEST_ID_HEADER,
            MakeRequestUuid,
        ))
        .with_state(leptos_options);

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Adresse {addr} ist nicht verfügbar: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!("Server läuft auf http://{addr}");

    // ANF-030 AK-7: geordnet herunterfahren; laufende Anfragen höchstens `shutdown::GRACE` lang
    let stopping = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = axum::serve(listener, app.into_make_service()).with_graceful_shutdown({
        let stopping = stopping.clone();
        async move {
            shutdown::signal().await;
            stopping.notify_one();
        }
    });
    tokio::select! {
        result = server => {
            if let Err(e) = result {
                tracing::error!("Server beendet mit Fehler: {e}");
            }
        }
        () = async {
            stopping.notified().await;
            tokio::time::sleep(shutdown::GRACE).await;
        } => {
            tracing::warn!(
                "Laufende Anfragen nach {} s abgebrochen",
                shutdown::GRACE.as_secs()
            );
        }
    }
    // Pools schliessen; nicht länger als 5 s warten (abgebrochene Anfragen geben ihre Verbindungen frei)
    let close = async {
        databases.tenants.close_all().await;
        databases.portal.0.close().await;
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), close)
        .await
        .is_err()
    {
        tracing::warn!("Datenbank-Pools nicht vollständig geschlossen");
    }
    tracing::info!("Server beendet");
}

/// Adresse, auf der der Server hört (ANF-008 AK-6).
/// Mit gültigem `PORT` auf allen Schnittstellen (`0.0.0.0:<PORT>`), sonst die Vorgabe.
#[cfg(feature = "ssr")]
fn listen_addr(default: std::net::SocketAddr, port: Option<&str>) -> std::net::SocketAddr {
    match port.and_then(|p| p.trim().parse::<u16>().ok()) {
        Some(port) => std::net::SocketAddr::from(([0, 0, 0, 0], port)),
        None => default,
    }
}

#[cfg(not(feature = "ssr"))]
pub fn main() {}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::listen_addr;

    #[test]
    fn listen_addr_uses_port() {
        let default = "127.0.0.1:3002".parse().unwrap();
        assert_eq!(
            listen_addr(default, Some("8080")),
            "0.0.0.0:8080".parse().unwrap()
        );
        assert_eq!(listen_addr(default, None), default);
        assert_eq!(listen_addr(default, Some("")), default);
        assert_eq!(listen_addr(default, Some("abc")), default);
    }
}
