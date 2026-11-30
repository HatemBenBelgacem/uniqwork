//! Backend Systemzustand (z. B. Erreichbarkeit der Datenbank).

#[cfg(feature = "ssr")]
pub mod health;
#[cfg(feature = "ssr")]
pub mod repository;
pub mod server_fns;
