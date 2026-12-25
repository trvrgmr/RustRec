#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
mod clipboard;
mod editor;
mod gallery;
mod player;
mod preferences;
mod startup;
mod theme;
mod timeline;
mod updater;

use std::process::Command;
use std::time::Duration;

use eframe::egui;
use rustrec_core::{
    configure_background_command, default_socket_path, resolve_bundled_binary, AppConfig,
    IpcRequest,
};
use rustrec_daemon::client;
use tracing_subscriber::EnvFilter;

fn start_background_daemon_if_offline() {
    let sock = default_socket_path();
    let alive = client::send_request(&sock, &IpcRequest::Ping, Duration::from_millis(300)).is_ok();
    if !alive {
        let bin = resolve_bundled_binary("rustrec");
        let mut cmd = Command::new(bin);
        configure_background_command(&mut cmd);
        let _ = cmd.arg("daemon").spawn();
    }
}

fn main() -> eframe::Result<()> {
    updater::cleanup_stale_files_near_exe();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    if std::env::args().any(|a| a == "--background") {
        start_background_daemon_if_offline();
        return Ok(());
    }

    // Normal açılışta da global kısayolların hemen çalışması için daemon'u arayüzü bloklamadan başlat.
    std::thread::spawn(start_background_daemon_if_offline);

    if let Ok(cfg_path) = AppConfig::default_path() {
        let cfg = AppConfig::load_or_create(&cfg_path).unwrap_or_default();
        startup::sync_start_menu_shortcut(cfg.general.start_menu_shortcut);
    }
    startup::sync_windows_startup_if_enabled();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RustRec")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([960.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "RustRec",
        options,
        Box::new(|cc| Ok(Box::new(app::RustRecWinApp::new(cc)))),
    )
}
