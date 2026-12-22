use gtk4::gdk;
use gtk4::prelude::*;
use libadwaita as adw;

use crate::editor;
use crate::window;

const APP_ID: &str = "org.local.RustRec";

pub fn run() -> gtk4::glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();

    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);

        if let Some(display) = gdk::Display::default() {
            let app_provider = gtk4::CssProvider::new();
            app_provider.load_from_string(include_str!("style.css"));
            gtk4::style_context_add_provider_for_display(
                &display,
                &app_provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );

            let editor_provider = gtk4::CssProvider::new();
            editor_provider.load_from_string(editor::EDITOR_CSS);
            gtk4::style_context_add_provider_for_display(
                &display,
                &editor_provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });

    app.connect_activate(|app| {
        let win = window::build_main_window(app);
        win.present();
    });

    app.run()
}
