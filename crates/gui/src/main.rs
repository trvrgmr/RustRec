mod app;
mod desktop_integration;
mod editor;
mod filter;
mod gallery;
mod hud;
mod ipc_client;
mod keybind;
mod mpv_ffi;
mod preferences;
mod timeline;
mod window;

use rustrec_core::AppConfig;
use tracing_subscriber::EnvFilter;

fn main() -> gtk4::glib::ExitCode {
    // Intel ANV Vulkan swapchain çökmesini (VK_ERROR_OUT_OF_HOST_MEMORY) önlemek ve
    // libmpv GLArea ile aynı OpenGL bağlamını kullanmak için varsayılan olarak GL seç.
    if std::env::var_os("GSK_RENDERER").is_none() {
        std::env::set_var("GSK_RENDERER", "gl");
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    let cfg = AppConfig::default_path()
        .ok()
        .and_then(|p| AppConfig::load_or_create(&p).ok())
        .unwrap_or_default();
    if cfg.general.start_menu_shortcut {
        desktop_integration::sync_desktop_entry(true);
    }

    app::run()
}
