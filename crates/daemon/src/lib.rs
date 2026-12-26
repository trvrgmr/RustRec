//! Background daemon, Unix socket / Windows Named Pipe IPC, system tray, and global hotkeys.

pub mod client;
pub mod error;
pub mod hotkeys;
pub mod hud_layout;
#[cfg(windows)]
pub mod hud_windows;
#[cfg(unix)]
pub mod hotkeys_wayland;
#[cfg(windows)]
pub mod hotkeys_windows;
#[cfg(unix)]
pub mod hotkeys_x11;
pub mod notify;
pub mod server;
pub mod service;
#[cfg(unix)]
pub mod tray;
#[cfg(windows)]
pub mod tray_windows;

#[cfg(unix)]
use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use rustrec_core::AppConfig;

pub use error::DaemonError;
pub use notify::{play_notification_sound, spawn_notification_sound};
pub use service::DaemonService;

pub async fn run_daemon(
    config_path: PathBuf,
    socket_path: PathBuf,
    autostart_override: bool,
) -> Result<(), DaemonError> {
    let config = AppConfig::load_or_create(&config_path)?;
    let autostart = autostart_override || config.general.autostart_replay;

    let gsr_ipc_socket = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("/tmp"))
        .join("gsr.sock");

    let service = Arc::new(DaemonService::new(config_path, config, gsr_ipc_socket));

    if autostart {
        if let Err(err) = service.start_replay() {
            tracing::error!(error = %err, "Otomatik replay başlatma başarısız oldu");
        }
    }

    #[cfg(unix)]
    let tray_handle = tray::spawn_tray(Arc::clone(&service)).await;
    #[cfg(windows)]
    let tray_handle = tray_windows::spawn_tray(Arc::clone(&service)).await;

    #[cfg(unix)]
    {
        let is_wayland = env::var("XDG_SESSION_TYPE")
            .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
            || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());

        if is_wayland {
            let svc = Arc::clone(&service);
            tokio::spawn(async move {
                hotkeys_wayland::run_wayland_hotkeys(svc).await;
            });
        } else {
            hotkeys_x11::spawn_x11_hotkeys(Arc::clone(&service));
        }
    }
    #[cfg(windows)]
    {
        hotkeys_windows::spawn_windows_hotkeys(Arc::clone(&service));
    }

    // SIGINT / SIGTERM sinyallerini temiz kapanışa bağla.
    let sig_service = Arc::clone(&service);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("SIGINT alındı, kapatılıyor");
                }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    tracing::info!("SIGTERM alındı, kapatılıyor");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        sig_service.request_shutdown();
    });

    let result = server::run_ipc_server(socket_path, Arc::clone(&service)).await;

    if let Some(handle) = tray_handle {
        handle.shutdown().await;
    }

    #[cfg(windows)]
    hud_windows::shutdown();

    result
}
