pub mod app;
pub mod backend;
pub mod components;
#[cfg(feature = "ssr")]
pub mod db;
pub mod forms;
pub mod icons;
pub mod layout;
pub mod navigation;
#[cfg(feature = "ssr")]
pub mod operations;

#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    use crate::app::App;
    console_error_panic_hook::set_once();
    leptos::mount::hydrate_body(App);
}
